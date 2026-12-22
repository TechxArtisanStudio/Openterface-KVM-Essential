//! Video-bridge chip HID session.
//!
//! Wraps `op_hid_device_session_*` + `op_video_chip_controller_*`:
//!
//! - opens the vendor-defined HID interface and detects the chip
//!   (MS2109 / MS2109S / MS2130S) with its register map
//! - exposes counted register reads/writes with a consecutive-failure
//!   threshold: after `max_consecutive_failures` failed HID transactions the
//!   session degrades and stops issuing new requests until reset/reopen
//! - runs the startup synchronization sequence: read GPIO0 (hardware switch)
//!   then read SPDIFOUT and write the same value back so the capture chip
//!   outputs valid video. Failures keep the observed state and never force
//!   the switch to host
//! - decodes the 4-byte firmware version (`major.minor.patch.build`)
//! - polls the video input status through Core's `op_video_status_poller_*`
//!   (HDMI bit, resolution, FPS, pixel clock with chip normalization)

use openterface_kvm_essential_core::{
    ChipRegisters, CoreError, DeviceInfo, HidSession, Status, VideoChipController, VideoChipKind,
    VideoInputStatus, VideoStatusPoller,
};
use thiserror::Error;

/// Firmware versions below this use bit `0x10` (clear `0xEF`) for the
/// SPDIFOUT USB role switch; newer firmware uses bit `0x01` (clear `0xFE`).
pub const LEGACY_USB_SWITCH_THRESHOLD: u32 = 24_081_309;

/// Default consecutive HID failure threshold before a session degrades.
pub const DEFAULT_MAX_CONSECUTIVE_FAILURES: u32 = 3;

/// Chip session failure.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ChipError {
    /// HID session/handle failure that is not a plain Core status.
    #[error("HID session error: {0}")]
    Hid(String),
    /// The chip could not be detected (unknown VID/PID and no chip hint).
    #[error("unsupported video chip")]
    UnsupportedChip,
    /// The session degraded after too many consecutive HID failures.
    #[error("HID link degraded after {0} consecutive failures")]
    Degraded(u32),
    /// Underlying Core status.
    #[error("chip operation failed: {0}")]
    Status(Status),
}

impl From<CoreError> for ChipError {
    fn from(error: CoreError) -> Self {
        match error {
            CoreError::Status(status) => ChipError::Status(status),
            CoreError::InvalidArgument(message) => ChipError::Hid(message),
            CoreError::Ffi(message) => ChipError::Hid(format!("ffi: {message}")),
        }
    }
}

/// Degradation options for [`ChipSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChipOptions {
    /// Consecutive failed register transactions before the session degrades.
    /// `0` disables degradation.
    pub max_consecutive_failures: u32,
}

impl Default for ChipOptions {
    fn default() -> Self {
        Self {
            max_consecutive_failures: DEFAULT_MAX_CONSECUTIVE_FAILURES,
        }
    }
}

/// Decoded 4-byte chip firmware version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FirmwareVersion {
    /// Numeric code, e.g. `25052210` for `25.05.22.10`.
    pub code: u32,
    pub parts: [u8; 4],
}

impl FirmwareVersion {
    /// Combine four version bytes with Core's weighting
    /// (`part0*1_000_000 + part1*10_000 + part2*100 + part3`).
    pub fn from_parts(parts: [u8; 4]) -> Self {
        let code = u32::from(parts[0]) * 1_000_000
            + u32::from(parts[1]) * 10_000
            + u32::from(parts[2]) * 100
            + u32::from(parts[3]);
        Self { code, parts }
    }

    /// `"25.05.22.10"` style label.
    pub fn label(&self) -> String {
        format!(
            "{:02}.{:02}.{:02}.{:02}",
            self.parts[0], self.parts[1], self.parts[2], self.parts[3]
        )
    }

    /// `"25052210"` style label (legacy compare form).
    pub fn numeric_label(&self) -> String {
        format!(
            "{:02}{:02}{:02}{:02}",
            self.parts[0], self.parts[1], self.parts[2], self.parts[3]
        )
    }

