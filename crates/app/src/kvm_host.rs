//! UI-independent KVM host core shared by the `--preview` window and the
//! headless MCP server.
//!
//! [`KvmHost`] owns the [`SessionOrchestrator`] backend (serial/control/video/
//! audio), the hot-plug [`DiscoveryPoller`] and the newest raw discovery
//! snapshot. Both frontends drive the same lifecycle:
//!
//! - [`KvmHost::poll_discovery`] drains the poller, updates device discovery,
//!   restarts the session on an auto-selected target and commits presence;
//! - [`KvmHost::tick`] re-observes pending presence and advances debounce,
//!   reconnect and transport work;
//! - [`KvmHost::pump_injection`], [`KvmHost::service_audio`] and
//!   [`KvmHost::restart_failed_video`] service the recurring host duties;
//! - [`KvmHost::latest_frame`] / [`KvmHost::wait_newer_frame`] share the
//!   newest captured frame for rendering and MCP screenshots;
//! - [`KvmHost::status`] builds a serializable status snapshot;
//! - the `inject_*` methods forward chords, keys, mouse and text to the
//!   active target without going through egui events.

use std::sync::Arc;
use std::time::{Duration, Instant};

use openterface_kvm_essential_core::{UsbMode, VideoInputStatus};
use openterface_kvm_essential_input::{KeyChord, MouseButton, PasteProgress, PhysicalKey};
use openterface_kvm_essential_kvm::{SessionOrchestrator, SessionState, Subsystem};
use openterface_kvm_essential_video::{Frame, PipelineStatus};
use serde::Serialize;

use crate::preview_input::{HostInput, InjectedText};
use crate::preview_session::{DiscoveryPoller, PreviewBackend, RawSnapshot};

/// Result of draining hot-plug discovery during one host update.
///
/// `presence` and `device_count` are present whenever a snapshot was
/// received; the GUI uses them for diagnostics logging.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscoveryUpdate {
    /// A raw discovery snapshot was drained and applied.
    pub received: bool,
    /// Device id auto-selected from the snapshot; the session was restarted
    /// on it and the UI should clear per-device view state.
    pub auto_selected: Option<String>,
    /// Current presence flags in `[hid, serial, camera, audio]` order.
    pub presence: Option<[bool; 4]>,
    /// Number of matched devices visible in the selector.
    pub device_count: Option<usize>,
}

/// Serializable point-in-time host state for `system_status` / diagnostics.
#[allow(dead_code)] // consumed by the headless MCP host (Phase 4)
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HostStatus {
    pub session_state: String,
    pub session_error: Option<String>,
    pub error_class: Option<String>,
    pub reconnect_attempts: u32,
    pub max_reconnect_attempts: u32,
    pub serial_open: bool,
    pub control_open: bool,
    pub video_started: bool,
    pub audio_started: bool,
    pub video_error: Option<String>,
    pub audio_error: Option<String>,
    pub device_id: String,
    pub device_name: String,
    pub generation: String,
    pub profile: String,
    pub target_device_id: Option<String>,
    pub device_count: usize,
    pub serial_port: Option<String>,
    pub serial_baudrate: Option<u32>,
    pub is_ch9329: bool,
    pub video_format: Option<String>,
    pub keyboard_layout_id: String,
    pub keyboard_layout_name: String,
    pub input_connected: bool,
    pub capture_active: bool,
    pub sent_packets: u64,
    pub hdmi_connected: Option<bool>,
    pub hdmi_width: Option<u16>,
    pub hdmi_height: Option<u16>,
    pub hdmi_fps_milli: Option<u32>,
    pub usb_mode: Option<String>,
    pub usb_error: Option<String>,
    pub supports_usb_switch: bool,
    pub chip: Option<String>,
    pub firmware: Option<String>,
    pub chip_summary: String,
    pub control_degraded: bool,
    pub audio_available: bool,
    pub frame_sequence: Option<u64>,
    pub frame_width: Option<u32>,
    pub frame_height: Option<u32>,
}

