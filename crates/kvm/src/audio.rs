//! Audio session lifecycle state machine (plan §3.6 / Phase 4).
//!
//! The audio session is deliberately independent from video and serial: a
//! missing Openterface audio input, a denied microphone permission or an
//! output-device switch only affects audio (`audio_ok = false`, muted) and
//! never stops video or HID control.
//!
//! ```text
//! Idle --DevicesAvailable--> Connecting --StreamStarted--> Streaming
//!                                 |                            |
//!                                 +----StreamError------------>+--> Reconnecting
//!                                                              |        |
//!   Failed <--PermissionDenied / fatal StreamError-------------+        |
//!     ^                                                                |
//!     +---------------- DevicesAvailable / StreamStarted --------------+
//! ```
//!
//! The state machine itself is host-independent and unit tested; the macOS
//! `app` layer feeds it [`AudioSessionEvent`]s from CoreAudio discovery and
//! [`LoopbackStatus`] / [`LoopbackStats`] snapshots from the loopback thread.

use openterface_kvm_essential_audio::{AudioError, LoopbackStats, LoopbackStatus};

/// Lifecycle state of the audio loopback session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioSessionState {
    /// No Openterface audio input selected yet (staying silent).
    Idle,
    /// Devices selected; opening the capture/playback endpoints.
    Connecting,
    /// Target audio is being looped back to the default output device.
    Streaming,
    /// Device removed or transient error; waiting for reconnection.
    Reconnecting,
    /// Fatal error (for example microphone permission denied).
    Failed(String),
    /// Stopped by the user / session teardown.
    Stopped,
}

impl AudioSessionState {
    pub fn label(&self) -> &str {
        match self {
            AudioSessionState::Idle => "idle",
            AudioSessionState::Connecting => "connecting",
            AudioSessionState::Streaming => "streaming",
            AudioSessionState::Reconnecting => "reconnecting",
            AudioSessionState::Failed(_) => "failed",
            AudioSessionState::Stopped => "stopped",
        }
    }

    pub fn is_streaming(&self) -> bool {
        matches!(self, AudioSessionState::Streaming)
    }
}

/// Tunables for a session (mirrors [`openterface_kvm_essential_audio::LoopbackOptions`]).
#[derive(Debug, Clone, PartialEq)]
pub struct AudioSessionConfig {
    /// Initial volume in the 0.0..=1.0 range.
    pub initial_volume: f32,
    /// Start muted; the first successful stream fades in after `fade_in_delay_ms`.
    pub start_muted: bool,
    /// Delay before the first fade-in; `0` keeps the session muted until the
    /// user unmutes.
    pub fade_in_delay_ms: u64,
    /// Target ring-buffer latency in milliseconds (40-80 ms per plan §3.6).
    pub latency_ms: u32,
    /// Reconnect attempts before giving up; `0` means retry indefinitely.
    pub max_reconnect_attempts: u32,
}

impl Default for AudioSessionConfig {
    fn default() -> Self {
        Self {
            initial_volume: 0.8,
            start_muted: true,
            fade_in_delay_ms: 400,
            latency_ms: 60,
            max_reconnect_attempts: 0,
        }
    }
}

/// Inputs that drive the session state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioSessionEvent {
    /// An Openterface UAC input (and optional host output) was found.
    DevicesAvailable {
        input_uid: String,
        output_uid: Option<String>,
    },
    /// The Openterface audio input disappeared (unplug) or is absent.
    DevicesLost,
    /// The loopback thread reported `Streaming`.
    StreamStarted,
    /// A backend error occurred while opening or streaming.
    StreamError(AudioError),
    /// macOS microphone TCC permission was denied/restricted.
    PermissionDenied,
    /// The initial muted fade-in delay elapsed.
    FadeInDue,
    /// User toggled the mute switch.
    SetMuted(bool),
    /// User moved the volume slider (0..=100).
    SetVolume(u8),
    /// Session teardown.
    Stop,
}

