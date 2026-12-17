//! Connection state machine skeleton for a KVM session.

/// States from plan Phase 6.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SessionState {
    /// Looking for a supported device (initial enumeration or after disconnect).
    Discovering,
    /// Binding backends and opening the transport(s).
    Opening,
    /// Running chip initialization (HID session, register setup, video/audio start).
    Initializing,
    /// Everything is up; input can be sent.
    Ready,
    /// Device lost or open/init failed; waiting for it to come back and retrying.
    Reconnecting,
    /// Retry budget exhausted or shutdown requested.
    Disconnected,
}

impl SessionState {
    pub fn label(self) -> &'static str {
        match self {
            SessionState::Discovering => "discovering",
            SessionState::Opening => "opening",
            SessionState::Initializing => "initializing",
            SessionState::Ready => "ready",
            SessionState::Reconnecting => "reconnecting",
            SessionState::Disconnected => "disconnected",
        }
    }
}

/// Inputs to the state machine (produced by device polling and worker results).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    /// Enumeration found a supported device.
    DeviceFound,
    /// Transport open and backend binding succeeded.
    OpenSucceeded,
    /// Transport open failed (busy / permission / unplugged).
    OpenFailed(String),
    /// Chip/video/audio initialization finished.
    InitSucceeded,
    /// Initialization failed.
    InitFailed(String),
    /// The device disappeared while in use.
    DeviceLost,
    /// A reconnect attempt succeeded (device visible again).
    ReconnectSucceeded,
    /// A reconnect attempt failed.
    ReconnectFailed,
    /// Application shutdown.
    Shutdown,
}

/// Tunables for reconnection timing (plan Phase 6: debounce 1500 ms on Linux,
/// 300-500 ms elsewhere; 1 s unified hot-plug polling).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionConfig {
    /// Debounce after a device change before acting on it.
    pub debounce_ms: u64,
    /// Extra wait required on Linux after USB re-enumeration.
    pub linux_reenumerate_ms: u64,
    /// Interval between enumeration polls/reconnect attempts.
    pub reconnect_interval_ms: u64,
    /// Consecutive `ReconnectFailed` events before giving up.
    pub max_reconnect_attempts: u32,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            debounce_ms: 400,
            linux_reenumerate_ms: 1_500,
            reconnect_interval_ms: 1_000,
            max_reconnect_attempts: 5,
        }
    }
}

impl SessionConfig {
    /// Debounce duration for the current host OS.
    pub fn debounce_for_current_os(&self) -> u64 {
        if cfg!(target_os = "linux") {
            self.linux_reenumerate_ms
        } else {
            self.debounce_ms
        }
    }
}

/// Pure transition engine for the KVM session.
#[derive(Debug, Clone)]
pub struct SessionMachine {
    config: SessionConfig,
    state: SessionState,
    reconnect_attempts: u32,
    last_error: Option<String>,
}

impl SessionMachine {
    pub fn new(config: SessionConfig) -> Self {
        Self {
            config,
            state: SessionState::Discovering,
            reconnect_attempts: 0,
            last_error: None,
        }
    }

    pub fn config(&self) -> SessionConfig {
        self.config
    }

    pub fn state(&self) -> SessionState {
        self.state
    }

    /// Failed reconnect attempts since entering `Reconnecting`.
    pub fn reconnect_attempts(&self) -> u32 {
        self.reconnect_attempts
    }

    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Input packets may only be sent while `Ready`.
    pub fn can_send_input(&self) -> bool {
        self.state == SessionState::Ready
    }

    pub fn is_active(&self) -> bool {
        !matches!(self.state, SessionState::Disconnected)
    }

