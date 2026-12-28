//! Session backend and unified hot-plug discovery (plan Phase 6).
//!
//! [`PreviewBackend`] implements [`SessionBackend`] for the `--preview`
//! window: it owns the single [`HostInput`] serial session, the chip control
//! session, the capture pipeline and the audio loopback, and exposes the
//! operations the orchestrator needs. The orchestrator calls it from the UI
//! thread in a fixed order:
//!
//! - open: `open_serial` -> `open_control` -> `start_video` -> `start_audio`
//! - close: `release_input` -> `close_serial` -> `close_control` ->
//!   `stop_video` -> `stop_audio`
//!
//! [`spawn_discovery_poll`] runs the unified 1 s hot-plug enumeration on a
//! background thread (platform USB, HID, serial devices, native camera ids
//! and Openterface audio inputs) and sends raw snapshots to the UI. The
//! backend filters the snapshot to its selected target device
//! when building a [`DevicePresence`] for the orchestrator, and provides the
//! matched-device list for the multi-device selector.

use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(test)]
use std::sync::mpsc::Sender;
use std::sync::mpsc::{channel, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use openterface_kvm_essential_audio::LoopbackStats;
use openterface_kvm_essential_core::{
    DeviceInfo, SerialChipKind, SerialTransport, UsbMode, VideoChipKind, VideoInputStatus,
};
use openterface_kvm_essential_input::HostPlatform;
use openterface_kvm_essential_kvm::serial::CH9329_PREFERRED_BAUDRATE;
use openterface_kvm_essential_kvm::{
    ChipSession, DevicePresence, DtrPulse, SerialSession, SessionBackend, Subsystem, UsbModeChange,
    UsbModeController, UsbModeRoute,
};
#[cfg(test)]
use openterface_kvm_essential_platform::UsbDevice;
use openterface_kvm_essential_platform::{
    enumerate_cameras, enumerate_hid_interfaces, enumerate_serial_ports, enumerate_usb,
    match_devices, register_host_backends, Generation, MatchedDevice,
};
#[cfg(test)]
use openterface_kvm_essential_video::PixelFormat;
use openterface_kvm_essential_video::{CapturePipeline, PipelineOptions, VideoFormat};

use crate::audio::{prepare_preview_audio, PreviewAudio};
use crate::preview_input::HostInput;
use crate::video::{map_video_error, PreviewSource};

const FRAME_TIMEOUT: Duration = Duration::from_millis(100);
const RECONNECT_DELAY: Duration = Duration::from_millis(150);
const NO_SIGNAL_AFTER_TIMEOUTS: u32 = 10;
const AUDIO_FADE_IN_DELAY: Duration = Duration::from_millis(400);
/// Give up waiting on a stuck OS serial `open()` after this long. The OS open
/// runs on a detached worker thread so a stalled USB CDC device can never
/// freeze the UI; when the kernel call eventually returns, the worker closes
/// its fd because the receiver has been dropped.
const SERIAL_OPEN_TIMEOUT: Duration = Duration::from_secs(4);
/// Cool-down before retrying after a timed-out serial open.
const SERIAL_OPEN_BACKOFF: Duration = Duration::from_secs(5);

/// Raw result of one unified hot-plug enumeration poll.
#[derive(Debug, Clone)]
pub struct RawSnapshot {
    pub matched: Vec<MatchedDevice>,
    pub audio_keys: Vec<String>,
    #[allow(dead_code)]
    pub collected_at: Instant,
}

/// One selectable preview device for the multi-device selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewDeviceInfo {
    pub device_id: String,
    pub name: String,
    pub generation: Generation,
    pub profile: String,
    pub camera_path: Option<String>,
    pub serial_path: Option<String>,
    pub has_serial: bool,
    pub has_video: bool,
}

impl PreviewDeviceInfo {
    pub fn label(&self) -> String {
        let name = if self.name.is_empty() {
            self.device_id.as_str()
        } else {
            self.name.as_str()
        };
        format!("{} [{}] {}", name, self.generation.label(), self.device_id)
    }
}

/// Background discovery poller handle; dropping it stops the thread.
pub struct DiscoveryPoller {
    pub receiver: Receiver<RawSnapshot>,
    stop: Arc<AtomicBool>,
    #[cfg(test)]
    sender: Option<Sender<RawSnapshot>>,
}

impl Drop for DiscoveryPoller {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl DiscoveryPoller {
    /// Poller whose channel is already closed, for headless tests that feed
    /// snapshots directly instead of enumerating real hardware.
    #[cfg(test)]
    pub(crate) fn detached() -> Self {
        let (sender, receiver) = channel();
        Self {
            receiver,
            stop: Arc::new(AtomicBool::new(false)),
            sender: Some(sender),
        }
    }

    /// Queue a snapshot as if the discovery thread had produced it.
    #[cfg(test)]
    pub(crate) fn inject(&self, raw: RawSnapshot) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(raw);
        }
    }
}

/// Start the unified 1 s hot-plug discovery thread.
///
/// Camera metadata (`system_profiler`) is only re-enumerated when the fast
/// AVFoundation camera id set changes; USB/HID/serial/audio are polled every
/// cycle. The first snapshot is sent immediately.
pub fn spawn_discovery_poll(interval_ms: u64) -> DiscoveryPoller {
    let (sender, receiver) = channel();
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let _ = thread::Builder::new()
        .name("openterface-hotplug".to_string())
        .spawn(move || {
            let _ = register_host_backends();
            let mut cached_cameras = enumerate_cameras();
            let mut cached_native_ids = native_camera_ids();
            for camera in &cached_cameras {
                if !cached_native_ids.contains(&camera.unique_id) {
                    cached_native_ids.push(camera.unique_id.clone());
                }
            }
            cached_native_ids.sort();
            let interval = Duration::from_millis(interval_ms.max(50));

            while !thread_stop.load(Ordering::Relaxed) {
                let usb = enumerate_usb();
                let hid = enumerate_hid_interfaces();
                let serial_ports = enumerate_serial_ports();
                let native_ids = native_camera_ids();
                if native_ids != cached_native_ids {
                    cached_cameras = enumerate_cameras();
                    cached_native_ids = native_ids;
                }
                let matched = match_devices(&usb, &hid, &cached_cameras, &serial_ports);
                let audio_keys = crate::audio::present_audio_keys();
                let snapshot = RawSnapshot {
                    matched,
                    audio_keys,
                    collected_at: Instant::now(),
                };
                if sender.send(snapshot).is_err() {
                    break;
                }

                let deadline = Instant::now() + interval;
                while Instant::now() < deadline {
                    if thread_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    thread::sleep(remaining.min(Duration::from_millis(50)));
                }
            }
        });
    DiscoveryPoller {
        receiver,
        stop,
        #[cfg(test)]
        sender: None,
    }
}

fn native_camera_ids() -> Vec<String> {
    let mut ids = crate::video::native_camera_ids();
    ids.sort();
    ids
}

fn device_display_name(device: &MatchedDevice) -> String {
    let serial_name = device
        .serial_node
        .as_ref()
        .map(|node| node.name.trim())
        .unwrap_or("");
    let video_name = device
        .video_node
        .as_ref()
        .map(|node| node.name.trim())
        .unwrap_or("");
    if serial_name.to_ascii_lowercase().contains("openterface") {
        serial_name.to_string()
    } else if !video_name.is_empty() {
        video_name.to_string()
    } else if !serial_name.is_empty() {
        serial_name.to_string()
    } else {
        device.device_id.clone()
    }
}