/// Observable status for UI/status reporting (`audio_ok` / mute / permission).
#[derive(Debug, Clone, PartialEq)]
pub struct AudioSessionStatus {
    pub state: AudioSessionState,
    pub audio_ok: bool,
    pub muted: bool,
    pub volume_percent: u8,
    pub permission_denied: bool,
    pub input_uid: Option<String>,
    pub output_uid: Option<String>,
    pub reconnect_attempts: u32,
    pub last_error: Option<String>,
}

impl AudioSessionStatus {
    fn new(config: &AudioSessionConfig) -> Self {
        Self {
            state: AudioSessionState::Idle,
            audio_ok: false,
            muted: config.start_muted,
            volume_percent: (config.initial_volume.clamp(0.0, 1.0) * 100.0).round() as u8,
            permission_denied: false,
            input_uid: None,
            output_uid: None,
            reconnect_attempts: 0,
            last_error: None,
        }
    }

    /// Volume in the 0.0..=1.0 range expected by the loopback processor.
    pub fn volume(&self) -> f32 {
        f32::from(self.volume_percent) / 100.0
    }
}

/// Pure, host-independent audio session state machine.
#[derive(Debug, Clone)]
pub struct AudioSession {
    config: AudioSessionConfig,
    status: AudioSessionStatus,
    /// User explicitly muted (prevents the automatic fade-in from unmuting).
    user_muted: bool,
    /// Waiting for the post-connect fade-in.
    fade_in_pending: bool,
    /// Latched once the first stream started (first connect muted, then fade in).
    fade_in_done: bool,
}

impl AudioSession {
    pub fn new(config: AudioSessionConfig) -> Self {
        let status = AudioSessionStatus::new(&config);
        Self {
            config,
            status,
            user_muted: false,
            fade_in_pending: false,
            fade_in_done: false,
        }
    }

    pub fn config(&self) -> &AudioSessionConfig {
        &self.config
    }

    pub fn status(&self) -> &AudioSessionStatus {
        &self.status
    }

    /// Whether the fade-in delay is pending (the app should schedule
    /// [`AudioSessionEvent::FadeInDue`] after `fade_in_delay_ms`).
    pub fn fade_in_pending(&self) -> bool {
        self.fade_in_pending
    }