    /// Feed an event and return the resulting state.
    ///
    /// Events that are not meaningful in the current state are ignored.
    pub fn handle(&mut self, event: SessionEvent) -> SessionState {
        use SessionEvent as E;
        use SessionState as S;

        match (self.state, event) {
            (_, E::Shutdown) => {
                self.state = S::Disconnected;
            }
            (S::Discovering, E::DeviceFound) => {
                self.state = S::Opening;
            }
            (S::Opening, E::OpenSucceeded) => {
                self.state = S::Initializing;
            }
            (S::Opening, E::OpenFailed(reason)) => {
                self.enter_reconnecting(Some(reason));
            }
            (S::Opening, E::DeviceLost) => {
                self.enter_reconnecting(None);
            }
            (S::Initializing, E::InitSucceeded) => {
                self.state = S::Ready;
                self.reconnect_attempts = 0;
            }
            (S::Initializing, E::InitFailed(reason)) => {
                self.enter_reconnecting(Some(reason));
            }
            (S::Initializing, E::DeviceLost) => {
                self.enter_reconnecting(None);
            }
            (S::Ready, E::DeviceLost) => {
                self.enter_reconnecting(None);
            }
            (S::Reconnecting, E::ReconnectSucceeded) => {
                self.state = S::Opening;
            }
            (S::Reconnecting, E::ReconnectFailed) => {
                self.reconnect_attempts += 1;
                if self.reconnect_attempts >= self.config.max_reconnect_attempts.max(1) {
                    self.last_error = Some("reconnect attempts exhausted".to_string());
                    self.state = S::Disconnected;
                }
            }
            _ => {}
        }

        self.state
    }