/// Pick the most complete matched entry for a logical device id (there can be
/// serial-role and video-role entries in the same list).
fn find_device<'a>(matched: &'a [MatchedDevice], device_id: &str) -> Option<&'a MatchedDevice> {
    matched
        .iter()
        .filter(|device| device.device_id == device_id)
        .max_by_key(|device| {
            (
                u8::from(device.video_node.is_some()),
                u8::from(device.serial_node.is_some()),
                u8::from(device.camera_path.is_some()),
                u8::from(device.hid_path.is_some()),
            )
        })
}

/// Pick the preferred video-capable matched device when the previously
/// selected target has disappeared (for example when switching hardware from
/// a Mini-KVM to a KVM-GO while the preview window stays open).
fn preferred_video_device(matched: &[MatchedDevice]) -> Option<MatchedDevice> {
    let mut seen_ids: Vec<String> = Vec::new();
    let mut candidates: Vec<MatchedDevice> = Vec::new();
    for device in matched {
        if device.video_node.is_none() && device.camera_path.is_none() {
            continue;
        }
        if seen_ids.iter().any(|id| id == &device.device_id) {
            continue;
        }
        seen_ids.push(device.device_id.clone());
        if let Some(best) = find_device(matched, &device.device_id) {
            candidates.push(best.clone());
        }
    }
    candidates.sort_by_key(|device| {
        (
            u8::from(device.generation != Generation::KvmGoGen3),
            device.device_id.clone(),
        )
    });
    candidates.into_iter().next()
}

/// Collapse matched entries into sorted, selectable video-capable devices.
pub fn device_entries(matched: &[MatchedDevice]) -> Vec<PreviewDeviceInfo> {
    let mut entries: Vec<PreviewDeviceInfo> = Vec::new();
    let mut seen_ids: Vec<String> = Vec::new();
    for device in matched {
        if device.video_node.is_none() && device.camera_path.is_none() {
            continue;
        }
        if seen_ids.iter().any(|id| id == &device.device_id) {
            continue;
        }
        let best = find_device(matched, &device.device_id).unwrap_or(device);
        seen_ids.push(device.device_id.clone());
        entries.push(PreviewDeviceInfo {
            device_id: best.device_id.clone(),
            name: device_display_name(best),
            generation: best.generation,
            profile: best.profile.clone(),
            camera_path: best.camera_path.clone(),
            serial_path: best.serial_path.clone(),
            has_serial: best.serial_node.is_some() || best.serial_path.is_some(),
            has_video: best.video_node.is_some() || best.camera_path.is_some(),
        });
    }
    entries.sort_by_key(|entry| {
        (
            u8::from(entry.generation != Generation::KvmGoGen3),
            entry.device_id.clone(),
        )
    });
    entries
}

/// Build the subsystem presence snapshot for the selected target device.
pub fn presence_for_device(
    matched: Option<&MatchedDevice>,
    audio_keys: &[String],
) -> DevicePresence {
    let mut presence = DevicePresence::default();
    if let Some(device) = matched {
        if let Some(path) = &device.hid_path {
            presence.set(Subsystem::Hid, path.clone());
        }
        if let Some(path) = &device.serial_path {
            presence.set(Subsystem::Serial, path.clone());
        }
        if let Some(camera) = &device.camera_path {
            presence.set(Subsystem::Camera, camera.clone());
        }
    }
    for key in audio_keys {
        presence.set(Subsystem::Audio, key.clone());
    }
    presence
}

/// Test-only switches that let headless UI screenshot tests drive the
/// backend into session states without touching real serial/HID/audio
/// hardware or opening user settings.
#[cfg(test)]
#[derive(Debug, Default)]
struct TestHardware {
    enabled: bool,
    fail_open_serial: Option<String>,
    fail_open_control: Option<String>,
    serial_baudrate: Option<u32>,
    audio_available: bool,
}

/// Whether a device can keep a video-only session alive when its serial link
/// cannot be opened (camera or vendor HID present).
fn can_video_fallback(matched: &MatchedDevice) -> bool {
    matched.camera_path.is_some() || matched.hid_path.is_some()
}

/// Identity of the OS device node behind a serial callout path.
///
/// On Unix this is the node's `st_rdev` (major/minor pair). macOS allocates a
/// fresh minor number every time a USB serial device re-enumerates, so the
/// same `/dev/cu.usbmodem*` path can point at a new node while an already
/// opened handle still refers to the dead one.
#[cfg(unix)]
fn serial_node_identity(path: &str) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).ok()?;
    Some(metadata.rdev())
}

#[cfg(not(unix))]
fn serial_node_identity(_path: &str) -> Option<u64> {
    None
}

/// Background serial-open attempt state. Opening a USB CDC port on macOS can
/// block inside the kernel when the device is resetting/re-enumerating, so the
/// blocking `SerialSession::open` runs on a worker thread and the UI polls for
/// the result instead of freezing.
enum SerialOpenState {
    Pending {
        path: String,
        receiver: Receiver<Result<SerialSession, String>>,
        started: Instant,
    },
    Ready {
        path: String,
        result: Box<Result<SerialSession, String>>,
    },
    Backoff {
        until: Instant,
    },
}

/// Real host backend driven by [`openterface_kvm_essential_kvm::SessionOrchestrator`].
pub struct PreviewBackend {
    pending_source: Option<PreviewSource>,
    device_unique_id: String,
    selection_reason: String,
    video_format: Option<VideoFormat>,
    pipeline: Option<CapturePipeline>,
    audio: Option<PreviewAudio>,
    audio_volume_percent: u8,
    audio_muted: bool,
    audio_auto_unmute_at: Option<Instant>,
    audio_ever_started: bool,
    control: Option<ChipSession>,
    control_device: Option<DeviceInfo>,
    serial_port: Option<String>,
    /// Device-node identity captured when the serial port was opened; used to
    /// detect re-enumeration behind an unchanged `/dev/cu.*` path.
    serial_node_id: Option<u64>,
    serial_open: Option<SerialOpenState>,
    serial_fallback: bool,
    input: HostInput,
    target_device_id: Option<String>,
    matched_all: Vec<MatchedDevice>,
    matched_current: Option<MatchedDevice>,
    devices: Vec<PreviewDeviceInfo>,
    audio_keys: Vec<String>,
    target_name: String,
    target_generation: Generation,
    target_profile: String,
    target_video_chip: Option<VideoChipKind>,
    target_serial_chip: Option<openterface_kvm_essential_core::SerialChipKind>,
    supports_usb_switch: bool,
    ch9329_baudrate_preference: Option<u32>,
    last_hdmi: Option<VideoInputStatus>,
    usb_mode: Option<UsbMode>,
    usb_error: Option<String>,
    auto_selected_target: Option<String>,
    #[cfg(test)]
    test_hardware: TestHardware,
    #[cfg(test)]
    test_audio_stats: Option<LoopbackStats>,
}

impl PreviewBackend {
    pub fn new(prepared: PreviewSource) -> Self {
        let device_unique_id = prepared.device_unique_id.clone();
        let selection_reason = prepared.selection_reason.clone();
        let video_format = Some(prepared.format);
        Self {
            pending_source: Some(prepared),
            device_unique_id,
            selection_reason,
            video_format,
            pipeline: None,
            audio: None,
            audio_volume_percent: 80,
            audio_muted: true,
            audio_auto_unmute_at: None,
            audio_ever_started: false,
            control: None,
            control_device: None,
            serial_port: None,
            serial_node_id: None,
            serial_open: None,
            serial_fallback: false,
            input: HostInput::detached(HostPlatform::current()),
            target_device_id: None,
            matched_all: Vec::new(),
            matched_current: None,
            devices: Vec::new(),
            audio_keys: Vec::new(),
            target_name: String::new(),
            target_generation: Generation::Unknown,
            target_profile: String::new(),
            target_video_chip: None,
            target_serial_chip: None,
            supports_usb_switch: false,
            ch9329_baudrate_preference: None,
            last_hdmi: None,
            usb_mode: None,
            usb_error: None,
            auto_selected_target: None,
            #[cfg(test)]
            test_hardware: TestHardware::default(),
            #[cfg(test)]
            test_audio_stats: None,
        }
    }