    /// True for firmware older than `24081309` (bit `0x10` switch layout).
    pub fn uses_legacy_switch_bit(&self) -> bool {
        self.code < LEGACY_USB_SWITCH_THRESHOLD
    }

    /// SPDIFOUT bit enabling target mode for this firmware.
    pub fn switch_bit(&self) -> u8 {
        if self.uses_legacy_switch_bit() {
            0x10
        } else {
            0x01
        }
    }

    /// SPDIFOUT clear mask for host mode for this firmware.
    pub fn switch_clear_mask(&self) -> u8 {
        !self.switch_bit()
    }
}

/// Result of the startup synchronization sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StartupState {
    /// GPIO0 bit0 (hardware switch): `true` = target, `None` when the chip
    /// has no GPIO0 register (MS2109S) or the read failed.
    pub gpio0_target: Option<bool>,
    /// SPDIFOUT role bit observed at startup: `true` = target, `None` when
    /// unavailable or unreadable. The previous value is kept on failure.
    pub spdifout_target: Option<bool>,
    /// Raw SPDIFOUT register value written back unchanged.
    pub spdifout_value: Option<u8>,
    /// True when the SPDIFOUT register was read and written back.
    pub spdifout_synced: bool,
}

/// Active HID chip session bound to one video bridge.
pub struct ChipSession {
    // Drop order matters: the poller borrows the controller and the
    // controller borrows the HID session; declare dependents first.
    poller: VideoStatusPoller,
    controller: VideoChipController,
    hid: HidSession,
    device: DeviceInfo,
    chip: VideoChipKind,
    registers: ChipRegisters,
    options: ChipOptions,
    consecutive_failures: u32,
    degraded: bool,
    firmware: Option<FirmwareVersion>,
    startup: StartupState,
    last_input_status: Option<VideoInputStatus>,
}

impl std::fmt::Debug for ChipSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChipSession")
            .field("chip", &self.chip)
            .field("device_id", &self.device.device_id())
            .field("profile_id", &self.device.profile_id())
            .field("hid_path", &self.device.hid_path())
            .field("firmware", &self.firmware)
            .field("consecutive_failures", &self.consecutive_failures)
            .field("degraded", &self.degraded)
            .field("startup", &self.startup)
            .finish()
    }
}

impl ChipSession {
    /// Open the HID interface described by `device`, detect the chip and
    /// load its register map. `device` should be the whole-device
    /// `DeviceInfo` (see `MatchedDevice::control_device_info`) so the session
    /// carries the full capability/protocol flags used by USB-mode switching.
    pub fn open(device: &DeviceInfo) -> Result<Self, ChipError> {
        Self::open_with_options(device, ChipOptions::default())
    }

    /// Same as [`ChipSession::open`] with explicit degradation options.
    pub fn open_with_options(device: &DeviceInfo, options: ChipOptions) -> Result<Self, ChipError> {
        let hid = HidSession::create(device)?;
        if let Err(error) = hid.open() {
            return Err(ChipError::from(error));
        }
        let controller = VideoChipController::create(&hid)?;
        let chip = match controller.detect() {
            Ok(kind) => kind,
            Err(CoreError::Status(Status::NotSupported)) => VideoChipKind::Unknown,
            Err(error) => return Err(ChipError::from(error)),
        };
        if chip == VideoChipKind::Unknown {
            let _ = hid.close();
            return Err(ChipError::UnsupportedChip);
        }
        let registers = controller.register_set()?;
        let poller = VideoStatusPoller::create(&controller)?;
        let mut session = Self {
            poller,
            controller,
            hid,
            device: device.clone(),
            chip,
            registers,
            options,
            consecutive_failures: 0,
            degraded: false,
            firmware: None,
            startup: StartupState::default(),
            last_input_status: None,
        };
        session.firmware = session.read_firmware_version_raw();
        Ok(session)
    }

    /// Open the HID session and immediately run [`ChipSession::initialize`].
    pub fn open_initialized(device: &DeviceInfo) -> Result<Self, ChipError> {
        let mut session = Self::open(device)?;
        session.initialize();
        Ok(session)
    }

    pub fn chip(&self) -> VideoChipKind {
        self.chip
    }