    fn enter_reconnecting(&mut self, error: Option<String>) {
        if let Some(error) = error {
            self.last_error = Some(error);
        }
        self.reconnect_attempts = 0;
        self.state = SessionState::Reconnecting;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready_machine_with(config: SessionConfig) -> SessionMachine {
        let mut machine = SessionMachine::new(config);
        assert_eq!(machine.state(), SessionState::Discovering);
        machine.handle(SessionEvent::DeviceFound);
        assert_eq!(machine.state(), SessionState::Opening);
        machine.handle(SessionEvent::OpenSucceeded);
        assert_eq!(machine.state(), SessionState::Initializing);
        machine.handle(SessionEvent::InitSucceeded);
        assert_eq!(machine.state(), SessionState::Ready);
        machine
    }

    fn ready_machine() -> SessionMachine {
        ready_machine_with(SessionConfig::default())
    }

    #[test]
    fn happy_path_reaches_ready() {
        let machine = ready_machine();
        assert!(machine.can_send_input());
        assert!(machine.is_active());
        assert_eq!(machine.state().label(), "ready");
    }

    #[test]
    fn device_lost_reconnects_and_reruns_opening_and_init() {
        let mut machine = ready_machine();
        machine.handle(SessionEvent::DeviceLost);
        assert_eq!(machine.state(), SessionState::Reconnecting);
        assert!(!machine.can_send_input());

        machine.handle(SessionEvent::ReconnectSucceeded);
        assert_eq!(machine.state(), SessionState::Opening);
        machine.handle(SessionEvent::OpenSucceeded);
        assert_eq!(machine.state(), SessionState::Initializing);
        machine.handle(SessionEvent::InitSucceeded);
        assert_eq!(machine.state(), SessionState::Ready);
        assert_eq!(machine.reconnect_attempts(), 0);
    }

    #[test]
    fn open_and_init_failures_enter_reconnecting_with_error() {
        let mut machine = SessionMachine::new(SessionConfig::default());
        machine.handle(SessionEvent::DeviceFound);
        machine.handle(SessionEvent::OpenFailed("serial busy".into()));
        assert_eq!(machine.state(), SessionState::Reconnecting);
        assert_eq!(machine.last_error(), Some("serial busy"));

        // Recover from open failure.
        machine.handle(SessionEvent::ReconnectSucceeded);
        machine.handle(SessionEvent::OpenSucceeded);
        machine.handle(SessionEvent::InitFailed("hid timeout".into()));
        assert_eq!(machine.state(), SessionState::Reconnecting);
        assert_eq!(machine.last_error(), Some("hid timeout"));
    }

    #[test]
    fn reconnect_attempts_exhaust_to_disconnected() {
        let config = SessionConfig {
            max_reconnect_attempts: 3,
            ..SessionConfig::default()
        };
        let mut machine = ready_machine_with(config);
        machine.handle(SessionEvent::DeviceLost);
        assert_eq!(machine.state(), SessionState::Reconnecting);

        machine.handle(SessionEvent::ReconnectFailed);
        assert_eq!(machine.reconnect_attempts(), 1);
        assert_eq!(machine.state(), SessionState::Reconnecting);
        machine.handle(SessionEvent::ReconnectFailed);
        assert_eq!(machine.reconnect_attempts(), 2);
        assert_eq!(machine.state(), SessionState::Reconnecting);
        machine.handle(SessionEvent::ReconnectFailed);
        assert_eq!(machine.reconnect_attempts(), 3);
        assert_eq!(machine.state(), SessionState::Disconnected);
        assert_eq!(machine.last_error(), Some("reconnect attempts exhausted"));
        assert!(!machine.is_active());
    }

    #[test]
    fn device_lost_while_opening_or_initializing_reconnects() {
        let mut machine = SessionMachine::new(SessionConfig::default());
        machine.handle(SessionEvent::DeviceFound);
        machine.handle(SessionEvent::DeviceLost);
        assert_eq!(machine.state(), SessionState::Reconnecting);

        machine.handle(SessionEvent::ReconnectSucceeded);
        machine.handle(SessionEvent::OpenSucceeded);
        machine.handle(SessionEvent::DeviceLost);
        assert_eq!(machine.state(), SessionState::Reconnecting);
    }

    #[test]
    fn shutdown_wins_from_every_state_and_disconnected_is_terminal() {
        for state in [
            SessionState::Discovering,
            SessionState::Opening,
            SessionState::Initializing,
            SessionState::Ready,
            SessionState::Reconnecting,
            SessionState::Disconnected,
        ] {
            let mut machine = ready_machine();
            // Drive the machine into the tested state via its public transitions
            // where possible; Ready is already covered by the others below.
            match state {
                SessionState::Discovering => {
                    machine = SessionMachine::new(SessionConfig::default());
                }
                SessionState::Opening => {
                    machine = SessionMachine::new(SessionConfig::default());
                    machine.handle(SessionEvent::DeviceFound);
                }
                SessionState::Initializing => {
                    machine = SessionMachine::new(SessionConfig::default());
                    machine.handle(SessionEvent::DeviceFound);
                    machine.handle(SessionEvent::OpenSucceeded);
                }
                SessionState::Ready => {}
                SessionState::Reconnecting => {
                    machine.handle(SessionEvent::DeviceLost);
                }
                SessionState::Disconnected => {
                    machine.handle(SessionEvent::Shutdown);
                }
            }
            assert_eq!(machine.state(), state);
            assert_eq!(
                machine.handle(SessionEvent::Shutdown),
                SessionState::Disconnected
            );
            // Further events after shutdown do not leave Disconnected.
            assert_eq!(
                machine.handle(SessionEvent::DeviceFound),
                SessionState::Disconnected
            );
            assert_eq!(
                machine.handle(SessionEvent::ReconnectSucceeded),
                SessionState::Disconnected
            );
        }
    }

    #[test]
    fn unrelated_events_are_ignored() {
        let mut machine = ready_machine();
        let before = machine.clone();
        assert_eq!(
            machine.handle(SessionEvent::DeviceFound),
            SessionState::Ready
        );
        assert_eq!(
            machine.handle(SessionEvent::OpenSucceeded),
            SessionState::Ready
        );
        assert_eq!(
            machine.handle(SessionEvent::InitSucceeded),
            SessionState::Ready
        );
        assert_eq!(
            machine.handle(SessionEvent::ReconnectFailed),
            SessionState::Ready
        );
        assert_eq!(machine.state(), before.state());
        assert_eq!(machine.reconnect_attempts(), before.reconnect_attempts());

        // Discovering ignores Ready-ish events.
        let mut fresh = SessionMachine::new(SessionConfig::default());
        assert_eq!(
            fresh.handle(SessionEvent::OpenSucceeded),
            SessionState::Discovering
        );
        assert_eq!(
            fresh.handle(SessionEvent::InitSucceeded),
            SessionState::Discovering
        );
    }

    #[test]
    fn config_defaults_follow_plan() {
        let config = SessionConfig::default();
        assert_eq!(config.linux_reenumerate_ms, 1_500);
        assert_eq!(config.reconnect_interval_ms, 1_000);
        assert!((300..=500).contains(&config.debounce_ms));
        let expected = if cfg!(target_os = "linux") {
            config.linux_reenumerate_ms
        } else {
            config.debounce_ms
        };
        assert_eq!(config.debounce_for_current_os(), expected);
    }
}