    /// Enable simulated serial/control transport so the orchestrator can reach
    /// `Ready` without real hardware (tests only).
    #[cfg(test)]
    pub(crate) fn enable_test_hardware(&mut self) {
        self.test_hardware.enabled = true;
        self.test_hardware.serial_baudrate = self
            .ch9329_baudrate_preference
            .or(Some(CH9329_PREFERRED_BAUDRATE));
    }

    #[cfg(test)]
    pub(crate) fn set_test_audio_available(&mut self, available: bool) {
        self.test_hardware.audio_available = available;
    }

    #[cfg(test)]
    pub(crate) fn set_test_audio_stats(&mut self, stats: Option<LoopbackStats>) {
        self.test_audio_stats = stats;
    }

    /// Current loopback statistics for the UI (simulated in tests).
    pub fn audio_stats(&self) -> Option<LoopbackStats> {
        #[cfg(test)]
        if let Some(stats) = &self.test_audio_stats {
            return Some(stats.clone());
        }
        self.audio.as_ref().map(|audio| audio.loopback.stats())
    }

    #[cfg(test)]
    pub(crate) fn set_test_open_failures(&mut self, serial: Option<&str>, control: Option<&str>) {
        self.test_hardware.fail_open_serial = serial.map(str::to_string);
        self.test_hardware.fail_open_control = control.map(str::to_string);
    }

    #[cfg(test)]
    pub(crate) fn set_test_hdmi_status(&mut self, status: VideoInputStatus) {
        self.last_hdmi = Some(status);
    }

    #[cfg(test)]
    pub(crate) fn set_test_usb_mode(&mut self, mode: UsbMode) {
        self.usb_mode = Some(mode);
    }

    /// True when an audio loopback is available (or simulated in tests).
    pub fn audio_available(&self) -> bool {
        #[cfg(test)]
        if self.test_hardware.audio_available {
            return true;
        }
        self.audio.is_some()
    }

    /// Apply a raw discovery poll: refresh the device list and target match.
    pub fn update_discovery(&mut self, raw: &RawSnapshot) {
        self.matched_all = raw.matched.clone();
        self.devices = device_entries(&raw.matched);
        self.audio_keys = raw.audio_keys.clone();
        self.refresh_target();
    }

    fn refresh_target(&mut self) {
        self.auto_selected_target = None;
        let mut found: Option<MatchedDevice> = None;
        if let Some(device_id) = self.target_device_id.clone() {
            found = find_device(&self.matched_all, &device_id).cloned();
        }
        if found.is_none() {
            if let Some(device) = self
                .matched_all
                .iter()
                .filter(|device| {
                    device.camera_path.as_deref() == Some(self.device_unique_id.as_str())
                })
                .max_by_key(|device| {
                    (
                        u8::from(device.video_node.is_some()),
                        u8::from(device.serial_node.is_some()),
                        u8::from(device.hid_path.is_some()),
                    )
                })
            {
                found = Some(device.clone());
                self.target_device_id = Some(device.device_id.clone());
            }
        }
        if found.is_none() && self.target_device_id.is_some() {
            // The previously selected target is gone. If another Openterface
            // device is now present (hardware swap), switch to it and reopen
            // its own video source instead of staying stuck on the old id.
            if let Some(device) = preferred_video_device(&self.matched_all) {
                let device_id = device.device_id.clone();
                self.target_device_id = Some(device_id.clone());
                self.device_unique_id = device.camera_path.clone().unwrap_or_default();
                self.pending_source = None;
                self.video_format = None;
                self.selection_reason = format!("auto:{device_id}");
                self.last_hdmi = None;
                self.usb_mode = None;
                self.usb_error = None;
                self.auto_selected_target = Some(device_id);
                found = Some(device);
            }
        }
        self.matched_current = found.clone();
        if let Some(device) = found {
            if let Some(camera) = &device.camera_path {
                if self.pending_source.is_none() {
                    self.device_unique_id = camera.clone();
                }
            }
            self.apply_display(&device);
        }
    }

    /// Consume the id of a device that was auto-selected because the previous
    /// target disappeared. The caller should restart the session so the new
    /// device is opened cleanly.
    pub fn take_auto_selected_target(&mut self) -> Option<String> {
        self.auto_selected_target.take()
    }

    fn apply_display(&mut self, device: &MatchedDevice) {
        self.target_name = device_display_name(device);
        self.target_generation = device.generation;
        self.target_profile = device.profile.clone();
        self.target_video_chip = Some(device.video_chip);
        self.target_serial_chip = device.serial_chip;
        self.supports_usb_switch = device.supports_usb_role_switch();
    }

    /// Device presence for the current target, fed into the orchestrator.
    pub fn presence(&self) -> DevicePresence {
        let mut presence = presence_for_device(self.matched_current.as_ref(), &self.audio_keys);
        if self.serial_fallback {
            // The serial port failed to open (or is being retried in the
            // background); keep the video session alive without treating the
            // flapping serial node as a device loss.
            presence.set_mut(Subsystem::Serial).clear();
        }
        presence
    }

    /// Select another video-capable matched device (multi-device UI).
    pub fn select_device(&mut self, device_id: &str) -> Result<(), String> {
        let device = find_device(&self.matched_all, device_id)
            .cloned()
            .ok_or_else(|| format!("device {device_id} is no longer present"))?;
        if device.video_node.is_none() && device.camera_path.is_none() {
            return Err(format!("device {device_id} has no video capture device"));
        }
        self.target_device_id = Some(device_id.to_string());
        self.matched_current = Some(device.clone());
        self.device_unique_id = device.camera_path.clone().unwrap_or_default();
        self.pending_source = None;
        self.video_format = None;
        self.selection_reason = format!("selected:{device_id}");
        self.apply_display(&device);
        self.last_hdmi = None;
        self.usb_mode = None;
        self.usb_error = None;
        Ok(())
    }

    pub fn devices(&self) -> &[PreviewDeviceInfo] {
        &self.devices
    }

    /// True when the selected target device is currently present.
    pub fn has_current_device(&self) -> bool {
        self.matched_current.is_some()
    }

    pub fn target_device_id(&self) -> Option<&str> {
        self.target_device_id.as_deref()
    }

    pub fn device_unique_id(&self) -> &str {
        &self.device_unique_id
    }

    pub fn selection_reason(&self) -> &str {
        &self.selection_reason
    }

    /// Serial callout device currently held by the input session, if open.
    pub fn serial_port(&self) -> Option<&str> {
        self.serial_port.as_deref()
    }

    /// Baudrate of the open serial link, if any.
    pub fn serial_baudrate(&self) -> Option<u32> {
        #[cfg(test)]
        if self.test_hardware.enabled {
            return self.test_hardware.serial_baudrate;
        }
        self.input.serial_baudrate()
    }

    /// True when the selected target uses a CH9329 serial chip.
    pub fn is_ch9329(&self) -> bool {
        self.input.serial_chip() == Some(SerialChipKind::Ch9329)
            || self.target_serial_chip == Some(SerialChipKind::Ch9329)
    }

