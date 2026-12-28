//! Session orchestrator (plan Phase 6).
//!
//! [`SessionOrchestrator`] combines the pure [`SessionMachine`] transition
//! engine, the debounced [`HotplugTracker`] and a host-provided
//! [`SessionBackend`] that owns the real resources (serial transport, chip
//! control session, video pipeline, audio loopback, input router).
//!
//! Lifecycle rules enforced here:
//!
//! - **Open order**: `open_serial` -> `open_control` -> `open_video` ->
//!   `open_audio` (video/audio only when their subsystem is present).
//! - **Close order**: `release_input` -> `close_serial` -> `close_control` ->
//!   `stop_video` -> `stop_audio`. Input is released while the serial link is
//!   still open so the target never keeps a stuck key/button.
//! - **Single serial handle**: every `open_serial` is preceded by a close and
//!   the orchestrator tracks the opened resources so no path opens twice.
//! - **Retry policy**: missing devices wait in `Reconnecting` until they
//!   re-enumerate (no retry storm); consecutive open/init failures are
//!   bounded by `max_reconnect_attempts` and spaced by
//!   `reconnect_interval_ms`. Subsystem-only losses (camera/audio) restart
//!   just that subsystem while the session stays `Ready`.
//!
//! The orchestrator is host-independent; `openterface-kvm-essential-app` implements
//! [`SessionBackend`] with the macOS backends and tests inject a recording
//! fake backend.

use std::time::{Duration, Instant};

use crate::hotplug::{DevicePresence, HotplugTracker};
use crate::session::{
    classify_session_error, ErrorClass, SessionConfig, SessionEvent, SessionMachine, SessionState,
};

/// Booleans derived from the stable [`DevicePresence`] snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LinkPresence {
    pub hid: bool,
    pub serial: bool,
    pub camera: bool,
    pub audio: bool,
}

impl From<&DevicePresence> for LinkPresence {
    fn from(presence: &DevicePresence) -> Self {
        Self {
            hid: presence.has(crate::hotplug::Subsystem::Hid),
            serial: presence.has(crate::hotplug::Subsystem::Serial),
            camera: presence.has(crate::hotplug::Subsystem::Camera),
            audio: presence.has(crate::hotplug::Subsystem::Audio),
        }
    }
}

/// Host resource operations driven by [`SessionOrchestrator`].
pub trait SessionBackend {
    /// Send an all-release input report (best effort while the serial link is
    /// still open) and drop any pointer capture.
    fn release_input(&mut self);
    /// Close and release the serial transport (`op_native_transport_release`
    /// runs when the Core transport is dropped).
    fn close_serial(&mut self);
    /// Close the chip/control session (HID session + controller).
    fn close_control(&mut self);
    /// Stop the video capture pipeline.
    fn stop_video(&mut self);
    /// Stop the audio loopback.
    fn stop_audio(&mut self);
    /// Open the single serial transport and bind the control session.
    fn open_serial(&mut self) -> Result<(), String>;
    /// Whether an asynchronous serial open is still in progress. While true
    /// the orchestrator waits without counting a reconnect failure.
    fn serial_open_in_progress(&mut self) -> bool {
        false
    }
    /// Abandon any pending asynchronous serial open (restart/shutdown).
    fn cancel_serial_open(&mut self) {}
    /// True when the serial link is optional (video-only/degraded fallback).
    fn serial_link_optional(&self) -> bool {
        false
    }
    /// Open/bind the chip control session.
    fn open_control(&mut self) -> Result<(), String>;
    /// Start video capture.
    fn start_video(&mut self) -> Result<(), String>;
    /// Start audio loopback (best effort: failures keep the session alive).
    fn start_audio(&mut self) -> Result<(), String>;
}

/// Orchestrates the session state machine, hot-plug debounce and backend.
pub struct SessionOrchestrator<B: SessionBackend> {
    config: SessionConfig,
    machine: SessionMachine,
    backend: B,
    tracker: HotplugTracker,
    next_retry_at: Option<Instant>,
    resources_active: bool,
    serial_open: bool,
    control_open: bool,
    video_started: bool,
    audio_started: bool,
    audio_attempted: bool,
    video_expected: bool,
    hid_expected: bool,
    serial_expected: bool,
    video_error: Option<String>,
    audio_error: Option<String>,
    last_error_class: Option<ErrorClass>,
}

impl<B: SessionBackend> SessionOrchestrator<B> {
    pub fn new(config: SessionConfig, backend: B) -> Self {
        Self {
            config,
            machine: SessionMachine::new(config),
            backend,
            tracker: HotplugTracker::new(config),
            next_retry_at: None,
            resources_active: false,
            serial_open: false,
            control_open: false,
            video_started: false,
            audio_started: false,
            audio_attempted: false,
            video_expected: false,
            hid_expected: false,
            serial_expected: false,
            video_error: None,
            audio_error: None,
            last_error_class: None,
        }
    }

    pub fn config(&self) -> SessionConfig {
        self.config
    }

    pub fn machine(&self) -> &SessionMachine {
        &self.machine
    }