    pub fn device(&self) -> &DeviceInfo {
        &self.device
    }

    pub fn registers(&self) -> ChipRegisters {
        self.registers
    }

    pub fn options(&self) -> ChipOptions {
        self.options
    }

    pub fn is_open(&self) -> bool {
        self.hid.is_open()
    }

    /// Underlying HID session (kept alive for the controller).
    pub fn hid(&self) -> &HidSession {
        &self.hid
    }

    /// Underlying chip controller.
    pub fn controller(&self) -> &VideoChipController {
        &self.controller
    }

    /// Firmware version read once at open; `None` when the chip has no
    /// readable firmware registers or all reads failed.
    pub fn firmware(&self) -> Option<FirmwareVersion> {
        self.firmware
    }

    /// Result of the last [`ChipSession::initialize`] call.
    pub fn startup_state(&self) -> StartupState {
        self.startup
    }

    pub fn consecutive_failures(&self) -> u32 {
        self.consecutive_failures
    }

    pub fn is_degraded(&self) -> bool {
        self.degraded
    }

    /// Last video input status observed by [`ChipSession::poll_input_status`].
    pub fn last_input_status(&self) -> Option<VideoInputStatus> {
        self.last_input_status
    }

    /// SPDIFOUT bit for this chip's firmware (defaults to the modern bit
    /// when firmware is unavailable, matching Core's USB-mode provider).
    pub fn usb_switch_bit(&self) -> u8 {
        self.firmware
            .map(|firmware| firmware.switch_bit())
            .unwrap_or(0x01)
    }

    pub fn close(&self) -> Result<(), ChipError> {
        self.hid.close().map_err(ChipError::from)
    }

    /// Clear the failure counter and leave the degraded state.
    ///
    /// Callers should only do this after confirming the link recovered
    /// (e.g. after a hot-plug reconnect created a fresh session).
    pub fn reset_degradation(&mut self) {
        self.consecutive_failures = 0;
        self.degraded = false;
    }

    fn record_success(&mut self) {
        self.consecutive_failures = 0;
    }