    /// Remember the user's CH9329 baudrate choice for reconnects.
    pub fn set_ch9329_baudrate_preference(&mut self, baudrate: Option<u32>) {
        self.ch9329_baudrate_preference = baudrate.filter(|baudrate| {
            *baudrate == openterface_kvm_essential_kvm::serial::CH9329_BAUDRATE_LOW
                || *baudrate == openterface_kvm_essential_kvm::serial::CH9329_BAUDRATE_HIGH
        });
    }

    /// Switch the CH9329 baudrate live and remember it for reconnects.
    pub fn set_serial_baudrate(&mut self, target: u32) -> Result<u32, String> {
        let baudrate = self.input.set_serial_baudrate(target)?;
        self.ch9329_baudrate_preference = Some(baudrate);
        Ok(baudrate)
    }

    /// Reset the CH9329 chip to recover an unresponsive serial/HID link.
    pub fn reset_serial(&mut self) -> Result<(), String> {
        self.input.reset_serial()
    }

    pub fn device_name(&self) -> &str {
        if self.target_name.is_empty() {
            &self.device_unique_id
        } else {
            &self.target_name
        }
    }

    pub fn generation(&self) -> Generation {
        self.target_generation
    }

    pub fn profile(&self) -> &str {
        &self.target_profile
    }

    pub fn supports_usb_switch(&self) -> bool {
        self.supports_usb_switch
    }

    pub fn video_format(&self) -> Option<VideoFormat> {
        self.video_format
    }

    pub fn pipeline(&self) -> Option<&CapturePipeline> {
        self.pipeline.as_ref()
    }

    pub fn input(&self) -> &HostInput {
        &self.input
    }

    pub fn input_mut(&mut self) -> &mut HostInput {
        &mut self.input
    }

    pub fn set_audio_volume_percent(&mut self, percent: u8) {
        self.audio_volume_percent = percent.min(100);
        if let Some(audio) = self.audio.as_ref() {
            audio
                .loopback
                .set_volume(f32::from(self.audio_volume_percent) / 100.0);
        }
    }

    pub fn set_audio_muted(&mut self, muted: bool) {
        self.audio_muted = muted;
        if let Some(audio) = self.audio.as_ref() {
            audio.loopback.set_muted(muted);
        }
    }

    /// Schedule the first-connect fade-in (clock starts once audio runs).
    pub fn schedule_audio_fade_in(&mut self, now: Instant) {
        if !self.audio_ever_started && self.audio.is_some() && self.audio_auto_unmute_at.is_none() {
            self.audio_auto_unmute_at = Some(now + AUDIO_FADE_IN_DELAY);
        }
    }

    pub fn take_due_audio_unmute(&mut self, now: Instant) -> bool {
        match self.audio_auto_unmute_at {
            Some(at) if now >= at => {
                self.audio_auto_unmute_at = None;
                self.audio_ever_started = true;
                self.set_audio_muted(false);
                true
            }
            _ => false,
        }
    }

    pub fn reset_audio_fade_in(&mut self) {
        self.audio_auto_unmute_at = None;
    }

    /// User toggled mute explicitly; never auto-unmute this or later audio.
    pub fn cancel_audio_auto_unmute(&mut self) {
        self.audio_auto_unmute_at = None;
        self.audio_ever_started = true;
    }

    pub fn chip_label(&self) -> Option<&'static str> {
        self.control
            .as_ref()
            .map(|session| session.chip().label())
            .or_else(|| self.target_video_chip.map(|chip| chip.label()))
    }

    pub fn firmware_label(&self) -> Option<String> {
        self.control
            .as_ref()
            .and_then(|session| session.firmware())
            .map(|firmware| firmware.label())
    }

    /// Compact numeric firmware version (`25052210`) used for remote version
    /// comparison by the firmware update page.
    pub fn firmware_numeric_label(&self) -> Option<String> {
        self.control
            .as_ref()
            .and_then(|session| session.firmware())
            .map(|firmware| firmware.numeric_label())
    }

    /// HID device descriptor for the control/video chip interface. Used by the
    /// firmware update page to open an independent HID session for flashing.
    pub fn control_device_info(&self) -> Option<DeviceInfo> {
        self.control_device.clone().or_else(|| {
            self.matched_current
                .as_ref()
                .and_then(|device| device.control_device_info())
        })
    }

    /// Video chip kind of the currently selected target (Unknown if none).
    pub fn video_chip_kind(&self) -> VideoChipKind {
        self.target_video_chip.unwrap_or(VideoChipKind::Unknown)
    }

    pub fn control_degraded(&self) -> bool {
        self.control
            .as_ref()
            .is_some_and(|session| session.is_degraded())
    }

    pub fn target_chip_summary(&self) -> String {
        let video = self
            .target_video_chip
            .map(|chip| chip.label())
            .unwrap_or("unknown");
        let serial = self
            .target_serial_chip
            .map(|chip| chip.label())
            .unwrap_or("-");
        format!("{video}/{serial}")
    }

    pub fn last_hdmi(&self) -> Option<VideoInputStatus> {
        self.last_hdmi
    }

    pub fn poll_hdmi_status(&mut self) -> Option<VideoInputStatus> {
        #[cfg(test)]
        if self.test_hardware.enabled {
            return self.last_hdmi;
        }
        let status = self.control.as_mut()?.poll_input_status().ok()?;
        self.last_hdmi = Some(status);
        Some(status)
    }

    pub fn clear_hdmi_status(&mut self) {
        self.last_hdmi = None;
    }

    pub fn usb_mode(&self) -> Option<UsbMode> {
        self.usb_mode
    }

    pub fn usb_error(&self) -> Option<&str> {
        self.usb_error.as_deref()
    }

    pub fn clear_usb_state(&mut self) {
        self.usb_mode = None;
        self.usb_error = None;
    }

    fn bind_usb_controller(&self) -> Result<UsbModeController<'_>, String> {
        let device = self
            .control_device
            .as_ref()
            .ok_or_else(|| "control session is not open".to_string())?;
        let chip = self.control.as_ref();
        let transport: Option<&SerialTransport> = self.input.serial_transport();
        let dtr: Option<Arc<dyn DtrPulse>> = Some(Arc::new(|path: &str, hold_ms: u64| {
            openterface_kvm_essential_platform::pulse_serial_dtr(path, hold_ms)
        }));
        UsbModeController::bind(device, chip, transport, self.serial_port.as_deref(), dtr)
            .map_err(|error| error.to_string())
    }

    /// CH32V208 devices switch USB role through the serial session's framed
    /// parser (skipping keyboard/mouse ACK frames); other devices use Core's
    /// MS21xx register / DTR providers.
    fn uses_serial_usb_switch(&self) -> bool {
        self.matched_current
            .as_ref()
            .is_some_and(|device| device.supports_serial_usb_switch())
            && self.input.serial_transport().is_some()
    }

    /// Query the current USB role (host/target).
    pub fn query_usb_mode(&mut self) -> Result<UsbMode, String> {
        #[cfg(test)]
        if self.test_hardware.enabled {
            let mode = self.usb_mode.unwrap_or(UsbMode::Host);
            self.usb_mode = Some(mode);
            self.usb_error = None;
            return Ok(mode);
        }
        let result: Result<UsbMode, String> = if self.uses_serial_usb_switch() {
            self.input.serial_usb_mode()
        } else {
            let mut controller = self.bind_usb_controller()?;
            controller.get().map_err(|error| error.to_string())
        };
        match &result {
            Ok(mode) => {
                self.usb_mode = Some(*mode);
                self.usb_error = None;
            }
            Err(error) => self.usb_error = Some(error.clone()),
        }
        result
    }

    /// Switch the USB role (host/target).
    pub fn set_usb_mode(&mut self, mode: UsbMode) -> Result<UsbModeChange, String> {
        let result = if self.uses_serial_usb_switch() {
            self.input
                .serial_set_usb_mode(mode)
                .map(|observed| UsbModeChange {
                    mode: observed,
                    route: UsbModeRoute::SerialCommand,
                    dtr_pulsed: None,
                })
        } else {
            let mut controller = self.bind_usb_controller()?;
            controller.set(mode).map_err(|error| error.to_string())
        };
        match &result {
            Ok(change) => {
                self.usb_mode = Some(change.mode);
                self.usb_error = None;
            }
            Err(error) => self.usb_error = Some(error.clone()),
        }
        result
    }

    pub fn audio_for_log(&self) -> String {
        match &self.audio {
            Some(audio) => format!(
                "audio_input={} audio_output={} audio_format={} audio_output_format={}",
                audio.input_uid, audio.output_uid, audio.input_format, audio.output_format
            ),
            None => "audio_input=- audio_output=- audio_format=- audio_output_format=-".to_string(),
        }
    }
}