    /// Apply one event and return the resulting status.
    pub fn handle(&mut self, event: AudioSessionEvent) -> &AudioSessionStatus {
        // Stopped is terminal until new devices appear; late errors from the
        // loopback thread must not resurrect the session.
        if matches!(self.status.state, AudioSessionState::Stopped)
            && !matches!(
                event,
                AudioSessionEvent::DevicesAvailable { .. }
                    | AudioSessionEvent::SetMuted(_)
                    | AudioSessionEvent::SetVolume(_)
            )
        {
            return &self.status;
        }
        match event {
            AudioSessionEvent::DevicesAvailable {
                input_uid,
                output_uid,
            } => {
                self.status.input_uid = Some(input_uid);
                self.status.output_uid = output_uid;
                self.status.permission_denied = false;
                self.status.last_error = None;
                self.status.reconnect_attempts = 0;
                self.status.audio_ok = false;
                self.status.state = AudioSessionState::Connecting;
                // First connect starts muted and fades in later; reconnects
                // also fade in again from silence to avoid clicks.
                self.fade_in_pending = !self.user_muted && self.config.start_muted;
                if self.fade_in_pending {
                    self.status.muted = true;
                } else {
                    self.status.muted = self.user_muted;
                }
            }
            AudioSessionEvent::DevicesLost => {
                self.status.audio_ok = false;
                self.status.last_error = Some("Openterface audio input unavailable".to_string());
                if matches!(
                    self.status.state,
                    AudioSessionState::Stopped | AudioSessionState::Idle
                ) {
                    self.status.state = AudioSessionState::Idle;
                } else {
                    self.status.state = AudioSessionState::Reconnecting;
                    self.fade_in_pending = !self.user_muted;
                    if self.fade_in_pending {
                        self.status.muted = true;
                    }
                }
            }
            AudioSessionEvent::StreamStarted => {
                self.status.state = AudioSessionState::Streaming;
                self.status.audio_ok = true;
                self.status.permission_denied = false;
                self.status.reconnect_attempts = 0;
                if self.config.start_muted && !self.fade_in_done && !self.user_muted {
                    // First stream: stay muted until the fade-in event arrives.
                    if self.config.fade_in_delay_ms > 0 {
                        self.fade_in_pending = true;
                        self.status.muted = true;
                    } else {
                        self.status.muted = false;
                        self.fade_in_pending = false;
                    }
                    self.fade_in_done = true;
                } else if self.fade_in_pending && !self.user_muted {
                    self.status.muted = true;
                }
            }
            AudioSessionEvent::StreamError(error) => {
                self.status.audio_ok = false;
                self.status.last_error = Some(error.to_string());
                match error {
                    AudioError::PermissionDenied => {
                        self.permission_denied();
                    }
                    AudioError::Disconnected | AudioError::NotStarted => {
                        self.status.state = AudioSessionState::Reconnecting;
                        self.status.reconnect_attempts =
                            self.status.reconnect_attempts.saturating_add(1);
                        self.fade_in_pending = !self.user_muted;
                        if self.fade_in_pending {
                            self.status.muted = true;
                        }
                        if self.config.max_reconnect_attempts > 0
                            && self.status.reconnect_attempts >= self.config.max_reconnect_attempts
                        {
                            let message = format!(
                                "audio reconnect gave up after {} attempts: {error}",
                                self.status.reconnect_attempts
                            );
                            self.status.state = AudioSessionState::Failed(message.clone());
                            self.status.last_error = Some(message);
                        }
                    }
                    AudioError::Busy => {
                        self.status.state = AudioSessionState::Reconnecting;
                        self.status.reconnect_attempts =
                            self.status.reconnect_attempts.saturating_add(1);
                    }
                    other => {
                        self.status.state = AudioSessionState::Failed(other.to_string());
                    }
                }
            }
            AudioSessionEvent::PermissionDenied => {
                self.permission_denied();
            }
            AudioSessionEvent::FadeInDue => {
                if self.fade_in_pending && !self.user_muted {
                    self.fade_in_pending = false;
                    self.status.muted = false;
                    self.fade_in_done = true;
                }
            }
            AudioSessionEvent::SetMuted(muted) => {
                self.user_muted = muted;
                self.status.muted = muted;
                if !muted {
                    self.fade_in_pending = false;
                }
            }
            AudioSessionEvent::SetVolume(percent) => {
                self.status.volume_percent = percent.min(100);
            }
            AudioSessionEvent::Stop => {
                self.status.state = AudioSessionState::Stopped;
                self.status.audio_ok = false;
                self.fade_in_pending = false;
            }
        }
        &self.status
    }

    fn permission_denied(&mut self) {
        self.status.permission_denied = true;
        self.status.audio_ok = false;
        self.status.muted = true;
        self.fade_in_pending = false;
        self.status.last_error = Some("microphone permission denied".to_string());
        self.status.state = AudioSessionState::Failed("microphone permission denied".to_string());
    }