/// The platform KVM host session behind both `--preview` and headless MCP.
pub struct KvmHost {
    pub(crate) session: SessionOrchestrator<PreviewBackend>,
    pub(crate) poller: DiscoveryPoller,
    pub(crate) latest_snapshot: Option<RawSnapshot>,
}

// Accessors and lifecycle methods; several are reserved for the headless
// MCP host (Phase 4).
#[allow(dead_code)]
impl KvmHost {
    pub fn new(session: SessionOrchestrator<PreviewBackend>, poller: DiscoveryPoller) -> Self {
        Self {
            session,
            poller,
            latest_snapshot: None,
        }
    }

    pub fn session(&self) -> &SessionOrchestrator<PreviewBackend> {
        &self.session
    }

    pub fn session_mut(&mut self) -> &mut SessionOrchestrator<PreviewBackend> {
        &mut self.session
    }

    pub fn backend(&self) -> &PreviewBackend {
        self.session.backend()
    }

    pub fn backend_mut(&mut self) -> &mut PreviewBackend {
        self.session.backend_mut()
    }

    pub fn input(&self) -> &HostInput {
        self.session.backend().input()
    }

    pub fn input_mut(&mut self) -> &mut HostInput {
        self.session.backend_mut().input_mut()
    }

    pub fn latest_snapshot(&self) -> Option<&RawSnapshot> {
        self.latest_snapshot.as_ref()
    }

    /// Drain pending discovery snapshots, apply the newest one, restart on an
    /// auto-selected target and commit the resulting presence.
    pub fn poll_discovery(&mut self, now: Instant) -> DiscoveryUpdate {
        let mut received = false;
        while let Ok(raw) = self.poller.receiver.try_recv() {
            self.latest_snapshot = Some(raw);
            received = true;
        }
        if !received {
            return DiscoveryUpdate::default();
        }
        let Some(raw) = self.latest_snapshot.clone() else {
            return DiscoveryUpdate::default();
        };
        self.session.backend_mut().update_discovery(&raw);
        let auto_selected = self.session.backend_mut().take_auto_selected_target();
        if auto_selected.is_some() {
            self.session.restart();
        }
        let presence = self.session.backend().presence();
        let flags = [
            presence.has(Subsystem::Hid),
            presence.has(Subsystem::Serial),
            presence.has(Subsystem::Camera),
            presence.has(Subsystem::Audio),
        ];
        let device_count = self.session.backend().devices().len();
        self.session.poll(now, presence);
        DiscoveryUpdate {
            received: true,
            auto_selected,
            presence: Some(flags),
            device_count: Some(device_count),
        }
    }

    /// Re-observe pending presence (so debounce commits between enumeration
    /// polls) and advance the orchestrator state machine.
    pub fn tick(&mut self, now: Instant) {
        if let Some(pending) = self.session.pending_presence() {
            self.session.poll(now, pending);
        }
        self.session.tick(now);
    }

    /// Share the newest captured frame without consuming it.
    pub fn latest_frame(&self) -> Option<Arc<Frame>> {
        self.session
            .backend()
            .pipeline()
            .and_then(|pipeline| pipeline.slot().latest_arc())
    }

    /// Share the newest captured frame together with its age.
    pub fn latest_frame_with_age(&self) -> Option<(Arc<Frame>, Duration)> {
        self.session
            .backend()
            .pipeline()
            .and_then(|pipeline| pipeline.slot().latest_arc_with_age())
    }

    /// Sequence number of the newest captured frame, if any.
    pub fn frame_sequence(&self) -> Option<u64> {
        self.session
            .backend()
            .pipeline()
            .and_then(|pipeline| pipeline.slot().sequence())
    }

    /// Block up to `timeout` for a frame newer than `after_sequence`
    /// (`None` accepts any frame).
    pub fn wait_newer_frame(
        &self,
        after_sequence: Option<u64>,
        timeout: Duration,
    ) -> Option<Arc<Frame>> {
        self.session
            .backend()
            .pipeline()
            .and_then(|pipeline| pipeline.slot().wait_newer(after_sequence, timeout))
    }