impl PreviewBackend {
    /// Advance the background serial-open attempt: collect a finished result
    /// or time out a stuck kernel `open()` into a cool-down.
    fn poll_serial_open(&mut self) {
        let now = Instant::now();
        match self.serial_open.take() {
            Some(SerialOpenState::Pending {
                path,
                receiver,
                started,
            }) => match receiver.try_recv() {
                Ok(result) => {
                    self.serial_open = Some(SerialOpenState::Ready {
                        path,
                        result: Box::new(result),
                    });
                }
                Err(TryRecvError::Empty) => {
                    if now.duration_since(started) >= SERIAL_OPEN_TIMEOUT {
                        // Abandon the stuck worker. Dropping the receiver makes
                        // it close the fd if the kernel open ever returns.
                        if self
                            .matched_current
                            .as_ref()
                            .is_some_and(can_video_fallback)
                        {
                            // Let the session proceed as a degraded video-only
                            // session and retry the serial link later.
                            self.serial_fallback = true;
                        }
                        self.serial_open = Some(SerialOpenState::Backoff {
                            until: now + SERIAL_OPEN_BACKOFF,
                        });
                    } else {
                        self.serial_open = Some(SerialOpenState::Pending {
                            path,
                            receiver,
                            started,
                        });
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.serial_open = Some(SerialOpenState::Ready {
                        path,
                        result: Box::new(
                            Err("serial open worker stopped unexpectedly".to_string()),
                        ),
                    });
                }
            },
            Some(SerialOpenState::Backoff { until }) => {
                if now < until {
                    self.serial_open = Some(SerialOpenState::Backoff { until });
                }
            }
            other => self.serial_open = other,
        }
    }

    /// True when the open serial handle no longer matches the current device
    /// node (for example after USB re-enumeration assigned a new minor).
    fn serial_link_stale(&self, path: &str) -> bool {
        match self.serial_node_id {
            Some(recorded) => serial_node_identity(path) != Some(recorded),
            None => false,
        }
    }

    /// Drop a stale serial handle after the node was re-enumerated or removed.
    ///
    /// The session becomes a degraded video session (presence omits the
    /// stale Serial entry): a full session reconnects via the orchestrator,
    /// while a degraded one lets `maintain_serial_link` re-open the new node.
    fn invalidate_stale_serial(&mut self) {
        self.input.close_serial();
        self.serial_port = None;
        self.serial_node_id = None;
        self.serial_open = None;
        self.serial_fallback = true;
    }

    /// Retry the serial link in the background while a video-only/degraded
    /// session is `Ready`; attach input as soon as the port opens.
    pub fn maintain_serial_link(&mut self) {
        #[cfg(test)]
        if self.test_hardware.enabled {
            return;
        }
        if let Some(path) = self.serial_port.clone() {
            if self.serial_link_stale(&path) {
                self.invalidate_stale_serial();
            }
            return;
        }
        let Some(matched) = self.matched_current.clone() else {
            return;
        };
        let has_serial_node = matched.serial_node.is_some() || matched.serial_path.is_some();
        if !has_serial_node {
            return;
        }
        self.poll_serial_open();
        match self.serial_open.take() {
            Some(SerialOpenState::Pending {
                path,
                receiver,
                started,
            }) => {
                self.serial_open = Some(SerialOpenState::Pending {
                    path,
                    receiver,
                    started,
                });
            }
            Some(SerialOpenState::Backoff { until }) if Instant::now() < until => {
                self.serial_open = Some(SerialOpenState::Backoff { until });
            }
            Some(SerialOpenState::Ready { path, result }) => match *result {
                Ok(session) => {
                    let expected = matched
                        .serial_path
                        .clone()
                        .or_else(openterface_kvm_essential_platform::default_serial_port);
                    if expected.as_deref() == Some(path.as_str()) {
                        self.input.attach_serial(session);
                        self.serial_node_id = serial_node_identity(&path);
                        self.serial_port = Some(path);
                        self.serial_fallback = false;
                        self.clear_usb_state();
                    } else {
                        self.serial_open = Some(SerialOpenState::Backoff {
                            until: Instant::now() + SERIAL_OPEN_BACKOFF,
                        });
                    }
                }
                Err(_) => {
                    self.serial_open = Some(SerialOpenState::Backoff {
                        until: Instant::now() + SERIAL_OPEN_BACKOFF,
                    });
                }
            },
            _ => {
                if self.start_serial_open(&matched).is_err() {
                    self.serial_open = Some(SerialOpenState::Backoff {
                        until: Instant::now() + SERIAL_OPEN_BACKOFF,
                    });
                }
            }
        }
    }

    /// Spawn the blocking OS serial open on a worker thread and remember its
    /// pending state. Returns the selected port path.
    fn start_serial_open(&mut self, matched: &MatchedDevice) -> Result<String, String> {
        let port = matched
            .serial_path
            .clone()
            .or_else(openterface_kvm_essential_platform::default_serial_port)
            .ok_or_else(|| "no serial port device found".to_string())?;
        let mut info = matched
            .serial_device_info()
            .ok_or_else(|| "matched device has no serial node".to_string())?;
        info.set_serial_path(&port);
        self.input.close_serial();
        let chip = SerialChipKind::from_vid_pid(info.vendor_id(), info.product_id());
        let preferred = self
            .ch9329_baudrate_preference
            .unwrap_or(CH9329_PREFERRED_BAUDRATE);
        let path = port.clone();
        let (sender, receiver) = channel();
        thread::Builder::new()
            .name("openterface-serial-open".to_string())
            .spawn(move || {
                let result = if chip == SerialChipKind::Ch9329 {
                    SerialSession::open_with_ch9329_preference(&info, preferred)
                } else {
                    SerialSession::open(&info)
                }
                .map_err(|error| format!("open {path}: {error}"));
                let _ = sender.send(result);
            })
            .map_err(|error| format!("spawn serial open worker: {error}"))?;
        self.serial_open = Some(SerialOpenState::Pending {
            path: port.clone(),
            receiver,
            started: Instant::now(),
        });
        Ok(port)
    }
}

impl SessionBackend for PreviewBackend {
    fn release_input(&mut self) {
        self.input.release_input();
    }

    fn close_serial(&mut self) {
        self.serial_open = None;
        self.serial_fallback = false;
        self.input.close_serial();
        #[cfg(test)]
        self.input.set_test_connected(false);
        self.serial_port = None;
        self.serial_node_id = None;
        self.clear_usb_state();
    }