    /// Mirror a snapshot from the loopback thread into the session state.
    ///
    /// Used by the app layer so the UI/status reports the same lifecycle as
    /// the audio thread; errors from the loopback are mapped like
    /// [`AudioSessionEvent::StreamError`].
    pub fn sync_from_stats(&mut self, stats: &LoopbackStats) {
        if matches!(self.status.state, AudioSessionState::Stopped) {
            return;
        }
        match &stats.status {
            LoopbackStatus::Starting => {
                if matches!(
                    self.status.state,
                    AudioSessionState::Idle
                        | AudioSessionState::Reconnecting
                        | AudioSessionState::Failed(_)
                ) {
                    self.status.state = AudioSessionState::Connecting;
                }
                self.status.audio_ok = false;
            }
            LoopbackStatus::Streaming => {
                if !matches!(self.status.state, AudioSessionState::Streaming) {
                    self.handle(AudioSessionEvent::StreamStarted);
                }
                self.status.audio_ok = true;
            }
            LoopbackStatus::Reconnecting => {
                if !matches!(self.status.state, AudioSessionState::Reconnecting) {
                    self.status.state = AudioSessionState::Reconnecting;
                }
                self.status.audio_ok = false;
            }
            LoopbackStatus::Stopped => {
                self.status.state = AudioSessionState::Stopped;
                self.status.audio_ok = false;
            }
            LoopbackStatus::Failed(message) => {
                if message.to_lowercase().contains("permission") {
                    self.permission_denied();
                } else {
                    self.status.state = AudioSessionState::Failed(message.clone());
                    self.status.audio_ok = false;
                }
            }
        }
        if let Some(error) = &stats.last_error {
            self.status.last_error = Some(error.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn devices() -> AudioSessionEvent {
        AudioSessionEvent::DevicesAvailable {
            input_uid: "in-uid".to_string(),
            output_uid: Some("out-uid".to_string()),
        }
    }

    #[test]
    fn first_connect_starts_muted_then_fades_in() {
        let mut session = AudioSession::new(AudioSessionConfig::default());
        assert_eq!(session.status().state, AudioSessionState::Idle);
        assert!(!session.status().audio_ok);
        assert!(session.status().muted);

        session.handle(devices());
        assert_eq!(session.status().state, AudioSessionState::Connecting);
        assert_eq!(session.status().input_uid.as_deref(), Some("in-uid"));
        assert_eq!(session.status().output_uid.as_deref(), Some("out-uid"));
        assert!(!session.status().audio_ok);

        session.handle(AudioSessionEvent::StreamStarted);
        assert_eq!(session.status().state, AudioSessionState::Streaming);
        assert!(session.status().audio_ok);
        // First connect: muted until the fade-in delay elapses.
        assert!(session.status().muted);
        assert!(session.fade_in_pending());

        session.handle(AudioSessionEvent::FadeInDue);
        assert!(!session.status().muted);
        assert!(!session.fade_in_pending());
        assert!(session.status().audio_ok);
    }

    #[test]
    fn user_mute_is_respected_and_fade_in_does_not_override_it() {
        let mut session = AudioSession::new(AudioSessionConfig::default());
        session.handle(devices());
        session.handle(AudioSessionEvent::StreamStarted);
        session.handle(AudioSessionEvent::SetMuted(true));
        session.handle(AudioSessionEvent::FadeInDue);
        assert!(session.status().muted);

        session.handle(AudioSessionEvent::SetMuted(false));
        assert!(!session.status().muted);

        // Volume slider clamps to 0..=100 and maps to 0.0..=1.0.
        session.handle(AudioSessionEvent::SetVolume(35));
        assert_eq!(session.status().volume_percent, 35);
        assert!((session.status().volume() - 0.35).abs() < 1e-6);
        session.handle(AudioSessionEvent::SetVolume(250));
        assert_eq!(session.status().volume_percent, 100);
    }

    #[test]
    fn zero_fade_delay_unmutes_immediately_on_first_stream() {
        let config = AudioSessionConfig {
            fade_in_delay_ms: 0,
            ..AudioSessionConfig::default()
        };
        let mut session = AudioSession::new(config);
        session.handle(devices());
        session.handle(AudioSessionEvent::StreamStarted);
        assert!(!session.status().muted);
        assert!(!session.fade_in_pending());
    }

    #[test]
    fn unplug_moves_to_reconnecting_and_fades_in_on_reappearance() {
        let mut session = AudioSession::new(AudioSessionConfig::default());
        session.handle(devices());
        session.handle(AudioSessionEvent::StreamStarted);
        session.handle(AudioSessionEvent::FadeInDue);
        assert!(!session.status().muted);

        session.handle(AudioSessionEvent::DevicesLost);
        assert_eq!(session.status().state, AudioSessionState::Reconnecting);
        assert!(!session.status().audio_ok);
        assert!(session.status().muted);

        // Device reappears: connecting -> streaming -> fade in again.
        session.handle(devices());
        assert_eq!(session.status().state, AudioSessionState::Connecting);
        session.handle(AudioSessionEvent::StreamStarted);
        assert!(session.status().muted);
        session.handle(AudioSessionEvent::FadeInDue);
        assert!(!session.status().muted);
        assert!(session.status().audio_ok);
    }

    #[test]
    fn transient_disconnect_retries_and_can_give_up() {
        let config = AudioSessionConfig {
            max_reconnect_attempts: 2,
            ..AudioSessionConfig::default()
        };
        let mut session = AudioSession::new(config);
        session.handle(devices());
        session.handle(AudioSessionEvent::StreamStarted);

        session.handle(AudioSessionEvent::StreamError(AudioError::Disconnected));
        assert_eq!(session.status().state, AudioSessionState::Reconnecting);
        assert_eq!(session.status().reconnect_attempts, 1);
        assert!(!session.status().audio_ok);

        session.handle(AudioSessionEvent::StreamStarted);
        assert_eq!(session.status().state, AudioSessionState::Streaming);
        assert_eq!(session.status().reconnect_attempts, 0);

        session.handle(AudioSessionEvent::StreamError(AudioError::Disconnected));
        session.handle(AudioSessionEvent::StreamError(AudioError::NotStarted));
        assert_eq!(session.status().reconnect_attempts, 2);
        assert!(matches!(
            session.status().state,
            AudioSessionState::Failed(_)
        ));
        assert!(!session.status().audio_ok);
    }

    #[test]
    fn permission_denied_only_affects_audio_status() {
        let mut session = AudioSession::new(AudioSessionConfig::default());
        session.handle(devices());
        session.handle(AudioSessionEvent::PermissionDenied);
        assert!(session.status().permission_denied);
        assert!(!session.status().audio_ok);
        assert!(session.status().muted);
        assert_eq!(session.status().state.label(), "failed");
        assert!(session.status().last_error.is_some());

        // A later explicit retry with granted permission clears the flag.
        session.handle(devices());
        session.handle(AudioSessionEvent::StreamStarted);
        assert!(!session.status().permission_denied);
        assert!(session.status().audio_ok);
    }

    #[test]
    fn stop_is_terminal_until_devices_reappear() {
        let mut session = AudioSession::new(AudioSessionConfig::default());
        session.handle(devices());
        session.handle(AudioSessionEvent::StreamStarted);
        session.handle(AudioSessionEvent::Stop);
        assert_eq!(session.status().state, AudioSessionState::Stopped);
        assert!(!session.status().audio_ok);

        // Late loopback snapshots do not resurrect a stopped session.
        session.handle(AudioSessionEvent::StreamError(AudioError::Disconnected));
        session.handle(AudioSessionEvent::DevicesLost);
        assert_eq!(session.status().state, AudioSessionState::Stopped);
    }

    #[test]
    fn sync_from_stats_mirrors_loopback_lifecycle() {
        let mut session = AudioSession::new(AudioSessionConfig::default());
        let mut stats = LoopbackStats {
            status: LoopbackStatus::Starting,
            ..LoopbackStats::default()
        };
        session.sync_from_stats(&stats);
        assert_eq!(session.status().state, AudioSessionState::Connecting);

        stats.status = LoopbackStatus::Streaming;
        session.sync_from_stats(&stats);
        assert_eq!(session.status().state, AudioSessionState::Streaming);
        assert!(session.status().audio_ok);

        stats.status = LoopbackStatus::Reconnecting;
        stats.last_error = Some("device disconnected".to_string());
        session.sync_from_stats(&stats);
        assert_eq!(session.status().state, AudioSessionState::Reconnecting);
        assert!(!session.status().audio_ok);
        assert_eq!(
            session.status().last_error.as_deref(),
            Some("device disconnected")
        );

        stats.status = LoopbackStatus::Failed("permission denied".to_string());
        session.sync_from_stats(&stats);
        assert!(session.status().permission_denied);
        assert!(!session.status().audio_ok);

        stats.status = LoopbackStatus::Stopped;
        session.sync_from_stats(&stats);
        assert_eq!(session.status().state, AudioSessionState::Stopped);
    }
}
