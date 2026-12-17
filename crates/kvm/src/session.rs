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
    /// Unified hot-plug poll interval (HID/serial/camera/audio).
    pub hotplug_poll_ms: u64,
    /// Interval between enumeration polls/reconnect attempts.
    pub reconnect_interval_ms: u64,
    /// Consecutive `ReconnectFailed` / reconnect-cycle open+init failures
    /// before giving up.
    pub max_reconnect_attempts: u32,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            debounce_ms: 400,
            linux_reenumerate_ms: 1_500,
            hotplug_poll_ms: 1_000,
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

/// Coarse classification of open/init errors used by the retry policy and UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorClass {
    /// Timeouts, I/O errors and busy ports: retry after the reconnect interval.
    Transient,
    /// Device vanished / port not found: wait for re-enumeration.
    Unplugged,
    /// Permission or TCC denial: retry but keep the actionable message visible.
    Permission,
    /// Unsupported chip/format/configuration: retrying usually cannot help.
    Unsupported,
}

impl ErrorClass {
    pub fn label(self) -> &'static str {
        match self {
            ErrorClass::Transient => "transient",
            ErrorClass::Unplugged => "unplugged",
            ErrorClass::Permission => "permission",
            ErrorClass::Unsupported => "unsupported",
        }
    }
}

/// Classify an open/init error message (host-independent keyword rules).
pub fn classify_session_error(message: &str) -> ErrorClass {
    let lowercase = message.to_ascii_lowercase();
    if lowercase.contains("permission")
        || lowercase.contains("denied")
        || lowercase.contains("not authorized")
    {
        return ErrorClass::Permission;
    }
    if lowercase.contains("not found")
        || lowercase.contains("no such")
        || lowercase.contains("no matched")
        || lowercase.contains("disconnected")
        || lowercase.contains("unplugged")
        || lowercase.contains("no video capture device")
    {
        return ErrorClass::Unplugged;
    }
    if lowercase.contains("unsupported") || lowercase.contains("no supported") {
        return ErrorClass::Unsupported;
    }
    ErrorClass::Transient
}

/// Pure transition engine for the KVM session.
#[derive(Debug, Clone)]
pub struct SessionMachine {
    config: SessionConfig,
    state: SessionState,
    reconnect_attempts: u32,
    last_error: Option<String>,
    /// True once a reconnect attempt passed through `ReconnectSucceeded` in
    /// the current outage; open/init failures are then counted against the
    /// retry budget instead of resetting it.
    reconnect_cycle: bool,
}