    fn close_control(&mut self) {
        if let Some(session) = self.control.take() {
            let _ = session.close();
        }
        self.control_device = None;
        self.clear_hdmi_status();
    }

    fn stop_video(&mut self) {
        if let Some(mut pipeline) = self.pipeline.take() {
            pipeline.stop();
        }
    }

    fn stop_audio(&mut self) {
        if let Some(mut audio) = self.audio.take() {
            audio.loopback.stop();
        }
        self.reset_audio_fade_in();
    }

    fn open_serial(&mut self) -> Result<(), String> {
        let matched = self
            .matched_current
            .as_ref()
            .ok_or_else(|| "no matched Openterface serial device".to_string())?
            .clone();
        // Video-composite boards without a CDC serial node (such as the V3
        // MS2109S revision) still expose camera and vendor HID; open a
        // video-only session with input detached instead of failing.
        let has_serial_node = matched.serial_node.is_some() || matched.serial_path.is_some();
        let video_only =
            !has_serial_node && (matched.camera_path.is_some() || matched.hid_path.is_some());
        #[cfg(test)]
        if self.test_hardware.enabled {
            if let Some(error) = self.test_hardware.fail_open_serial.clone() {
                return Err(error);
            }
            self.serial_port = matched
                .serial_path
                .clone()
                .or_else(|| has_serial_node.then(|| "/dev/cu.test".to_string()));
            self.input.set_test_connected(!video_only);
            self.clear_usb_state();
            return Ok(());
        }
        if video_only {
            self.serial_open = None;
            self.clear_usb_state();
            return Ok(());
        }
        self.poll_serial_open();
        match self.serial_open.take() {
            Some(SerialOpenState::Ready { path, result }) => {
                let expected = matched
                    .serial_path
                    .clone()
                    .or_else(openterface_kvm_essential_platform::default_serial_port);
                if expected.as_deref() != Some(path.as_str()) {
                    return Err(format!("serial device changed while opening {path}"));
                }
                match *result {
                    Ok(session) => {
                        self.input.attach_serial(session);
                        self.serial_node_id = serial_node_identity(&path);
                        self.serial_port = Some(path);
                        self.serial_fallback = false;
                        self.clear_usb_state();
                        return Ok(());
                    }
                    Err(error) => {
                        if can_video_fallback(&matched) {
                            // Keep video/control alive and retry the serial
                            // link in the background.
                            self.serial_fallback = true;
                            self.serial_open = Some(SerialOpenState::Backoff {
                                until: Instant::now() + SERIAL_OPEN_BACKOFF,
                            });
                            return Ok(());
                        }
                        return Err(error);
                    }
                }
            }
            Some(SerialOpenState::Backoff { until }) => {
                if can_video_fallback(&matched) {
                    self.serial_fallback = true;
                    self.serial_open = Some(SerialOpenState::Backoff { until });
                    return Ok(());
                }
                self.serial_open = Some(SerialOpenState::Backoff { until });
                return Err("serial open backing off".to_string());
            }
            Some(SerialOpenState::Pending {
                path,
                receiver,
                started,
            }) => {
                self.serial_open = Some(SerialOpenState::Pending {
                    path,
                    receiver,
                    started,
                });
                return Err("serial open in progress".to_string());
            }
            None => {}
        }
        let port = self.start_serial_open(&matched)?;
        Err(format!("opening {port}"))
    }

    fn serial_open_in_progress(&mut self) -> bool {
        self.poll_serial_open();
        match self.serial_open {
            Some(SerialOpenState::Pending { .. }) => true,
            // A degraded video session may proceed while the serial cool-down
            // runs; otherwise keep waiting for the next attempt.
            Some(SerialOpenState::Backoff { .. }) => !self.serial_fallback,
            _ => false,
        }
    }

    fn cancel_serial_open(&mut self) {
        self.serial_open = None;
        self.serial_fallback = false;
    }

    fn serial_link_optional(&self) -> bool {
        self.serial_fallback
    }

    fn open_control(&mut self) -> Result<(), String> {
        let matched = self
            .matched_current
            .as_ref()
            .ok_or_else(|| "no matched Openterface control device".to_string())?;
        #[cfg(test)]
        if self.test_hardware.enabled {
            let _ = matched;
            if let Some(error) = self.test_hardware.fail_open_control.clone() {
                return Err(error);
            }
            return Ok(());
        }
        let mut candidates: Vec<DeviceInfo> = Vec::new();
        if let Some(info) = matched.control_device_info() {
            candidates.push(info);
        }
        if let Some(info) = matched.video_device_info() {
            let duplicate = candidates
                .iter()
                .any(|existing| existing.profile_id() == info.profile_id());
            if !duplicate {
                candidates.push(info);
            }
        }
        let mut last_error = "no matched Openterface control device".to_string();
        for info in candidates {
            match ChipSession::open_initialized(&info) {
                Ok(session) => {
                    self.control = Some(session);
                    self.control_device = Some(info);
                    self.clear_hdmi_status();
                    self.clear_usb_state();
                    return Ok(());
                }
                Err(error) => {
                    last_error = format!("control init failed: {error}");
                }
            }
        }
        Err(last_error)
    }

    fn start_video(&mut self) -> Result<(), String> {
        if self.pipeline.is_some() {
            self.stop_video();
        }
        let prepared = match self.pending_source.take() {
            Some(prepared) => {
                self.device_unique_id = prepared.device_unique_id.clone();
                self.video_format = Some(prepared.format);
                self.selection_reason = prepared.selection_reason.clone();
                prepared
            }
            None => {
                #[cfg(test)]
                if self.test_hardware.enabled {
                    // After a hardware swap there is no pending prepared source;
                    // tests cannot open a real camera, so treat video as started.
                    self.video_format = None;
                    self.selection_reason = "test:switched".to_string();
                    return Ok(());
                }
                let prepared = crate::video::open_preview_source(&self.device_unique_id)?;
                self.video_format = Some(prepared.format);
                prepared
            }
        };
        let options = PipelineOptions {
            frame_timeout: FRAME_TIMEOUT,
            reconnect_delay: RECONNECT_DELAY,
            no_signal_after_timeouts: NO_SIGNAL_AFTER_TIMEOUTS,
        };
        let pipeline =
            CapturePipeline::start(prepared.source, prepared.format, options).map_err(|error| {
                let (_, _, message) = map_video_error(&error);
                message
            })?;
        self.pipeline = Some(pipeline);
        Ok(())
    }