    /// Poll the HDMI input status when the control session is open.
    pub fn poll_hdmi_status(&mut self) -> Option<VideoInputStatus> {
        if self.session.state() != SessionState::Ready || !self.session.control_open() {
            return None;
        }
        self.session.backend_mut().poll_hdmi_status()
    }

    /// Query the USB host/target role when the control session is open.
    pub fn query_usb_mode(&mut self) -> Option<Result<UsbMode, String>> {
        if self.session.state() != SessionState::Ready || !self.session.control_open() {
            return None;
        }
        Some(self.session.backend_mut().query_usb_mode())
    }

    /// Restart the capture pipeline when it failed fatally while the rest of
    /// the session is `Ready`; returns the pipeline's last error message.
    pub fn restart_failed_video(&mut self) -> Option<String> {
        if self.session.state() != SessionState::Ready {
            return None;
        }
        let failed = self
            .session
            .backend()
            .pipeline()
            .is_some_and(|pipeline| matches!(pipeline.status(), PipelineStatus::Failed(_)));
        if !failed {
            return None;
        }
        let message = self
            .session
            .backend()
            .pipeline()
            .and_then(|pipeline| pipeline.last_error())
            .unwrap_or_else(|| "capture pipeline failed".to_string());
        self.session.restart_video();
        Some(message)
    }

    /// Schedule the first-connect audio fade-in and report whether the
    /// automatic unmute became due.
    pub fn service_audio(&mut self, now: Instant) -> bool {
        self.session.backend_mut().schedule_audio_fade_in(now);
        self.session.backend_mut().take_due_audio_unmute(now)
    }

    /// Advance text injection steps and automatic key-hold releases. Returns
    /// the paste progress when a paste finished during this call.
    pub fn pump_injection(&mut self, now: Instant) -> Option<PasteProgress> {
        let before = self.session.backend().input().paste_progress();
        self.session.backend_mut().input_mut().pump_injection(now);
        let after = self.session.backend().input().paste_progress();
        if before.is_some() && after.is_none() {
            before
        } else {
            None
        }
    }

    /// Point-in-time status snapshot for `system_status` and diagnostics.
    pub fn status(&self) -> HostStatus {
        let session = &self.session;
        let backend = session.backend();
        let machine = session.machine();
        let input = backend.input();
        let input_snapshot = input.snapshot();
        let hdmi = backend.last_hdmi();
        let frame = self.latest_frame();
        HostStatus {
            session_state: session.state().label().to_string(),
            session_error: machine.last_error().map(str::to_string),
            error_class: session.last_error_class().map(|c| c.label().to_string()),
            reconnect_attempts: machine.reconnect_attempts(),
            max_reconnect_attempts: session.config().max_reconnect_attempts,
            serial_open: session.serial_open(),
            control_open: session.control_open(),
            video_started: session.video_started(),
            audio_started: session.audio_started(),
            video_error: session.video_error().map(str::to_string),
            audio_error: session.audio_error().map(str::to_string),
            device_id: backend.device_unique_id().to_string(),
            device_name: backend.device_name().to_string(),
            generation: backend.generation().label().to_string(),
            profile: backend.profile().to_string(),
            target_device_id: backend.target_device_id().map(str::to_string),
            device_count: backend.devices().len(),
            serial_port: backend.serial_port().map(str::to_string),
            serial_baudrate: backend.serial_baudrate(),
            is_ch9329: backend.is_ch9329(),
            video_format: backend.video_format().map(|format| format.to_string()),
            keyboard_layout_id: input.keyboard_layout_id().to_string(),
            keyboard_layout_name: input.keyboard_layout().name.clone(),
            input_connected: input_snapshot.connected,
            capture_active: input_snapshot.capture.active,
            sent_packets: input_snapshot.sent_packets,
            hdmi_connected: hdmi.map(|status| status.hdmi_connected),
            hdmi_width: hdmi.map(|status| status.width),
            hdmi_height: hdmi.map(|status| status.height),
            hdmi_fps_milli: hdmi.map(|status| status.fps_milli),
            usb_mode: backend.usb_mode().map(|mode| mode.label().to_string()),
            usb_error: backend.usb_error().map(str::to_string),
            supports_usb_switch: backend.supports_usb_switch(),
            chip: backend.chip_label().map(str::to_string),
            firmware: backend.firmware_label(),
            chip_summary: backend.target_chip_summary(),
            control_degraded: backend.control_degraded(),
            audio_available: backend.audio_available(),
            frame_sequence: frame.as_ref().map(|frame| frame.sequence),
            frame_width: frame.as_ref().map(|frame| frame.width),
            frame_height: frame.as_ref().map(|frame| frame.height),
        }
    }