impl SessionMachine {
    pub fn new(config: SessionConfig) -> Self {
        Self {
            config,
            state: SessionState::Discovering,
            reconnect_attempts: 0,
            last_error: None,
            reconnect_cycle: false,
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
                self.reconnect_cycle = false;
            }
            (S::Discovering, E::DeviceFound) => {
                self.state = S::Opening;
                self.reconnect_cycle = false;
            }
            (S::Opening, E::OpenSucceeded) => {
                self.state = S::Initializing;
            }
            (S::Opening, E::OpenFailed(reason)) => {
                if self.reconnect_cycle {
                    self.record_failure(Some(reason));
                } else {
                    self.enter_reconnecting(Some(reason));
                }
            }
            (S::Opening, E::DeviceLost) => {
                self.enter_reconnecting(None);
            }
            (S::Initializing, E::InitSucceeded) => {
                self.state = S::Ready;
                self.reconnect_attempts = 0;
                self.reconnect_cycle = false;
                self.last_error = None;
            }
            (S::Initializing, E::InitFailed(reason)) => {
                if self.reconnect_cycle {
                    self.record_failure(Some(reason));
                } else {
                    self.enter_reconnecting(Some(reason));
                }
            }
            (S::Initializing, E::DeviceLost) => {
                self.enter_reconnecting(None);
            }
            (S::Ready, E::DeviceLost) => {
                self.enter_reconnecting(None);
            }
            (S::Reconnecting, E::ReconnectSucceeded) => {
                self.state = S::Opening;
                self.reconnect_cycle = true;
            }
            (S::Reconnecting, E::ReconnectFailed) => {
                self.record_failure(None);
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
        self.reconnect_cycle = false;
        self.state = SessionState::Reconnecting;
    }

    /// Count a failed reconnect-cycle attempt; exhaust the budget into the
    /// terminal `Disconnected` state when `max_reconnect_attempts` is reached.
    fn record_failure(&mut self, error: Option<String>) {
        if let Some(error) = error {
            self.last_error = Some(error);
        }
        self.reconnect_attempts = self.reconnect_attempts.saturating_add(1);
        if self.reconnect_attempts >= self.config.max_reconnect_attempts.max(1) {
            self.last_error = Some("reconnect attempts exhausted".to_string());
            self.state = SessionState::Disconnected;
        } else {
            self.state = SessionState::Reconnecting;
        }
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
        assert_eq!(config.hotplug_poll_ms, 1_000);
        assert!((300..=500).contains(&config.debounce_ms));
        let expected = if cfg!(target_os = "linux") {
            config.linux_reenumerate_ms
        } else {
            config.debounce_ms
        };
        assert_eq!(config.debounce_for_current_os(), expected);
    }

    fn machine_in_state(state: SessionState) -> SessionMachine {
        let mut machine = SessionMachine::new(SessionConfig::default());
        match state {
            SessionState::Discovering => {}
            SessionState::Opening => {
                machine.handle(SessionEvent::DeviceFound);
            }
            SessionState::Initializing => {
                machine.handle(SessionEvent::DeviceFound);
                machine.handle(SessionEvent::OpenSucceeded);
            }
            SessionState::Ready => {
                machine.handle(SessionEvent::DeviceFound);
                machine.handle(SessionEvent::OpenSucceeded);
                machine.handle(SessionEvent::InitSucceeded);
            }
            SessionState::Reconnecting => {
                machine.handle(SessionEvent::DeviceFound);
                machine.handle(SessionEvent::OpenSucceeded);
                machine.handle(SessionEvent::InitSucceeded);
                machine.handle(SessionEvent::DeviceLost);
            }
            SessionState::Disconnected => {
                machine.handle(SessionEvent::Shutdown);
            }
        }
        assert_eq!(machine.state(), state);
        machine
    }

    #[test]
    fn transition_table_is_exhaustively_covered() {
        use SessionEvent as E;
        use SessionState as S;
        let states = [
            S::Discovering,
            S::Opening,
            S::Initializing,
            S::Ready,
            S::Reconnecting,
            S::Disconnected,
        ];
        let events = [
            E::DeviceFound,
            E::OpenSucceeded,
            E::OpenFailed("open failed".into()),
            E::InitSucceeded,
            E::InitFailed("init failed".into()),
            E::DeviceLost,
            E::ReconnectSucceeded,
            E::ReconnectFailed,
            E::Shutdown,
        ];
        // Independent transition table from the plan.
        let expected = |state: S, event: &E| -> S {
            match (&event, state) {
                (E::Shutdown, _) => S::Disconnected,
                (_, S::Disconnected) => S::Disconnected,
                (E::DeviceFound, S::Discovering) => S::Opening,
                (E::OpenSucceeded, S::Opening) => S::Initializing,
                (E::OpenFailed(_), S::Opening) => S::Reconnecting,
                (E::InitSucceeded, S::Initializing) => S::Ready,
                (E::InitFailed(_), S::Initializing) => S::Reconnecting,
                (E::DeviceLost, S::Opening | S::Initializing | S::Ready) => S::Reconnecting,
                (E::ReconnectSucceeded, S::Reconnecting) => S::Opening,
                (E::ReconnectFailed, S::Reconnecting) => S::Reconnecting,
                _ => state,
            }
        };
        for state in states {
            for event in &events {
                let mut machine = machine_in_state(state);
                let next = machine.handle(event.clone());
                assert_eq!(
                    next,
                    expected(state, event),
                    "state {state:?} + event {event:?}"
                );
                assert_eq!(machine.state(), next);
                // Shutdown is always terminal.
                if matches!(event, E::Shutdown) || state == S::Disconnected {
                    assert_eq!(machine.state(), S::Disconnected);
                }
            }
        }
    }

    #[test]
    fn open_and_init_failures_during_reconnect_cycle_count_attempts() {
        let config = SessionConfig {
            max_reconnect_attempts: 2,
            ..SessionConfig::default()
        };
        let mut machine = ready_machine_with(config);
        machine.handle(SessionEvent::DeviceLost);
        assert_eq!(machine.state(), SessionState::Reconnecting);

        // Attempt 1: open fails.
        machine.handle(SessionEvent::ReconnectSucceeded);
        assert_eq!(machine.state(), SessionState::Opening);
        machine.handle(SessionEvent::OpenFailed("serial busy".into()));
        assert_eq!(machine.state(), SessionState::Reconnecting);
        assert_eq!(machine.reconnect_attempts(), 1);
        assert_eq!(machine.last_error(), Some("serial busy"));

        // Attempt 2: init fails, exhausting the budget (max 2).
        machine.handle(SessionEvent::ReconnectSucceeded);
        machine.handle(SessionEvent::OpenSucceeded);
        assert_eq!(machine.state(), SessionState::Initializing);
        machine.handle(SessionEvent::InitFailed("hid timeout".into()));
        assert_eq!(machine.state(), SessionState::Disconnected);
        assert_eq!(machine.reconnect_attempts(), 2);
        assert_eq!(machine.last_error(), Some("reconnect attempts exhausted"));
        assert!(machine.handle(SessionEvent::DeviceFound) == SessionState::Disconnected);
    }

    #[test]
    fn ready_clears_error_after_successful_recovery() {
        let mut machine = ready_machine();
        machine.handle(SessionEvent::DeviceLost);
        machine.handle(SessionEvent::ReconnectSucceeded);
        machine.handle(SessionEvent::OpenFailed("transient".into()));
        assert_eq!(machine.last_error(), Some("transient"));
        machine.handle(SessionEvent::ReconnectSucceeded);
        machine.handle(SessionEvent::OpenSucceeded);
        machine.handle(SessionEvent::InitSucceeded);
        assert_eq!(machine.state(), SessionState::Ready);
        assert_eq!(machine.last_error(), None);
        assert_eq!(machine.reconnect_attempts(), 0);
    }

    #[test]
    fn error_classification_covers_common_failures() {
        assert_eq!(
            classify_session_error("serial port not found"),
            ErrorClass::Unplugged
        );
        assert_eq!(
            classify_session_error("no matched Openterface serial device"),
            ErrorClass::Unplugged
        );
        assert_eq!(
            classify_session_error("no video capture device found"),
            ErrorClass::Unplugged
        );
        assert_eq!(
            classify_session_error("permission denied by TCC"),
            ErrorClass::Permission
        );
        assert_eq!(
            classify_session_error("microphone access is denied"),
            ErrorClass::Permission
        );
        assert_eq!(
            classify_session_error("device exposes no supported capture format"),
            ErrorClass::Unsupported
        );
        assert_eq!(
            classify_session_error("serial response timed out"),
            ErrorClass::Transient
        );
        assert_eq!(classify_session_error("io error"), ErrorClass::Transient);
        assert_eq!(ErrorClass::Transient.label(), "transient");
    }
}