    fn start_audio(&mut self) -> Result<(), String> {
        if self.audio.is_some() {
            self.stop_audio();
        }
        #[cfg(test)]
        if self.test_hardware.enabled {
            self.reset_audio_fade_in();
            return Ok(());
        }
        let audio = prepare_preview_audio()?;
        audio
            .loopback
            .set_volume(f32::from(self.audio_volume_percent) / 100.0);
        audio.loopback.set_muted(self.audio_muted);
        self.audio = Some(audio);
        self.reset_audio_fade_in();
        Ok(())
    }
}

/// Convenience: build a USB-device placeholder for tests.
#[cfg(test)]
fn usb_node(vendor_id: u16, product_id: u16, name: &str, location: &str) -> UsbDevice {
    UsbDevice {
        vendor_id,
        product_id,
        name: name.to_string(),
        manufacturer: "test".to_string(),
        serial_number: String::new(),
        location: location.to_string(),
        backend: "test".to_string(),
    }
}

#[cfg(test)]
fn matched_device(
    device_id: &str,
    camera: Option<&str>,
    serial: Option<&str>,
    hid: Option<&str>,
) -> MatchedDevice {
    MatchedDevice {
        generation: Generation::KvmGoGen3,
        profile: "kvm-go-gen3".to_string(),
        video_profile: Some("ms2130s-video".to_string()),
        serial_profile: Some("kvm-go-gen3".to_string()),
        device_id: device_id.to_string(),
        video_node: Some(usb_node(0x345F, 0x2132, "USB3 Video", "00200000")),
        serial_node: serial.map(|_| usb_node(0x1A86, 0xFE0C, "Openterface Host", "00120000")),
        hid_path: hid.map(str::to_string),
        serial_path: serial.map(str::to_string),
        camera_path: camera.map(str::to_string),
        serial_chip: serial.map(|_| openterface_kvm_essential_core::SerialChipKind::Ch32v208),
        video_chip: VideoChipKind::Ms2130s,
        protocol_flags: 0x6,
        interface_flags: 0,
        default_baudrate: 9600,
        capabilities: 0x1FFF,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_format() -> VideoFormat {
        VideoFormat::new(1920, 1080, 30_000, PixelFormat::Bgra)
    }

    fn test_source(device_unique_id: &str) -> PreviewSource {
        let format = test_format();
        PreviewSource {
            source: Box::new(openterface_kvm_essential_video::FakeVideoSource::new(vec![
                format,
            ])),
            format,
            device_unique_id: device_unique_id.to_string(),
            selection_reason: "test".to_string(),
        }
    }

    #[test]
    fn ch9329_detection_and_preference_filtering() {
        let mut backend = PreviewBackend::new(test_source("cam"));
        assert!(!backend.is_ch9329());
        backend.target_serial_chip = Some(SerialChipKind::Ch9329);
        assert!(backend.is_ch9329());

        backend.set_ch9329_baudrate_preference(Some(38400));
        assert_eq!(backend.ch9329_baudrate_preference, None);
        backend.set_ch9329_baudrate_preference(Some(9600));
        assert_eq!(backend.ch9329_baudrate_preference, Some(9600));
        backend.set_ch9329_baudrate_preference(Some(115200));
        assert_eq!(backend.ch9329_baudrate_preference, Some(115200));
    }

    #[test]
    fn device_entries_filter_video_devices_and_sort_preferred_generation() {
        let mut mini = matched_device("534d:2109@00110000", None, None, None);
        mini.generation = Generation::MiniKvm;
        mini.video_node = Some(usb_node(0x534D, 0x2109, "USB Camera", "00110000"));
        let go = matched_device(
            "345f:2132@00200000",
            Some("0x200000345f2132"),
            Some("/dev/cu.usbmodem01"),
            Some("345f:2132@00200000"),
        );
        // Serial-only match entry is ignored by the video selector.
        let serial_only = matched_device("1a86:fe0c@00120000", None, Some("/dev/cu.x"), None);
        let mut serial_only = serial_only;
        serial_only.video_node = None;

        let entries = device_entries(&[mini, go, serial_only]);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].device_id, "345f:2132@00200000");
        assert_eq!(entries[0].generation, Generation::KvmGoGen3);
        assert_eq!(entries[0].name, "Openterface Host");
        assert!(entries[0].has_serial && entries[0].has_video);
        assert_eq!(entries[1].device_id, "534d:2109@00110000");
        assert_eq!(entries[1].generation, Generation::MiniKvm);
    }

    #[test]
    fn presence_tracks_selected_device_and_audio_keys() {
        let device = matched_device(
            "345f:2132@00200000",
            Some("0x200000345f2132"),
            Some("/dev/cu.usbmodem01"),
            Some("345f:2132@00200000"),
        );
        let presence = presence_for_device(Some(&device), &["audio-uid".to_string()]);
        assert!(presence.has(Subsystem::Hid));
        assert!(presence.has(Subsystem::Serial));
        assert!(presence.has(Subsystem::Camera));
        assert!(presence.contains(Subsystem::Audio, "audio-uid"));

        let absent = presence_for_device(None, &[]);
        assert!(absent.is_empty());
    }

    #[test]
    fn backend_selects_target_and_handles_disappearance() {
        let mut backend = PreviewBackend::new(test_source("0x200000345f2132"));
        let go = matched_device(
            "345f:2132@00200000",
            Some("0x200000345f2132"),
            Some("/dev/cu.usbmodem01"),
            Some("345f:2132@00200000"),
        );
        let mut mini = matched_device("534d:2109@00110000", Some("0x110000534d2109"), None, None);
        mini.generation = Generation::MiniKvm;
        mini.video_node = Some(usb_node(0x534D, 0x2109, "USB Camera", "00110000"));
        let snapshot = RawSnapshot {
            matched: vec![go.clone(), mini],
            audio_keys: vec!["audio-uid".to_string()],
            collected_at: Instant::now(),
        };
        backend.update_discovery(&snapshot);
        assert!(backend.has_current_device());
        assert_eq!(backend.target_device_id(), Some("345f:2132@00200000"));
        assert_eq!(backend.device_unique_id(), "0x200000345f2132");
        assert!(backend.presence().has(Subsystem::Serial));
        assert!(backend.presence().has(Subsystem::Audio));
        assert_eq!(backend.devices().len(), 2);

        backend.select_device("534d:2109@00110000").unwrap();
        assert_eq!(backend.target_device_id(), Some("534d:2109@00110000"));
        assert_eq!(backend.device_unique_id(), "0x110000534d2109");
        assert_eq!(backend.generation(), Generation::MiniKvm);
        assert!(!backend.presence().has(Subsystem::Serial));

        // Device unplugged: presence empty but display keeps last target.
        backend.update_discovery(&RawSnapshot {
            matched: Vec::new(),
            audio_keys: Vec::new(),
            collected_at: Instant::now(),
        });
        assert!(backend.presence().is_empty());
        assert!(!backend.has_current_device());
        assert_eq!(backend.target_device_id(), Some("534d:2109@00110000"));
        assert_eq!(backend.generation(), Generation::MiniKvm);
    }

    #[test]
    fn backend_auto_switches_to_replacement_device_after_hardware_swap() {
        let mut mini = matched_device("534d:2109@03110000", Some("0x3110000534d2109"), None, None);
        mini.generation = Generation::MiniKvm;
        mini.profile = "mini-kvm".to_string();
        mini.video_chip = VideoChipKind::Ms2109;
        mini.video_node = Some(usb_node(0x534D, 0x2109, "USB Camera", "03110000"));

        let mut backend = PreviewBackend::new(test_source("0x3110000534d2109"));
        backend.update_discovery(&RawSnapshot {
            matched: vec![mini],
            audio_keys: Vec::new(),
            collected_at: Instant::now(),
        });
        assert_eq!(backend.target_device_id(), Some("534d:2109@03110000"));
        assert_eq!(backend.take_auto_selected_target(), None);

        // Hardware swapped: Mini-KVM unplugged, KVM-GO (MS2130S) attached.
        let go = matched_device(
            "345f:2132@03140000",
            Some("0x3140000345f2132"),
            Some("/dev/cu.usbmodem02615C0D11011"),
            Some("345f:2132@03140000"),
        );
        backend.update_discovery(&RawSnapshot {
            matched: vec![go],
            audio_keys: vec!["usb-audio".to_string()],
            collected_at: Instant::now(),
        });
        assert_eq!(
            backend.take_auto_selected_target().as_deref(),
            Some("345f:2132@03140000")
        );
        assert_eq!(backend.target_device_id(), Some("345f:2132@03140000"));
        assert_eq!(backend.device_unique_id(), "0x3140000345f2132");
        assert_eq!(backend.selection_reason(), "auto:345f:2132@03140000");
        assert_eq!(backend.generation(), Generation::KvmGoGen3);
        assert!(backend.has_current_device());
        assert!(backend.presence().has(Subsystem::Serial));
        assert!(backend.presence().has(Subsystem::Camera));
        assert!(backend.pending_source.is_none());
        // Flag is consumed once.
        assert_eq!(backend.take_auto_selected_target(), None);
    }