    /// Release held keys/buttons, cancel text injection and stop the session.
    pub fn shutdown(&mut self) {
        self.session.shutdown();
    }
}

/// Direct input injection entry points for the headless MCP host (Phase 4).
///
/// The GUI forwards egui events through `HostInput::handle_frame`; MCP tool
/// calls enter here without touching egui. Kept available for tests ahead of
/// the MCP host wiring.
#[allow(dead_code)]
impl KvmHost {
    /// Press and release one key chord (e.g. `ctrl+c`).
    pub fn inject_key_chord(&mut self, chord: &KeyChord) -> Result<Vec<u8>, String> {
        let packets = self.input_mut().inject_key_chord(chord)?;
        Ok(packet_bytes(&packets))
    }

    /// Hold one key down until released or the auto-release timeout expires.
    pub fn inject_key_down(&mut self, key: PhysicalKey, now: Instant) -> Result<Vec<u8>, String> {
        let packets = self.input_mut().inject_key_down(key, now)?;
        Ok(packet_bytes(&packets))
    }

    /// Release a held key immediately.
    pub fn inject_key_up(&mut self, key: PhysicalKey) -> Result<Vec<u8>, String> {
        let packets = self.input_mut().inject_key_up(key)?;
        Ok(packet_bytes(&packets))
    }

    /// Release every held key/button and cancel any in-flight text injection.
    pub fn inject_release_all(&mut self) -> Vec<u8> {
        let packets = self.input_mut().inject_release_all();
        packet_bytes(&packets)
    }

    /// Move the absolute pointer.
    pub fn inject_mouse_move_absolute(&mut self, x: u16, y: u16) -> Result<Vec<u8>, String> {
        let packets = self.input_mut().inject_mouse_move_absolute(x, y)?;
        Ok(packet_bytes(&packets))
    }

    /// Press or release a mouse button at the current pointer position.
    pub fn inject_mouse_button(
        &mut self,
        button: MouseButton,
        pressed: bool,
    ) -> Result<Vec<u8>, String> {
        let packets = self.input_mut().inject_mouse_button(button, pressed)?;
        Ok(packet_bytes(&packets))
    }

    /// Scroll the wheel by `lines` (positive = up).
    pub fn inject_mouse_scroll(&mut self, lines: i32) -> Result<Vec<u8>, String> {
        let packets = self.input_mut().inject_mouse_scroll(lines)?;
        Ok(packet_bytes(&packets))
    }

    /// Move the pointer relative to its current position (relative mode).
    pub fn inject_mouse_move_relative(&mut self, dx: i32, dy: i32) -> Result<Vec<u8>, String> {
        let packets = self.input_mut().inject_mouse_move_relative(dx, dy)?;
        Ok(packet_bytes(&packets))
    }

    /// Drag from one absolute point to another in `steps` intermediate moves.
    pub fn inject_mouse_drag(
        &mut self,
        from: (u16, u16),
        to: (u16, u16),
        button: MouseButton,
        steps: usize,
    ) -> Result<Vec<u8>, String> {
        let packets = self
            .input_mut()
            .inject_mouse_drag(from, to, button, steps)?;
        Ok(packet_bytes(&packets))
    }

    /// Queue text injection on the active target layout.
    pub fn inject_type_text(&mut self, text: &str, now: Instant) -> Result<InjectedText, String> {
        self.input_mut().inject_type_text(text, now)
    }
}

fn packet_bytes(packets: &[openterface_kvm_essential_input::InputPacket]) -> Vec<u8> {
    packets
        .iter()
        .flat_map(|packet| packet.as_bytes().iter().copied())
        .collect()
}