    fn record_failure(&mut self) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.options.max_consecutive_failures > 0
            && self.consecutive_failures >= self.options.max_consecutive_failures
        {
            self.degraded = true;
        }
    }

    fn ensure_available(&self) -> Result<(), ChipError> {
        if self.degraded {
            return Err(ChipError::Degraded(self.consecutive_failures));
        }
        if !self.hid.is_open() {
            return Err(ChipError::Status(Status::Uninitialized));
        }
        Ok(())
    }

    fn read_firmware_version_raw(&self) -> Option<FirmwareVersion> {
        let addresses = self.registers.firmware_version();
        if addresses.contains(&0) {
            return None;
        }
        let mut parts = [0u8; 4];
        for (slot, address) in parts.iter_mut().zip(addresses.iter()) {
            *slot = self.controller.read_register(*address).ok()?;
        }
        Some(FirmwareVersion::from_parts(parts))
    }

    /// Read one chip register, counting HID failures toward degradation.
    pub fn read_register(&mut self, address: u16) -> Result<u8, ChipError> {
        self.ensure_available()?;
        match self.controller.read_register(address) {
            Ok(value) => {
                self.record_success();
                Ok(value)
            }
            Err(error) => {
                self.record_failure();
                Err(ChipError::from(error))
            }
        }
    }

    /// Write one chip register, counting HID failures toward degradation.
    pub fn write_register(&mut self, address: u16, value: u8) -> Result<(), ChipError> {
        self.ensure_available()?;
        match self.controller.write_register(address, value) {
            Ok(()) => {
                self.record_success();
                Ok(())
            }
            Err(error) => {
                self.record_failure();
                Err(ChipError::from(error))
            }
        }
    }

    /// Read GPIO0 bit0 (hardware switch state). `None` when the chip has no
    /// GPIO0 register.
    pub fn read_gpio0(&mut self) -> Option<bool> {
        let address = self.registers.gpio0();
        if address == 0 {
            return None;
        }
        let value = self.read_register(address).ok()?;
        Some(value & 0x01 != 0)
    }

    /// Read the SPDIFOUT role bit using the firmware-appropriate bit layout.
    pub fn read_spdifout_target(&mut self) -> Option<bool> {
        let address = self.registers.spdifout();
        if address == 0 {
            return None;
        }
        let value = self.read_register(address).ok()?;
        Some(value & self.usb_switch_bit() != 0)
    }

    /// Run the startup synchronization sequence:
    ///
    /// 1. read GPIO0 (hardware switch state) when the chip exposes it;
    /// 2. read SPDIFOUT and write the same value back so the capture chip
    ///    starts producing valid video frames.
    ///
    /// Any failure keeps the observed state and never forces the switch to
    /// host. When the chip has no GPIO0/SPDIFOUT registers (MS2109S) both
    /// fields stay `None`. Returns the cached result, also available through
    /// [`ChipSession::startup_state`].
    pub fn initialize(&mut self) -> StartupState {
        let mut state = StartupState::default();
        if self.degraded {
            self.startup = state;
            return state;
        }
        state.gpio0_target = self.read_gpio0();

        let spdif_address = self.registers.spdifout();
        if spdif_address != 0 && !self.degraded {
            if let Ok(value) = self.read_register(spdif_address) {
                state.spdifout_value = Some(value);
                state.spdifout_target = Some(value & self.usb_switch_bit() != 0);
                if self.write_register(spdif_address, value).is_ok() {
                    state.spdifout_synced = true;
                }
            }
        }
        self.startup = state;
        state
    }

    /// Poll HDMI/resolution/FPS/pixel clock through Core's video status
    /// poller. HDMI disconnected is a valid state (all-zero status) and not
    /// counted as a failure.
    ///
    /// Core falls back to the cached status when a live read fails, so a
    /// stale connected status may be returned while the link is failing;
    /// [`ChipSession::read_register`] / `write_register` remain the
    /// authoritative degradation signal.
    pub fn poll_input_status(&mut self) -> Result<VideoInputStatus, ChipError> {
        self.ensure_available()?;
        match self.poller.poll() {
            Ok(status) => {
                self.record_success();
                self.last_input_status = Some(status);
                Ok(status)
            }
            Err(CoreError::Status(Status::NotSupported)) => {
                // Core returns NOT_SUPPORTED when there is no cached
                // connected status and no live reading: treat as "no signal".
                let status = VideoInputStatus::default();
                self.last_input_status = Some(status);
                Ok(status)
            }
            Err(error) => {
                self.record_failure();
                Err(ChipError::from(error))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_firmware_versions_and_switch_bits() {
        let modern = FirmwareVersion::from_parts([25, 5, 22, 10]);
        assert_eq!(modern.code, 25_052_210);
        assert_eq!(modern.label(), "25.05.22.10");
        assert_eq!(modern.numeric_label(), "25052210");
        assert!(!modern.uses_legacy_switch_bit());
        assert_eq!(modern.switch_bit(), 0x01);
        assert_eq!(modern.switch_clear_mask(), 0xFE);

        let legacy = FirmwareVersion::from_parts([23, 8, 13, 9]);
        assert_eq!(legacy.code, 23_081_309);
        assert!(legacy.uses_legacy_switch_bit());
        assert_eq!(legacy.switch_bit(), 0x10);
        assert_eq!(legacy.switch_clear_mask(), 0xEF);

        let threshold = FirmwareVersion::from_parts([24, 8, 13, 9]);
        assert_eq!(threshold.code, LEGACY_USB_SWITCH_THRESHOLD);
        assert!(!threshold.uses_legacy_switch_bit());
        assert_eq!(threshold.switch_bit(), 0x01);

        assert_eq!(
            FirmwareVersion::from_parts([1, 2, 3, 4]).label(),
            "01.02.03.04"
        );
        assert_eq!(FirmwareVersion::from_parts([1, 2, 3, 4]).code, 1_020_304);
    }

    #[test]
    fn startup_state_defaults_to_unknown_and_no_sync() {
        let state = StartupState::default();
        assert_eq!(state.gpio0_target, None);
        assert_eq!(state.spdifout_target, None);
        assert_eq!(state.spdifout_value, None);
        assert!(!state.spdifout_synced);
    }
}