    #[test]
    fn stuck_serial_open_falls_back_to_video_and_backs_off() {
        let mut backend = PreviewBackend::new(test_source("0x200000345f2132"));
        let go = matched_device(
            "345f:2132@00200000",
            Some("0x200000345f2132"),
            Some("/dev/cu.usbmodem01"),
            Some("345f:2132@00200000"),
        );
        backend.update_discovery(&RawSnapshot {
            matched: vec![go],
            audio_keys: Vec::new(),
            collected_at: Instant::now(),
        });
        // Simulate a kernel serial open that never returns: the worker channel
        // stays empty past the timeout.
        let (_sender, receiver) = channel();
        backend.serial_open = Some(SerialOpenState::Pending {
            path: "/dev/cu.usbmodem01".to_string(),
            receiver,
            started: Instant::now() - SERIAL_OPEN_TIMEOUT - Duration::from_millis(1),
        });
        backend.poll_serial_open();
        assert!(backend.serial_fallback);
        assert!(!backend.presence().has(Subsystem::Serial));
        assert!(matches!(
            backend.serial_open,
            Some(SerialOpenState::Backoff { .. })
        ));
        assert!(!backend.serial_open_in_progress());
        // The degraded session opens successfully without a serial transport.
        assert!(backend.open_serial().is_ok());
        assert!(backend.serial_port.is_none());
    }

    #[test]
    fn serial_fallback_hides_flapping_serial_from_presence() {
        let mut backend = PreviewBackend::new(test_source("0x200000345f2132"));
        let go = matched_device(
            "345f:2132@00200000",
            Some("0x200000345f2132"),
            Some("/dev/cu.usbmodem01"),
            Some("345f:2132@00200000"),
        );
        backend.update_discovery(&RawSnapshot {
            matched: vec![go.clone()],
            audio_keys: Vec::new(),
            collected_at: Instant::now(),
        });
        assert!(backend.presence().has(Subsystem::Serial));
        // While the serial open is failing/retrying, presence must omit the
        // flapping serial node so the video session stays Ready.
        backend.serial_fallback = true;
        assert!(!backend.presence().has(Subsystem::Serial));
        assert!(backend.presence().has(Subsystem::Camera));
        assert!(backend.presence().has(Subsystem::Hid));
        assert!(can_video_fallback(&go));
    }

    #[test]
    fn backend_auto_switches_from_kvm_go_to_v3_and_updates_chip() {
        let go = matched_device(
            "345f:2132@03140000",
            Some("0x3140000345f2132"),
            Some("/dev/cu.usbmodem02615C0D11011"),
            Some("345f:2132@03140000"),
        );
        let mut backend = PreviewBackend::new(test_source("0x3140000345f2132"));
        backend.update_discovery(&RawSnapshot {
            matched: vec![go],
            audio_keys: Vec::new(),
            collected_at: Instant::now(),
        });
        assert_eq!(backend.generation(), Generation::KvmGoGen3);
        assert_eq!(backend.video_chip_kind(), VideoChipKind::Ms2130s);

        // Hardware swapped from KVM-GO Gen3 (MS2130S, 345f:2132) to the V3
        // board (MS2109S, 345f:2109) which advertises only portrait formats.
        let mut v3 = matched_device(
            "345f:2109@03110000",
            Some("0x3110000345f2109"),
            None,
            Some("345f:2109@03110000"),
        );
        v3.generation = Generation::V3;
        v3.profile = "v3".to_string();
        v3.video_profile = Some("ms2109s-video".to_string());
        v3.serial_profile = None;
        v3.serial_node = None;
        v3.serial_chip = None;
        v3.video_node = Some(usb_node(0x345F, 0x2109, "openterface", "03110000"));
        v3.video_chip = VideoChipKind::Ms2109s;
        backend.update_discovery(&RawSnapshot {
            matched: vec![v3],
            audio_keys: Vec::new(),
            collected_at: Instant::now(),
        });
        assert_eq!(
            backend.take_auto_selected_target().as_deref(),
            Some("345f:2109@03110000")
        );
        assert_eq!(backend.target_device_id(), Some("345f:2109@03110000"));
        assert_eq!(backend.device_unique_id(), "0x3110000345f2109");
        assert_eq!(backend.generation(), Generation::V3);
        assert_eq!(backend.video_chip_kind(), VideoChipKind::Ms2109s);
        assert_eq!(backend.chip_label(), Some("MS2109S"));
        assert!(backend.has_current_device());
        assert_eq!(backend.take_auto_selected_target(), None);
    }

    #[cfg(unix)]
    #[test]
    fn stale_serial_link_after_reenumeration_is_invalidated() {
        let mut backend = PreviewBackend::new(test_source("0x200000345f2132"));
        let go = matched_device(
            "345f:2132@00200000",
            Some("0x200000345f2132"),
            Some("/dev/cu.usbmodem01"),
            Some("345f:2132@00200000"),
        );
        backend.update_discovery(&RawSnapshot {
            matched: vec![go],
            audio_keys: Vec::new(),
            collected_at: Instant::now(),
        });
        // Simulate an already-open serial handle whose device node was
        // re-enumerated (rdev changed under the same path, or node missing).
        #[cfg(unix)]
        {
            backend.serial_port = Some("/dev/cu.openterface-missing".to_string());
            backend.serial_node_id = Some(9 << 24 | 15);
            assert!(backend.serial_link_stale("/dev/cu.openterface-missing"));
            backend.maintain_serial_link();
            assert!(backend.serial_port.is_none());
            assert!(backend.serial_node_id.is_none());
            assert!(backend.serial_fallback);
            assert!(!backend.presence().has(Subsystem::Serial));
            assert!(backend.presence().has(Subsystem::Camera));

            // Re-enumeration keeps the path but allocates a new minor.
            let path = "/dev/null";
            backend.serial_port = Some(path.to_string());
            backend.serial_node_id = serial_node_identity(path).map(|id| id ^ 1);
            assert!(backend.serial_link_stale(path));
            backend.maintain_serial_link();
            assert!(backend.serial_port.is_none());

            // A matching identity is healthy and must stay untouched.
            backend.serial_port = Some(path.to_string());
            backend.serial_node_id = serial_node_identity(path);
            backend.serial_fallback = false;
            assert!(!backend.serial_link_stale(path));
            backend.maintain_serial_link();
            assert_eq!(backend.serial_port.as_deref(), Some(path));
            assert!(!backend.serial_fallback);
        }
    }

    #[test]
    fn audio_fade_in_only_runs_once() {
        let mut backend = PreviewBackend::new(test_source("cam"));
        let t0 = Instant::now();
        backend.audio_ever_started = true;
        backend.schedule_audio_fade_in(t0);
        assert!(!backend.take_due_audio_unmute(t0 + Duration::from_millis(500)));
        backend.reset_audio_fade_in();
        backend.audio_ever_started = false;
        // No audio handle yet: nothing scheduled.
        backend.schedule_audio_fade_in(t0);
        assert!(!backend.take_due_audio_unmute(t0 + Duration::from_millis(500)));
    }
}