    pub fn state(&self) -> SessionState {
        self.machine.state()
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    pub fn backend_mut(&mut self) -> &mut B {
        &mut self.backend
    }

    pub fn poll_interval(&self) -> Duration {
        self.tracker.poll_interval()
    }

    /// Whether a hot-plug enumeration poll is due at `now`.
    pub fn poll_due(&self, now: Instant, last_poll: Option<Instant>) -> bool {
        self.tracker.poll_due(now, last_poll)
    }

    /// Snapshot waiting for its debounce window, if any. Hosts re-observe it
    /// between enumeration polls so the debounce window commits promptly.
    pub fn pending_presence(&self) -> Option<DevicePresence> {
        self.tracker.pending().cloned()
    }

    /// Last error classification from an open/init failure.
    pub fn last_error_class(&self) -> Option<ErrorClass> {
        self.last_error_class
    }

    /// Last non-fatal video restart error (subsystem recovered while Ready).
    pub fn video_error(&self) -> Option<&str> {
        self.video_error.as_deref()
    }

    /// Last non-fatal audio start/restart error.
    pub fn audio_error(&self) -> Option<&str> {
        self.audio_error.as_deref()
    }

    pub fn video_started(&self) -> bool {
        self.video_started
    }

    pub fn audio_started(&self) -> bool {
        self.audio_started
    }

    pub fn serial_open(&self) -> bool {
        self.serial_open
    }

    pub fn control_open(&self) -> bool {
        self.control_open
    }

    /// Feed a freshly polled device-presence snapshot at `now`.
    pub fn poll(&mut self, now: Instant, snapshot: DevicePresence) {
        let committed = self.tracker.observe(now, snapshot);
        let _ = committed;
        self.step(now);
    }

    /// Cheap per-frame tick: only acts when a reconnect retry is due.
    pub fn tick(&mut self, now: Instant) {
        if self.machine.state() == SessionState::Reconnecting
            && self.next_retry_at.is_some_and(|due| now >= due)
        {
            self.step(now);
        }
    }

    fn step(&mut self, now: Instant) {
        let presence = LinkPresence::from(self.tracker.stable());
        match self.machine.state() {
            SessionState::Discovering => {
                // Video-composite boards (for example the V3 MS2109S revision
                // exposing only the camera/HID interface) have no serial
                // transport; open a video-only session for them as well.
                if presence.serial || presence.camera {
                    if self.backend.serial_open_in_progress() {
                        return;
                    }
                    self.machine.handle(SessionEvent::DeviceFound);
                    self.begin_open(now, presence);
                }
            }
            SessionState::Reconnecting => {
                if (presence.serial || presence.camera)
                    && self.next_retry_at.is_none_or(|due| now >= due)
                {
                    if self.backend.serial_open_in_progress() {
                        return;
                    }
                    self.next_retry_at = None;
                    self.machine.handle(SessionEvent::ReconnectSucceeded);
                    self.begin_open(now, presence);
                }
            }
            SessionState::Ready => self.step_ready(now, presence),
            SessionState::Opening | SessionState::Initializing | SessionState::Disconnected => {}
        }
    }

    fn step_ready(&mut self, now: Instant, presence: LinkPresence) {
        // A session that opened in degraded mode may attach the serial link
        // later (background retry once the re-enumerated node appears). From
        // then on the link is required again, so losing it must tear the
        // session down and reopen the port instead of keeping a stale handle.
        if !self.serial_expected && presence.serial && !self.backend.serial_link_optional() {
            self.serial_expected = true;
        }
        // Losing the serial transport (or the control HID interface that was
        // present at connect) means the composite device went away. Video-only
        // boards never had a serial transport, so its absence is expected.
        let control_lost =
            (self.serial_expected && !presence.serial) || (self.hid_expected && !presence.hid);
        if control_lost {
            self.machine.handle(SessionEvent::DeviceLost);
            self.teardown();
            self.video_expected = false;
            self.next_retry_at = if self.machine.state() == SessionState::Reconnecting {
                Some(now + Duration::from_millis(self.config.reconnect_interval_ms))
            } else {
                None
            };
            return;
        }

        // Video-only loss/recovery keeps the session Ready.
        if self.video_started && !presence.camera {
            self.backend.stop_video();
            self.video_started = false;
        } else if !self.video_started && presence.camera && self.video_expected {
            match self.backend.start_video() {
                Ok(()) => {
                    self.video_started = true;
                    self.video_error = None;
                }
                Err(error) => {
                    self.video_error = Some(error);
                }
            }
        }

        // Audio-only loss/recovery.
        if !presence.audio {
            if self.audio_started {
                self.backend.stop_audio();
                self.audio_started = false;
            }
            self.audio_attempted = false;
        } else if !self.audio_started && !self.audio_attempted {
            self.audio_attempted = true;
            match self.backend.start_audio() {
                Ok(()) => {
                    self.audio_started = true;
                    self.audio_error = None;
                }
                Err(error) => {
                    self.audio_error = Some(error);
                }
            }
        }
    }

    fn begin_open(&mut self, now: Instant, presence: LinkPresence) {
        self.next_retry_at = None;
        self.serial_expected = presence.serial;

        if let Err(error) = self.backend.open_serial() {
            self.last_error_class = Some(classify_session_error(&error));
            self.machine.handle(SessionEvent::OpenFailed(error));
            self.after_failure(now);
            return;
        }
        // A backend may fall back to a video-only session when the serial
        // port cannot be opened; do not treat later serial absence as loss.
        self.serial_expected = presence.serial && !self.backend.serial_link_optional();
        self.serial_open = true;
        self.resources_active = true;

        if let Err(error) = self.backend.open_control() {
            self.last_error_class = Some(classify_session_error(&error));
            self.machine.handle(SessionEvent::OpenFailed(error));
            self.teardown();
            self.after_failure(now);
            return;
        }
        self.control_open = true;
        self.machine.handle(SessionEvent::OpenSucceeded);

        self.begin_init(now, presence);
    }

    fn begin_init(&mut self, now: Instant, presence: LinkPresence) {
        self.hid_expected = presence.hid;
        // Video is expected to run whenever the camera appears, including
        // after a camera-only hot-plug that happened to be late at connect.
        self.video_expected = true;

        if presence.camera {
            match self.backend.start_video() {
                Ok(()) => {
                    self.video_started = true;
                    self.video_error = None;
                }
                Err(error) => {
                    self.last_error_class = Some(classify_session_error(&error));
                    self.machine.handle(SessionEvent::InitFailed(error));
                    self.teardown();
                    self.after_failure(now);
                    return;
                }
            }
        }

        if presence.audio {
            self.audio_attempted = true;
            match self.backend.start_audio() {
                Ok(()) => {
                    self.audio_started = true;
                    self.audio_error = None;
                }
                Err(error) => {
                    // Audio is optional: keep video/control running.
                    self.audio_error = Some(error);
                    self.audio_started = false;
                }
            }
        }

        self.machine.handle(SessionEvent::InitSucceeded);
        self.last_error_class = None;
    }

    fn after_failure(&mut self, now: Instant) {
        if self.machine.state() == SessionState::Reconnecting {
            self.next_retry_at =
                Some(now + Duration::from_millis(self.config.reconnect_interval_ms));
        } else {
            self.next_retry_at = None;
            if self.resources_active {
                self.teardown();
            }
        }
    }

    /// Ordered teardown: release input while serial is still open, then close
    /// transport/controller and stop media threads.
    fn teardown(&mut self) {
        self.backend.cancel_serial_open();
        if !self.resources_active
            && !self.serial_open
            && !self.control_open
            && !self.video_started
            && !self.audio_started
        {
            return;
        }
        self.backend.release_input();
        self.backend.close_serial();
        self.backend.close_control();
        self.backend.stop_video();
        self.backend.stop_audio();
        self.resources_active = false;
        self.serial_open = false;
        self.control_open = false;
        self.video_started = false;
        self.audio_started = false;
        self.audio_attempted = false;
        self.serial_expected = false;
    }

    /// Restart the video subsystem while `Ready` (for example after the
    /// capture pipeline reported a fatal error while the camera is still
    /// present). Keeps control/audio/input running.
    pub fn restart_video(&mut self) {
        if self.machine.state() != SessionState::Ready {
            return;
        }
        if self.video_started {
            self.backend.stop_video();
            self.video_started = false;
        }
        match self.backend.start_video() {
            Ok(()) => {
                self.video_started = true;
                self.video_error = None;
            }
            Err(error) => {
                self.video_error = Some(error);
            }
        }
    }

    /// Shut the session down and release every resource.
    pub fn shutdown(&mut self) {
        self.machine.handle(SessionEvent::Shutdown);
        self.teardown();
        self.next_retry_at = None;
    }

    /// Restart discovery from scratch (user selected another device or hit
    /// retry after `Disconnected`). Releases active resources first.
    pub fn restart(&mut self) {
        self.teardown();
        self.machine = SessionMachine::new(self.config);
        self.tracker.reset();
        self.next_retry_at = None;
        self.resources_active = false;
        self.serial_open = false;
        self.control_open = false;
        self.video_started = false;
        self.audio_started = false;
        self.audio_attempted = false;
        self.video_expected = false;
        self.hid_expected = false;
        self.serial_expected = false;
        self.video_error = None;
        self.audio_error = None;
        self.last_error_class = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hotplug::Subsystem;

    #[derive(Default)]
    struct FakeBackend {
        ops: Vec<String>,
        open_serial_errors: Vec<String>,
        open_control_errors: Vec<String>,
        start_video_errors: Vec<String>,
        start_audio_errors: Vec<String>,
        serial_open: bool,
        control_open: bool,
        video_started: bool,
        audio_started: bool,
        serial_pending: bool,
        serial_optional: bool,
    }

    impl FakeBackend {
        fn record(&mut self, op: &str, errors: &mut Vec<String>) -> Result<(), String> {
            self.ops.push(op.to_string());
            if !errors.is_empty() {
                return Err(errors.remove(0));
            }
            Ok(())
        }
    }

    impl SessionBackend for FakeBackend {
        fn release_input(&mut self) {
            self.ops.push("release_input".into());
        }
        fn close_serial(&mut self) {
            self.ops.push("close_serial".into());
            self.serial_open = false;
        }
        fn close_control(&mut self) {
            self.ops.push("close_control".into());
            self.control_open = false;
        }
        fn stop_video(&mut self) {
            self.ops.push("stop_video".into());
            self.video_started = false;
        }
        fn stop_audio(&mut self) {
            self.ops.push("stop_audio".into());
            self.audio_started = false;
        }
        fn open_serial(&mut self) -> Result<(), String> {
            if self.serial_open {
                self.ops.push("duplicate_open_serial".into());
                return Err("duplicate serial open".into());
            }
            let mut errors = std::mem::take(&mut self.open_serial_errors);
            let result = self.record("open_serial", &mut errors);
            self.open_serial_errors = errors;
            if result.is_ok() {
                self.serial_open = true;
            }
            result
        }
        fn open_control(&mut self) -> Result<(), String> {
            if self.control_open {
                self.ops.push("duplicate_open_control".into());
                return Err("duplicate control open".into());
            }
            let mut errors = std::mem::take(&mut self.open_control_errors);
            let result = self.record("open_control", &mut errors);
            self.open_control_errors = errors;
            if result.is_ok() {
                self.control_open = true;
            }
            result
        }
        fn start_video(&mut self) -> Result<(), String> {
            if self.video_started {
                self.ops.push("duplicate_start_video".into());
            }
            let mut errors = std::mem::take(&mut self.start_video_errors);
            let result = self.record("start_video", &mut errors);
            self.start_video_errors = errors;
            if result.is_ok() {
                self.video_started = true;
            }
            result
        }
        fn start_audio(&mut self) -> Result<(), String> {
            if self.audio_started {
                self.ops.push("duplicate_start_audio".into());
            }
            let mut errors = std::mem::take(&mut self.start_audio_errors);
            let result = self.record("start_audio", &mut errors);
            self.start_audio_errors = errors;
            if result.is_ok() {
                self.audio_started = true;
            }
            result
        }
        fn serial_open_in_progress(&mut self) -> bool {
            self.serial_pending
        }
        fn serial_link_optional(&self) -> bool {
            self.serial_optional
        }
    }

    fn test_config() -> SessionConfig {
        SessionConfig {
            debounce_ms: 400,
            linux_reenumerate_ms: 400,
            hotplug_poll_ms: 1_000,
            reconnect_interval_ms: 1_000,
            max_reconnect_attempts: 3,
        }
    }

    fn full_presence() -> DevicePresence {
        let mut presence = DevicePresence::default();
        presence.set(Subsystem::Hid, "kvm-hid");
        presence.set(Subsystem::Serial, "/dev/cu.kvm");
        presence.set(Subsystem::Camera, "cam");
        presence.set(Subsystem::Audio, "audio");
        presence
    }

    fn assert_no_duplicate_ops(backend: &FakeBackend) {
        assert!(
            backend.ops.iter().all(|op| !op.starts_with("duplicate_")),
            "duplicate resource operation in {:?}",
            backend.ops
        );
    }

    /// Attach the full device at `t0` and confirm the debounce at `t0+400ms`.
    fn attach(
        orchestrator: &mut SessionOrchestrator<FakeBackend>,
        t0: Instant,
        presence: &DevicePresence,
    ) {
        orchestrator.poll(t0, presence.clone());
        assert_eq!(orchestrator.state(), SessionState::Discovering);
        orchestrator.poll(t0 + Duration::from_millis(400), presence.clone());
    }

    const CONNECT_OPS: [&str; 4] = ["open_serial", "open_control", "start_video", "start_audio"];
    const TEARDOWN_OPS: [&str; 5] = [
        "release_input",
        "close_serial",
        "close_control",
        "stop_video",
        "stop_audio",
    ];

    #[test]
    fn initial_attach_runs_open_then_init_in_order() {
        let t0 = Instant::now();
        let mut orchestrator = SessionOrchestrator::new(test_config(), FakeBackend::default());
        attach(&mut orchestrator, t0, &full_presence());
        assert_eq!(orchestrator.state(), SessionState::Ready);
        assert!(orchestrator.machine().can_send_input());
        assert_eq!(orchestrator.backend().ops, CONNECT_OPS);
        assert_no_duplicate_ops(orchestrator.backend());
    }

    #[test]
    fn unplug_and_replug_closes_in_order_and_rebinds_once() {
        let t0 = Instant::now();
        let mut orchestrator = SessionOrchestrator::new(test_config(), FakeBackend::default());
        attach(&mut orchestrator, t0, &full_presence());
        let base = t0 + Duration::from_millis(400);

        // Unplug: first observation starts debounce, second commits.
        let absent = DevicePresence::default();
        orchestrator.poll(base + Duration::from_millis(1_000), absent.clone());
        assert_eq!(orchestrator.state(), SessionState::Ready);
        assert_eq!(orchestrator.backend().ops.len(), 4);
        orchestrator.poll(base + Duration::from_millis(1_400), absent.clone());
        assert_eq!(orchestrator.state(), SessionState::Reconnecting);
        let ops = orchestrator.backend().ops.clone();
        assert_eq!(&ops[4..9], TEARDOWN_OPS);
        assert!(!orchestrator.serial_open());
        assert!(!orchestrator.control_open());
        assert!(!orchestrator.video_started());

        // Replug before the retry interval elapsed: debounce commits at
        // base+2.4s, but the retry is not due until base+2.4s exactly (or
        // base+3.4s if the commit happens earlier). Poll committed presence
        // starting base+1.6s -> commit at base+2.0s, retry timer at 2.4s.
        orchestrator.poll(base + Duration::from_millis(1_600), full_presence());
        orchestrator.poll(base + Duration::from_millis(2_000), full_presence());
        assert_eq!(orchestrator.state(), SessionState::Reconnecting);
        assert_eq!(orchestrator.backend().ops.len(), 9);
        // Tick before the interval does nothing; at the interval it retries.
        orchestrator.tick(base + Duration::from_millis(2_399));
        assert_eq!(orchestrator.backend().ops.len(), 9);
        orchestrator.tick(base + Duration::from_millis(2_400));
        assert_eq!(orchestrator.state(), SessionState::Ready);
        let ops = orchestrator.backend().ops.clone();
        assert_eq!(&ops[9..], CONNECT_OPS);
        assert_eq!(
            ops.iter().filter(|op| *op == "open_serial").count(),
            ops.iter().filter(|op| *op == "close_serial").count() + 1
        );
        assert_no_duplicate_ops(orchestrator.backend());
    }

    #[test]
    fn serial_only_loss_tears_down_control_session_and_recovers() {
        let t0 = Instant::now();
        let mut orchestrator = SessionOrchestrator::new(test_config(), FakeBackend::default());
        attach(&mut orchestrator, t0, &full_presence());
        let base = t0 + Duration::from_millis(400);
        orchestrator.backend.ops.clear();

        let mut without_serial = full_presence();
        without_serial.serial.clear();
        orchestrator.poll(base + Duration::from_millis(1_000), without_serial.clone());
        orchestrator.poll(base + Duration::from_millis(1_400), without_serial);
        assert_eq!(orchestrator.state(), SessionState::Reconnecting);
        assert_eq!(orchestrator.backend().ops, TEARDOWN_OPS);

        // Serial returns long after the retry interval; debounce + retry.
        orchestrator.poll(base + Duration::from_millis(3_000), full_presence());
        orchestrator.poll(base + Duration::from_millis(3_400), full_presence());
        assert_eq!(orchestrator.state(), SessionState::Ready);
        let ops = orchestrator.backend().ops.clone();
        assert_eq!(&ops[5..], CONNECT_OPS);
        assert_no_duplicate_ops(orchestrator.backend());
    }

    #[test]
    fn async_serial_open_waits_without_counting_failures() {
        let t0 = Instant::now();
        let backend = FakeBackend {
            serial_pending: true,
            ..FakeBackend::default()
        };
        let mut orchestrator = SessionOrchestrator::new(test_config(), backend);
        orchestrator.poll(t0, full_presence());
        orchestrator.poll(t0 + Duration::from_millis(400), full_presence());
        // Pending async open keeps the session waiting without any failure
        // bookkeeping or resource operations.
        assert_eq!(orchestrator.state(), SessionState::Discovering);
        assert!(orchestrator.backend().ops.is_empty());

        orchestrator.backend_mut().serial_pending = false;
        orchestrator.poll(t0 + Duration::from_millis(1_400), full_presence());
        orchestrator.poll(t0 + Duration::from_millis(1_800), full_presence());
        assert_eq!(orchestrator.state(), SessionState::Ready);
        assert_eq!(orchestrator.backend().ops, CONNECT_OPS);
        assert_no_duplicate_ops(orchestrator.backend());
    }

    #[test]
    fn optional_serial_link_keeps_video_ready_when_serial_disappears() {
        let t0 = Instant::now();
        let backend = FakeBackend {
            serial_optional: true,
            ..FakeBackend::default()
        };
        let mut orchestrator = SessionOrchestrator::new(test_config(), backend);
        attach(&mut orchestrator, t0, &full_presence());
        assert_eq!(orchestrator.state(), SessionState::Ready);
        orchestrator.backend.ops.clear();

        // The serial node flaps away while camera/HID remain: the degraded
        // video session must stay Ready instead of tearing down.
        let mut without_serial = full_presence();
        without_serial.serial.clear();
        orchestrator.poll(t0 + Duration::from_millis(1_000), without_serial.clone());
        orchestrator.poll(t0 + Duration::from_millis(1_400), without_serial);
        assert_eq!(orchestrator.state(), SessionState::Ready);
        assert!(orchestrator.video_started());
        assert!(orchestrator.backend().ops.is_empty());
    }

    #[test]
    fn degraded_session_promotes_serial_after_background_attach() {
        let t0 = Instant::now();
        // The session opened while the serial node was missing (degraded
        // video fallback): the backend reported the link as optional.
        let backend = FakeBackend {
            serial_optional: true,
            ..FakeBackend::default()
        };
        let mut orchestrator = SessionOrchestrator::new(test_config(), backend);
        attach(&mut orchestrator, t0, &full_presence());
        assert_eq!(orchestrator.state(), SessionState::Ready);
        let base = t0 + Duration::from_millis(400);

        // Background retry attached the serial link; the backend now requires
        // it again while serial presence is still stable.
        orchestrator.backend_mut().serial_optional = false;
        orchestrator.poll(base + Duration::from_millis(1_000), full_presence());
        assert_eq!(orchestrator.state(), SessionState::Ready);

        // Losing the serial node now must tear down so the re-enumerated port
        // is reopened instead of keeping a stale handle.
        orchestrator.backend.ops.clear();
        let mut without_serial = full_presence();
        without_serial.serial.clear();
        orchestrator.poll(base + Duration::from_millis(2_000), without_serial.clone());
        assert_eq!(orchestrator.state(), SessionState::Ready);
        orchestrator.poll(base + Duration::from_millis(2_400), without_serial);
        assert_eq!(orchestrator.state(), SessionState::Reconnecting);
        assert_eq!(orchestrator.backend.ops, TEARDOWN_OPS);
    }

    #[test]
    fn video_only_board_without_serial_reaches_ready_and_streams() {
        let t0 = Instant::now();
        let mut orchestrator = SessionOrchestrator::new(test_config(), FakeBackend::default());
        let mut video_only = full_presence();
        video_only.serial.clear();
        video_only.audio.clear();

        attach(&mut orchestrator, t0, &video_only);
        assert_eq!(orchestrator.state(), SessionState::Ready);
        assert!(orchestrator.video_started());
        assert!(orchestrator.control_open());
        let ops = orchestrator.backend().ops.clone();
        assert_eq!(ops, ["open_serial", "open_control", "start_video"]);
        assert_no_duplicate_ops(orchestrator.backend());

        // The board never gains a serial transport; staying Ready must not
        // interpret that as a device loss.
        orchestrator.poll(t0 + Duration::from_millis(1_400), video_only.clone());
        assert_eq!(orchestrator.state(), SessionState::Ready);
        assert!(orchestrator.video_started());

        // Losing the camera (with HID still present) only stops video.
        let mut absent = video_only.clone();
        absent.camera.clear();
        orchestrator.poll(t0 + Duration::from_millis(2_000), absent.clone());
        orchestrator.poll(t0 + Duration::from_millis(2_400), absent.clone());
        assert_eq!(orchestrator.state(), SessionState::Ready);
        assert!(!orchestrator.video_started());

        // Losing the remaining HID interface tears the session down.
        let mut gone = absent.clone();
        gone.hid.clear();
        orchestrator.poll(t0 + Duration::from_millis(3_000), gone.clone());
        orchestrator.poll(t0 + Duration::from_millis(3_400), gone);
        assert_ne!(orchestrator.state(), SessionState::Ready);
    }

    #[test]
    fn video_only_loss_restarts_video_without_touching_serial() {
        let t0 = Instant::now();
        let mut orchestrator = SessionOrchestrator::new(test_config(), FakeBackend::default());
        attach(&mut orchestrator, t0, &full_presence());
        let base = t0 + Duration::from_millis(400);
        orchestrator.backend.ops.clear();

        let mut without_camera = full_presence();
        without_camera.camera.clear();
        orchestrator.poll(base + Duration::from_millis(1_000), without_camera.clone());
        orchestrator.poll(base + Duration::from_millis(1_400), without_camera.clone());
        assert_eq!(orchestrator.state(), SessionState::Ready);
        assert_eq!(orchestrator.backend().ops, ["stop_video"]);
        assert!(!orchestrator.video_started());
        assert!(orchestrator.serial_open());

        // Camera comes back: only start_video runs.
        orchestrator.poll(base + Duration::from_millis(2_000), full_presence());
        orchestrator.poll(base + Duration::from_millis(2_400), full_presence());
        assert_eq!(orchestrator.state(), SessionState::Ready);
        assert_eq!(orchestrator.backend().ops, ["stop_video", "start_video"]);
        assert!(orchestrator.video_started());
        assert_no_duplicate_ops(orchestrator.backend());
    }

    #[test]
    fn audio_only_loss_restarts_audio_best_effort() {
        let t0 = Instant::now();
        let mut orchestrator = SessionOrchestrator::new(test_config(), FakeBackend::default());
        attach(&mut orchestrator, t0, &full_presence());
        let base = t0 + Duration::from_millis(400);
        orchestrator.backend.ops.clear();

        let mut without_audio = full_presence();
        without_audio.audio.clear();
        orchestrator.poll(base + Duration::from_millis(1_000), without_audio.clone());
        orchestrator.poll(base + Duration::from_millis(1_400), without_audio.clone());
        assert_eq!(orchestrator.state(), SessionState::Ready);
        assert_eq!(orchestrator.backend().ops, ["stop_audio"]);
        assert!(!orchestrator.audio_started());

        // Audio returns but init fails once: session stays Ready and retries
        // only after the next audio transition.
        orchestrator.backend.start_audio_errors = vec!["no default audio output".into()];
        orchestrator.poll(base + Duration::from_millis(2_000), full_presence());
        orchestrator.poll(base + Duration::from_millis(2_400), full_presence());
        assert_eq!(orchestrator.state(), SessionState::Ready);
        assert_eq!(orchestrator.backend().ops, ["stop_audio", "start_audio"]);
        assert_eq!(orchestrator.audio_error(), Some("no default audio output"));
        assert!(!orchestrator.audio_started());

        // Another successful start after audio flaps.
        orchestrator.poll(base + Duration::from_millis(3_000), without_audio.clone());
        orchestrator.poll(base + Duration::from_millis(3_400), without_audio);
        orchestrator.poll(base + Duration::from_millis(4_000), full_presence());
        orchestrator.poll(base + Duration::from_millis(4_400), full_presence());
        assert_eq!(orchestrator.state(), SessionState::Ready);
        assert!(orchestrator.audio_started());
        assert_eq!(orchestrator.audio_error(), None);
        assert_no_duplicate_ops(orchestrator.backend());
    }

    #[test]
    fn audio_unavailable_at_startup_keeps_session_ready() {
        let t0 = Instant::now();
        let backend = FakeBackend {
            start_audio_errors: vec!["microphone permission denied".into()],
            ..Default::default()
        };
        let mut orchestrator = SessionOrchestrator::new(test_config(), backend);
        let mut no_audio = full_presence();
        no_audio.audio.clear();
        // Presence reports audio but the backend fails to start it.
        attach(&mut orchestrator, t0, &full_presence());
        assert_eq!(orchestrator.state(), SessionState::Ready);
        assert_eq!(orchestrator.backend().ops, CONNECT_OPS);
        assert!(!orchestrator.audio_started());
        assert!(orchestrator.audio_error().is_some());
        let _ = no_audio;
    }

    #[test]
    fn init_failure_tears_down_and_retries_then_exhausts_to_disconnected() {
        let t0 = Instant::now();
        let backend = FakeBackend {
            start_video_errors: vec![
                "no video capture device found".into(),
                "no video capture device found".into(),
                "no video capture device found".into(),
                "no video capture device found".into(),
                "no video capture device found".into(),
            ],
            ..Default::default()
        };
        let mut orchestrator = SessionOrchestrator::new(test_config(), backend);
        attach(&mut orchestrator, t0, &full_presence());
        let base = t0 + Duration::from_millis(400);
        // Initial open succeeded, init failed once -> teardown, Reconnecting.
        assert_eq!(orchestrator.state(), SessionState::Reconnecting);
        assert_eq!(
            orchestrator.backend().ops,
            [
                "open_serial",
                "open_control",
                "start_video",
                "release_input",
                "close_serial",
                "close_control",
                "stop_video",
                "stop_audio"
            ]
        );
        assert_eq!(orchestrator.last_error_class(), Some(ErrorClass::Unplugged));
        assert_eq!(orchestrator.machine().reconnect_attempts(), 0);

        // Retry attempt 1 at base+1.4s (device still present).
        orchestrator.tick(base + Duration::from_millis(1_400));
        assert_eq!(orchestrator.state(), SessionState::Reconnecting);
        assert_eq!(orchestrator.machine().reconnect_attempts(), 1);
        // Retry attempt 2.
        orchestrator.tick(base + Duration::from_millis(2_400));
        assert_eq!(orchestrator.state(), SessionState::Reconnecting);
        assert_eq!(orchestrator.machine().reconnect_attempts(), 2);
        // Retry attempt 3 exhausts the budget.
        orchestrator.tick(base + Duration::from_millis(3_400));
        assert_eq!(orchestrator.state(), SessionState::Disconnected);
        assert_eq!(orchestrator.machine().reconnect_attempts(), 3);
        assert_eq!(
            orchestrator.machine().last_error(),
            Some("reconnect attempts exhausted")
        );
        let ops_len = orchestrator.backend().ops.len();
        // Disconnected is terminal: further ticks do not open anything.
        orchestrator.tick(base + Duration::from_millis(5_000));
        orchestrator.poll(base + Duration::from_millis(6_000), full_presence());
        assert_eq!(orchestrator.backend().ops.len(), ops_len);
        assert_no_duplicate_ops(orchestrator.backend());
        // Every retry closed the serial before reopening it.
        let opens = orchestrator
            .backend()
            .ops
            .iter()
            .filter(|op| *op == "open_serial")
            .count();
        let closes = orchestrator
            .backend()
            .ops
            .iter()
            .filter(|op| *op == "close_serial")
            .count();
        assert_eq!(opens, closes);
    }

    #[test]
    fn open_control_failure_closes_serial_and_retries() {
        let t0 = Instant::now();
        let backend = FakeBackend {
            open_control_errors: vec!["unsupported video chip".into()],
            ..Default::default()
        };
        let mut orchestrator = SessionOrchestrator::new(test_config(), backend);
        attach(&mut orchestrator, t0, &full_presence());
        let base = t0 + Duration::from_millis(400);
        assert_eq!(orchestrator.state(), SessionState::Reconnecting);
        assert_eq!(
            orchestrator.last_error_class(),
            Some(ErrorClass::Unsupported)
        );
        assert!(orchestrator.backend().ops.starts_with(&[
            "open_serial".to_string(),
            "open_control".to_string(),
            "release_input".to_string(),
            "close_serial".to_string(),
            "close_control".to_string(),
            "stop_video".to_string(),
            "stop_audio".to_string(),
        ]));
        // Next attempt succeeds and reaches Ready.
        orchestrator.tick(base + Duration::from_millis(1_400));
        assert_eq!(orchestrator.state(), SessionState::Ready);
        assert_no_duplicate_ops(orchestrator.backend());
    }

    #[test]
    fn missing_device_at_startup_stays_discovering_until_debounced() {
        let t0 = Instant::now();
        let mut orchestrator = SessionOrchestrator::new(test_config(), FakeBackend::default());
        orchestrator.poll(t0, DevicePresence::default());
        assert_eq!(orchestrator.state(), SessionState::Discovering);
        orchestrator.poll(t0 + Duration::from_secs(5), DevicePresence::default());
        assert_eq!(orchestrator.state(), SessionState::Discovering);
        assert!(orchestrator.backend().ops.is_empty());

        // Device appears: debounce holds off opening.
        orchestrator.poll(t0 + Duration::from_secs(6), full_presence());
        assert_eq!(orchestrator.state(), SessionState::Discovering);
        orchestrator.poll(t0 + Duration::from_millis(6_399), full_presence());
        assert_eq!(orchestrator.state(), SessionState::Discovering);
        orchestrator.poll(t0 + Duration::from_millis(6_400), full_presence());
        assert_eq!(orchestrator.state(), SessionState::Ready);
    }

    #[test]
    fn restart_releases_resources_and_rediscovers() {
        let t0 = Instant::now();
        let mut orchestrator = SessionOrchestrator::new(test_config(), FakeBackend::default());
        attach(&mut orchestrator, t0, &full_presence());
        assert_eq!(orchestrator.state(), SessionState::Ready);
        let base = t0 + Duration::from_millis(400);

        orchestrator.restart();
        assert_eq!(orchestrator.state(), SessionState::Discovering);
        let ops = orchestrator.backend().ops.clone();
        let tail = &ops[CONNECT_OPS.len()..];
        assert_eq!(tail, TEARDOWN_OPS);
        assert!(orchestrator
            .backend()
            .ops
            .iter()
            .all(|op| !op.starts_with("duplicate_")));

        // Needs a fresh debounce before opening again.
        orchestrator.poll(base + Duration::from_millis(1_000), full_presence());
        assert_eq!(orchestrator.state(), SessionState::Discovering);
        orchestrator.poll(base + Duration::from_millis(1_400), full_presence());
        assert_eq!(orchestrator.state(), SessionState::Ready);
    }

    #[test]
    fn shutdown_releases_everything_and_stays_terminal() {
        let t0 = Instant::now();
        let mut orchestrator = SessionOrchestrator::new(test_config(), FakeBackend::default());
        attach(&mut orchestrator, t0, &full_presence());
        orchestrator.backend.ops.clear();
        orchestrator.shutdown();
        assert_eq!(orchestrator.state(), SessionState::Disconnected);
        assert_eq!(orchestrator.backend().ops, TEARDOWN_OPS);
        let ops_len = orchestrator.backend().ops.len();
        // Further polls/tick/shutdown do nothing.
        orchestrator.poll(t0 + Duration::from_secs(5), full_presence());
        orchestrator.tick(t0 + Duration::from_secs(6));
        orchestrator.shutdown();
        assert_eq!(orchestrator.backend().ops.len(), ops_len);
    }

    #[test]
    fn restart_video_rebuilds_video_while_keeping_session_ready() {
        let t0 = Instant::now();
        let mut orchestrator = SessionOrchestrator::new(test_config(), FakeBackend::default());
        attach(&mut orchestrator, t0, &full_presence());
        orchestrator.backend.ops.clear();

        orchestrator.restart_video();
        assert_eq!(orchestrator.state(), SessionState::Ready);
        assert_eq!(orchestrator.backend().ops, ["stop_video", "start_video"]);
        assert!(orchestrator.video_started());
        assert!(orchestrator.serial_open());
        assert_no_duplicate_ops(orchestrator.backend());

        // A failed restart is recorded without touching other subsystems.
        orchestrator.backend.ops.clear();
        orchestrator.backend.start_video_errors = vec!["busy".into()];
        orchestrator.restart_video();
        assert_eq!(orchestrator.state(), SessionState::Ready);
        assert_eq!(orchestrator.backend().ops, ["stop_video", "start_video"]);
        assert!(!orchestrator.video_started());
        assert_eq!(orchestrator.video_error(), Some("busy"));
        assert!(orchestrator.serial_open());
    }

    #[test]
    fn pending_presence_tracks_debounce_window() {
        let t0 = Instant::now();
        let mut orchestrator = SessionOrchestrator::new(test_config(), FakeBackend::default());
        assert!(orchestrator.pending_presence().is_none());
        orchestrator.poll(t0, full_presence());
        assert_eq!(orchestrator.pending_presence(), Some(full_presence()));
        assert_eq!(orchestrator.state(), SessionState::Discovering);
        // Re-observing the pending snapshot after the debounce commits it.
        orchestrator.poll(t0 + Duration::from_millis(400), full_presence());
        assert!(orchestrator.pending_presence().is_none());
        assert_eq!(orchestrator.state(), SessionState::Ready);
    }

    #[test]
    fn link_presence_maps_subsystems_to_booleans() {
        let presence = LinkPresence::from(&full_presence());
        assert_eq!(
            presence,
            LinkPresence {
                hid: true,
                serial: true,
                camera: true,
                audio: true
            }
        );
        let empty = LinkPresence::from(&DevicePresence::default());
        assert_eq!(empty, LinkPresence::default());
        assert!(!empty.serial);
    }
}
