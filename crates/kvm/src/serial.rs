//! Serial transport session for the KVM control link.
//!
//! Phase 1 macOS/CH9329/CH32V208 implementation:
//! - chip identification from USB VID/PID (`SerialChipKind::from_vid_pid`)
//! - CH9329 baudrate probing (`9600`/`115200`) and command-based switching
//!   (`SET_PARA_CFG` + `CMD_RESET` + reopen)
//! - CH32V208 fixed-baudrate open (115200)
//! - incremental receive parsing through [`StreamParser`] (garbage tolerant,
//!   partial and sticky frames)
//! - `GET_INFO`, `GET_PARA_CFG` and `0x17` USB-switch commands
//! - open error mapping (not found / busy-permission / timeout / IO)

use std::time::Duration;

use openterface_kvm_essential_core::protocol::{
    build_usb_switch_packet, parse_get_info_response, parse_usb_switch_response,
    usb_switch_request, CAP_MOUSE_EXT,
};
use openterface_kvm_essential_core::stream::{Frame, StreamParser};
use openterface_kvm_essential_core::{
    CoreError, DeviceInfo, SerialChipKind, SerialTransport, Status, UsbMode,
};
use openterface_kvm_essential_input::KeyboardState;
use thiserror::Error;

/// CH9329 `GET_INFO` request (`0x01`).
pub const CMD_GET_INFO: [u8; 6] = [0x57, 0xAB, 0x00, 0x01, 0x00, 0x03];
/// CH9329 `GET_PARA_CFG` request (`0x08`).
pub const CMD_GET_PARA_CFG: [u8; 6] = [0x57, 0xAB, 0x00, 0x08, 0x00, 0x0A];
/// CH9329 `CMD_RESET` request (`0x0F`).
pub const CMD_RESET: [u8; 6] = [0x57, 0xAB, 0x00, 0x0F, 0x00, 0x11];

const RESP_GET_INFO: u8 = 0x81;
const RESP_GET_PARA_CFG: u8 = 0x88;
const RESP_SET_PARA_CFG: u8 = 0x89;
const RESP_USB_SWITCH: u8 = 0x97;
/// CH9329 `CMD_RESET` acknowledgement (`0x0F | 0x80`).
pub const RESP_RESET: u8 = 0x8F;

const BAUDRATE_LOW: u32 = 9600;
const BAUDRATE_HIGH: u32 = 115200;
/// CH9329 low-speed UART rate (factory default).
pub const CH9329_BAUDRATE_LOW: u32 = BAUDRATE_LOW;
/// CH9329 high-speed UART rate.
pub const CH9329_BAUDRATE_HIGH: u32 = BAUDRATE_HIGH;
/// Preferred CH9329 operating rate: 9600 saturates under continuous mouse
/// traffic (each report is 13-14 bytes), while 115200 has ample headroom.
pub const CH9329_PREFERRED_BAUDRATE: u32 = CH9329_BAUDRATE_HIGH;
/// CH32V208 CH9329-compatible link baudrate (fixed).
pub const CH32V208_BAUDRATE: u32 = BAUDRATE_HIGH;
/// CH9329 keyboard+mouse operating mode used by `SET_PARA_CFG`.
const CH9329_OPERATING_MODE: u8 = 0x02;
/// Some firmware reports mode with bit 7 set (e.g. 0x82); compare low bits.
const CH9329_MODE_MASK: u8 = 0x7F;

const USB_SWITCH_RESPONSE_SIZE: usize = 7;
const SET_PARA_CFG_FLASH_DELAY: Duration = Duration::from_millis(50);
/// Let the 6-byte `CMD_RESET` frame leave the UART before closing the port.
const RESET_TX_SETTLE_DELAY: Duration = Duration::from_millis(20);
/// Time for the CH9329 to reboot after a standalone `CMD_RESET`.
const RESET_SETTLE_DELAY: Duration = Duration::from_millis(150);
/// `GET_INFO` verification poll attempts after a standalone reset.
const RESET_VERIFY_ATTEMPTS: usize = 4;
const RESET_VERIFY_DELAY: Duration = Duration::from_millis(150);
/// Close/reopen settle delay used by [`SerialSession::restart_port`]
/// (matches Qt `SerialPortManager::restartPortInternalAsync`).
const RESTART_PORT_DELAY: Duration = Duration::from_millis(500);
const SET_PARA_ATTEMPTS: usize = 2;
const REOPEN_ATTEMPTS: usize = 10;
const REOPEN_RETRY_DELAY: Duration = Duration::from_millis(80);
const RESTORE_ATTEMPTS: usize = 4;

const SET_PARA_CFG_PREFIX_9600: [u8; 12] = [
    0x57, 0xAB, 0x00, 0x09, 0x32, 0x00, 0x80, 0x00, 0x00, 0x00, 0x25, 0x80,
];
const SET_PARA_CFG_PREFIX_115200: [u8; 12] = [
    0x57, 0xAB, 0x00, 0x09, 0x32, 0x00, 0x80, 0x00, 0x00, 0x01, 0xC2, 0x00,
];
/// Remaining 43 payload bytes after the 12-byte prefix (payload total 50).
const SET_PARA_CFG_MID: [u8; 43] = [
    0x08, 0x00, 0x00, 0x03, 0x86, 0x1A, 0x29, 0xE1, 0x00, 0x00, 0x00, 0x01, 0x00, 0x0D, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, // 21 bytes
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 32
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // 43
];

/// Errors surfaced by [`SerialSession`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum SerialError {
    #[error("serial port not found")]
    NotFound,
    #[error("serial port busy or permission denied")]
    AccessDenied,
    #[error("serial response timed out")]
    Timeout,
    #[error("serial I/O error: {0}")]
    Io(String),
    #[error("unsupported operation: {0}")]
    Unsupported(String),
    #[error("serial protocol error: {0}")]
    Protocol(String),
    #[error("serial session is not open")]
    NotOpen,
}

impl SerialError {
    /// Map a Core status to a session error.
    pub fn from_status(status: Status) -> Self {
        match status {
            Status::NotFound => SerialError::NotFound,
            Status::Busy => SerialError::AccessDenied,
            Status::Timeout => SerialError::Timeout,
            Status::NotSupported => SerialError::Unsupported("not supported".into()),
            Status::Io => SerialError::Io("io error".into()),
            Status::Uninitialized => SerialError::NotOpen,
            Status::InvalidArgument => SerialError::Protocol("invalid argument".into()),
            Status::Ok => SerialError::Io("unexpected ok status".into()),
            Status::Unknown(code) => SerialError::Io(format!("unknown status {code}")),
        }
    }
}

impl From<CoreError> for SerialError {
    fn from(error: CoreError) -> Self {
        match error {
            CoreError::Status(status) => SerialError::from_status(status),
            CoreError::InvalidArgument(message) => SerialError::Protocol(message),
            CoreError::Ffi(message) => SerialError::Io(format!("ffi: {message}")),
        }
    }
}

/// Decoded `GET_INFO` (`0x81`) payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChipInfo {
    /// Hardware selector / board version (`data[0]`: 1 KVM-GO, 2 MiniKVM,
    /// 3 KeyMod; chip version on stock CH9329).
    pub version: u8,
    /// Target USB port is enumerated/connected.
    pub target_connected: bool,
    /// Lock LED bitmap (bit0 Num, bit1 Caps, bit2 Scroll).
    pub indicators: u8,
    /// Firmware version byte (`data[3]`; 0 on legacy firmware / stock CH9329).
    pub firmware_version: u8,
    /// Capability bitmap (`data[4]`; 0 on legacy firmware / stock CH9329).
    pub capabilities: u8,
}

impl ChipInfo {
    /// True when the firmware advertises the mouse extension (Button 4/5 and
    /// AC Pan), so extended mouse frames should be used.
    pub fn has_mouse_ext(&self) -> bool {
        self.capabilities & CAP_MOUSE_EXT != 0
    }
}

/// Decoded `GET_PARA_CFG` (`0x88`) payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParamConfig {
    /// Operating mode byte.
    pub mode: u8,
    /// Configured baudrate (big-endian on the wire).
    pub baudrate: u32,
}

/// Active serial control session bound to one device.
#[derive(Debug)]
pub struct SerialSession {
    device: DeviceInfo,
    chip: SerialChipKind,
    baudrate: u32,
    transport: Option<SerialTransport>,
    parser: StreamParser,
    info: Option<ChipInfo>,
}

impl SerialSession {
    /// Open a serial session for `device`, identifying the chip by VID/PID.
    ///
    /// - CH32V208: opens at the fixed 115200 baudrate (platform open performs
    ///   the firmware probe/reset recovery).
    /// - CH9329: probes 9600/115200, verifies the reported mode/baudrate, and
    ///   configures the preferred 115200 baudrate when needed.
    /// - Unknown serial chips: probes 9600/115200 without reconfiguration.
    pub fn open(device: &DeviceInfo) -> Result<Self, SerialError> {
        Self::open_with_ch9329_preference(device, CH9329_PREFERRED_BAUDRATE)
    }

    /// Like [`SerialSession::open`], but lets the caller choose the CH9329
    /// operating baudrate (9600 or 115200). Invalid values fall back to
    /// [`CH9329_PREFERRED_BAUDRATE`]; CH32V208 ignores the preference.
    pub fn open_with_ch9329_preference(
        device: &DeviceInfo,
        preferred_baudrate: u32,
    ) -> Result<Self, SerialError> {
        let chip = SerialChipKind::from_vid_pid(device.vendor_id(), device.product_id());
        match chip {
            SerialChipKind::Ch32v208 => Self::open_ch32v208(device),
            SerialChipKind::Ch9329 | SerialChipKind::Unknown => {
                Self::open_ch9329(device, chip, preferred_baudrate)
            }
        }
    }

    fn open_ch32v208(device: &DeviceInfo) -> Result<Self, SerialError> {
        let chip = SerialChipKind::Ch32v208;
        let mut open_device = device.clone();
        open_device.set_default_baudrate(CH32V208_BAUDRATE);
        let mut transport = SerialTransport::init_serial(&open_device)?;
        transport.open()?;
        let mut session = Self {
            device: open_device,
            chip,
            baudrate: CH32V208_BAUDRATE,
            transport: Some(transport),
            parser: StreamParser::new(),
            info: None,
        };
        let info = session.get_info()?;
        session.info = Some(info);
        Ok(session)
    }

    fn open_ch9329(
        device: &DeviceInfo,
        chip: SerialChipKind,
        preferred_baudrate: u32,
    ) -> Result<Self, SerialError> {
        let candidates = ch9329_probe_candidates(device);
        let mut last_error: Option<SerialError> = None;
        for baudrate in candidates {
            let transport = match Self::open_transport(device, baudrate) {
                Ok(transport) => transport,
                Err(error) => {
                    // Busy/permission/not-found cannot be fixed by another baudrate.
                    if is_port_level_error(&error) {
                        return Err(error);
                    }
                    last_error = Some(error);
                    continue;
                }
            };
            let mut session = Self {
                device: with_baudrate(device, baudrate),
                chip,
                baudrate,
                transport: Some(transport),
                parser: StreamParser::new(),
                info: None,
            };
            match session.query_para_config() {
                Ok(config) => {
                    // Confirm the link with GET_INFO before accepting this rate.
                    match session.get_info() {
                        Ok(info) => {
                            session.info = Some(info);
                            if chip == SerialChipKind::Ch9329 {
                                if let Err(error) =
                                    session.apply_ch9329_config(config, preferred_baudrate)
                                {
                                    // If the session could not be restored after a failed
                                    // reconfiguration, surface the error; otherwise keep
                                    // running at the responsive rate.
                                    if !session.is_open() {
                                        last_error = Some(error);
                                        continue;
                                    }
                                }
                            }
                            return Ok(session);
                        }
                        Err(error) => {
                            last_error = Some(error);
                        }
                    }
                }
                Err(error) if is_probe_retryable(&error) => {
                    last_error = Some(error);
                }
                Err(error) => return Err(error),
            }
            // Dropping `session` closes the transport before trying the next rate.
        }
        Err(last_error.unwrap_or(SerialError::Timeout))
    }

    fn open_transport(device: &DeviceInfo, baudrate: u32) -> Result<SerialTransport, SerialError> {
        let candidate_device = with_baudrate(device, baudrate);
        let mut transport =
            SerialTransport::init_serial(&candidate_device).map_err(SerialError::from)?;
        transport.open().map_err(SerialError::from)?;
        Ok(transport)
    }

    /// Open a fresh transport at `baudrate` and verify both `GET_PARA_CFG`
    /// and `GET_INFO` replies.
    fn probe_at(
        device: &DeviceInfo,
        chip: SerialChipKind,
        baudrate: u32,
    ) -> Result<(Self, ParamConfig), SerialError> {
        let transport = Self::open_transport(device, baudrate)?;
        let mut session = Self {
            device: with_baudrate(device, baudrate),
            chip,
            baudrate,
            transport: Some(transport),
            parser: StreamParser::new(),
            info: None,
        };
        let config = session.query_para_config()?;
        let info = session.get_info()?;
        session.info = Some(info);
        Ok((session, config))
    }

    /// Configure CH9329 to the requested baudrate and keyboard+mouse mode
    /// when the device is on another rate or reports a non-standard mode byte.
    /// Failure keeps the original working session alive when possible.
    fn apply_ch9329_config(
        &mut self,
        config: ParamConfig,
        preferred_baudrate: u32,
    ) -> Result<(), SerialError> {
        let target = if preferred_baudrate == BAUDRATE_LOW || preferred_baudrate == BAUDRATE_HIGH {
            preferred_baudrate
        } else {
            CH9329_PREFERRED_BAUDRATE
        };
        let baud_ok = self.baudrate == target && config.baudrate == target;
        let mode_ok = (config.mode & CH9329_MODE_MASK) == CH9329_OPERATING_MODE;
        if baud_ok && mode_ok {
            return Ok(());
        }
        self.reconfigure_baudrate(target, CH9329_OPERATING_MODE)
    }

    /// Apply `SET_PARA_CFG` + flash delay + `CMD_RESET`, then reopen at the
    /// requested rate and verify the reported configuration. If the new rate
    /// cannot be verified, restore the previous working rate when possible.
    fn reconfigure_baudrate(&mut self, target: u32, mode: u8) -> Result<(), SerialError> {
        if !self.is_open() {
            return Err(SerialError::NotOpen);
        }
        let previous_baudrate = self.baudrate;
        let previous_device = self.device.clone();

        let config = build_set_para_cfg(target, mode)?;
        let mut config_error: Option<SerialError> = None;
        let mut applied = false;
        for attempt in 0..SET_PARA_ATTEMPTS {
            if attempt > 0 {
                self.parser = StreamParser::new();
                std::thread::sleep(Duration::from_millis(20));
            }
            if let Err(error) = self.write(&config) {
                config_error = Some(error);
                continue;
            }
            match self.wait_for_cmd(RESP_SET_PARA_CFG) {
                Ok(Some(reply)) => match check_command_status(&reply) {
                    Ok(()) => {
                        applied = true;
                        break;
                    }
                    Err(error) => config_error = Some(error),
                },
                Ok(None) => config_error = Some(SerialError::Timeout),
                Err(error) => config_error = Some(error),
            }
        }
        if !applied {
            // Nothing was reset; the existing link is still usable at the old rate.
            return Err(config_error.unwrap_or(SerialError::Timeout));
        }

        // Let the chip finish its flash write before asking it to reset.
        std::thread::sleep(SET_PARA_CFG_FLASH_DELAY);
        self.write(&CMD_RESET)?;
        // The reset reply may be cut off by the reboot itself; the reopen probe
        // below is the authoritative confirmation.
        std::thread::sleep(RESET_TX_SETTLE_DELAY);
        self.close_transport_only();

        let mut target_error: Option<SerialError> = None;
        for attempt in 0..REOPEN_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(REOPEN_RETRY_DELAY);
            }
            match Self::probe_at(&previous_device, self.chip, target) {
                Ok((session, config))
                    if config.baudrate == target && (config.mode & CH9329_MODE_MASK) == mode =>
                {
                    *self = session;
                    return Ok(());
                }
                Ok((_session, config)) => {
                    target_error = Some(SerialError::Protocol(format!(
                        "device reports baudrate {} mode 0x{:02x} after switching to {target} mode 0x{mode:02x}",
                        config.baudrate, config.mode
                    )));
                }
                Err(error) => target_error = Some(error),
            }
        }

        // New configuration did not come up; try to recover the previous link.
        for attempt in 0..RESTORE_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(REOPEN_RETRY_DELAY);
            }
            if let Ok((session, _config)) =
                Self::probe_at(&previous_device, self.chip, previous_baudrate)
            {
                *self = session;
                return Err(target_error.unwrap_or(SerialError::Timeout));
            }
        }
        self.close_transport_only();
        Err(target_error.unwrap_or(SerialError::Timeout))
    }

    fn close_transport_only(&mut self) {
        if let Some(mut transport) = self.transport.take() {
            let _ = transport.close();
        }
        self.parser = StreamParser::new();
    }

    pub fn chip(&self) -> SerialChipKind {
        self.chip
    }

    pub fn baudrate(&self) -> u32 {
        self.baudrate
    }

    pub fn info(&self) -> Option<ChipInfo> {
        self.info
    }

    pub fn device(&self) -> &DeviceInfo {
        &self.device
    }

    /// Borrow the underlying serial transport (bound into Core USB-mode
    /// endpoints by [`crate::usb_mode::UsbModeController`]).
    pub fn transport(&self) -> Option<&SerialTransport> {
        self.transport.as_ref()
    }

    pub fn is_open(&self) -> bool {
        self.transport
            .as_ref()
            .is_some_and(SerialTransport::is_open)
    }

    /// Close the underlying transport. Safe to call when already closed.
    pub fn close(&mut self) -> Result<(), SerialError> {
        if let Some(mut transport) = self.transport.take() {
            transport.close()?;
        }
        self.parser = StreamParser::new();
        Ok(())
    }

    /// Write raw bytes to the serial transport (used for complete packets).
    pub fn write(&mut self, data: &[u8]) -> Result<(), SerialError> {
        let transport = self.transport.as_mut().ok_or(SerialError::NotOpen)?;
        transport.write(data).map_err(SerialError::from)
    }

    /// Send one complete CH9329 packet verbatim without re-appending a checksum.
    ///
    /// Rejects packets whose header, declared length or checksum is invalid so
    /// a checksum is never applied twice.
    pub fn send_packet(&mut self, packet: &[u8]) -> Result<(), SerialError> {
        if packet.len() < 6 || packet[0] != 0x57 || packet[1] != 0xAB {
            return Err(SerialError::Protocol("not a CH9329 packet".into()));
        }
        let declared = 5 + usize::from(packet[4]) + 1;
        if packet.len() != declared {
            return Err(SerialError::Protocol(format!(
                "packet length {} does not match declared {}",
                packet.len(),
                declared
            )));
        }
        let calculated = ch9329_checksum(&packet[..packet.len() - 1]);
        if calculated != packet[packet.len() - 1] {
            return Err(SerialError::Protocol(format!(
                "checksum mismatch: expected 0x{calculated:02x}"
            )));
        }
        self.write(packet)
    }

    /// Send the current keyboard state as a complete golden packet.
    pub fn send_keyboard_state(
        &mut self,
        keyboard: &KeyboardState,
        flags: u8,
    ) -> Result<(), SerialError> {
        let packet = keyboard.packet(flags)?;
        self.send_packet(&packet)
    }

    /// Read the next framed packet, waiting up to the backend read timeout.
    pub fn read_frame(&mut self) -> Result<Option<Frame>, SerialError> {
        if let Some(frame) = self.parser.next_frame() {
            return Ok(Some(frame));
        }
        let transport = self.transport.as_mut().ok_or(SerialError::NotOpen)?;
        let mut buffer = [0u8; 256];
        loop {
            match transport.read(&mut buffer) {
                Ok(0) => return Ok(None),
                Ok(count) => {
                    self.parser.push(&buffer[..count]);
                    if let Some(frame) = self.parser.next_frame() {
                        return Ok(Some(frame));
                    }
                }
                Err(CoreError::Status(Status::Timeout)) => return Ok(None),
                Err(error) => return Err(SerialError::from(error)),
            }
        }
    }

    /// Wait for a valid frame whose command byte matches `expected_cmd`.
    ///
    /// Unrelated frames (boot `GET_INFO`, acks) and corrupted frames are
    /// skipped; `Ok(None)` means the read timed out first.
    fn wait_for_cmd(&mut self, expected_cmd: u8) -> Result<Option<Frame>, SerialError> {
        loop {
            match self.read_frame()? {
                Some(frame) => {
                    if frame.packet.header[3] != expected_cmd || !frame.is_valid() {
                        continue;
                    }
                    return Ok(Some(frame));
                }
                None => return Ok(None),
            }
        }
    }

    /// Send `CMD_GET_INFO` and decode the `0x81` reply.
    pub fn get_info(&mut self) -> Result<ChipInfo, SerialError> {
        self.write(&CMD_GET_INFO)?;
        let frame = self
            .wait_for_cmd(RESP_GET_INFO)?
            .ok_or(SerialError::Timeout)?;
        let data = &frame.packet.data;
        if data.len() < 3 {
            return Err(SerialError::Protocol(format!(
                "short GET_INFO reply: {} payload bytes",
                data.len()
            )));
        }
        let parsed = parse_get_info_response(&frame.raw).map_err(|_| {
            SerialError::Protocol(format!(
                "malformed GET_INFO reply: {} payload bytes",
                data.len()
            ))
        })?;
        Ok(ChipInfo {
            version: parsed.version,
            target_connected: parsed.target_connected,
            indicators: parsed.indicators,
            firmware_version: parsed.firmware_version,
            capabilities: parsed.capabilities,
        })
    }

    /// Send `CMD_GET_PARA_CFG` and decode the `0x88` reply.
    pub fn query_para_config(&mut self) -> Result<ParamConfig, SerialError> {
        self.write(&CMD_GET_PARA_CFG)?;
        let frame = self
            .wait_for_cmd(RESP_GET_PARA_CFG)?
            .ok_or(SerialError::Timeout)?;
        let data = &frame.packet.data;
        if data.len() < 7 {
            return Err(SerialError::Protocol(format!(
                "short GET_PARA_CFG reply: {} payload bytes",
                data.len()
            )));
        }
        let baudrate = u32::from_be_bytes([data[3], data[4], data[5], data[6]]);
        Ok(ParamConfig {
            mode: data[0],
            baudrate,
        })
    }

    /// Send the CH9329 software reset (`CMD_RESET`, `0x0F`) and wait until
    /// the chip answers `GET_INFO` again.
    ///
    /// Follows Qt `SerialPortManager::sendResetCommand` (`sendSyncCommand`)
    /// and `CH9329Strategy::performReset`: wait for the `0x8F` reset reply
    /// (which also drains stale frames queued before the reset; its status
    /// byte is informational like Qt's `resetResponseReceived`), let the chip
    /// reboot, then verify with `GET_INFO`. If the chip still stays silent,
    /// fall back to [`SerialSession::restart_port`] (Qt's `restartPort`)
    /// to close and reopen the serial endpoint. CH32V208 uses the firmware
    /// `0x31` system reset during transport open instead, so this command is
    /// rejected for it.
    pub fn reset(&mut self) -> Result<(), SerialError> {
        if self.chip != SerialChipKind::Ch9329 {
            return Err(SerialError::Unsupported(format!(
                "serial reset requires CH9329 (detected {})",
                self.chip.label()
            )));
        }
        if !self.is_open() {
            return Err(SerialError::NotOpen);
        }
        self.parser = StreamParser::new();
        self.write(&CMD_RESET)?;
        // Sync reply semantics from Qt `sendSyncCommand(CMD_RESET)`: waits up
        // to the transport read timeout, skipping unrelated/stale frames. A
        // fully wedged chip may never acknowledge, so a timeout is tolerated
        // and the post-reset `GET_INFO` verification stays authoritative.
        self.wait_for_cmd(RESP_RESET)?;
        // Let the chip reboot after the acknowledgement.
        std::thread::sleep(RESET_SETTLE_DELAY);
        match self.verify_info_after_reset() {
            Ok(()) => Ok(()),
            Err(error @ (SerialError::Timeout | SerialError::Protocol(_))) => {
                // Qt `restartPort` equivalent: closes and reopens the port
                // after a short delay when the command path did not revive
                // the link.
                match self.restart_port() {
                    Ok(()) => Ok(()),
                    Err(_) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    }

    /// Close and reopen the serial port at the current baudrate, then
    /// confirm the chip answers `GET_INFO` again.
    ///
    /// Mirrors Qt `SerialPortManager::restartPort` (close, 500 ms delay,
    /// reopen same port/baudrate). Reopening clears host-side endpoint
    /// state without re-probing/reconfiguring the chip; if the reopen
    /// fails the session is left closed.
    pub fn restart_port(&mut self) -> Result<(), SerialError> {
        if !self.is_open() {
            return Err(SerialError::NotOpen);
        }
        let device = self.device.clone();
        let baudrate = self.baudrate;
        self.close_transport_only();
        std::thread::sleep(RESTART_PORT_DELAY);
        let transport = Self::open_transport(&device, baudrate)?;
        let mut session = Self {
            device: with_baudrate(&device, baudrate),
            chip: self.chip,
            baudrate,
            transport: Some(transport),
            parser: StreamParser::new(),
            info: None,
        };
        let info = session.get_info()?;
        session.info = Some(info);
        *self = session;
        Ok(())
    }

    /// Poll `GET_INFO` after a reset until the chip answers again.
    fn verify_info_after_reset(&mut self) -> Result<(), SerialError> {
        let mut last_error = SerialError::Timeout;
        for attempt in 0..RESET_VERIFY_ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(RESET_VERIFY_DELAY);
            }
            self.parser = StreamParser::new();
            match self.get_info() {
                Ok(info) => {
                    self.info = Some(info);
                    return Ok(());
                }
                Err(error @ (SerialError::Timeout | SerialError::Protocol(_))) => {
                    last_error = error;
                }
                Err(error) => return Err(error),
            }
        }
        Err(last_error)
    }

    /// Switch the CH9329 baudrate via `SET_PARA_CFG` + `CMD_RESET`, then
    /// reopen the transport at `target` and verify with `GET_PARA_CFG`.
    ///
    /// CH32V208 has a fixed baudrate; only the current rate is accepted.
    pub fn set_baudrate(&mut self, target: u32) -> Result<(), SerialError> {
        if self.chip == SerialChipKind::Ch32v208 {
            if target == self.baudrate {
                return Ok(());
            }
            return Err(SerialError::Unsupported(format!(
                "CH32V208 baudrate is fixed at {}",
                self.baudrate
            )));
        }
        if target != BAUDRATE_LOW && target != BAUDRATE_HIGH {
            return Err(SerialError::Unsupported(format!(
                "unsupported CH9329 baudrate {target}"
            )));
        }
        if target == self.baudrate {
            return Ok(());
        }
        self.reconfigure_baudrate(target, CH9329_OPERATING_MODE)
    }

    /// Query the current USB role through the `0x17` command (CH32V208).
    pub fn usb_mode(&mut self) -> Result<UsbMode, SerialError> {
        self.usb_switch(usb_switch_request::QUERY)
    }

    /// Request a USB role switch and return the role reported in the reply.
    pub fn set_usb_mode(&mut self, mode: UsbMode) -> Result<UsbMode, SerialError> {
        let request_type = match mode {
            UsbMode::Target => usb_switch_request::TARGET,
            UsbMode::Host => usb_switch_request::HOST,
            UsbMode::Unknown => {
                return Err(SerialError::Unsupported(
                    "cannot switch USB mode to unknown".into(),
                ))
            }
        };
        self.usb_switch(request_type)
    }

    fn usb_switch(&mut self, request_type: u8) -> Result<UsbMode, SerialError> {
        if self.chip != SerialChipKind::Ch32v208 {
            return Err(SerialError::Unsupported(
                "serial USB switch requires CH32V208".into(),
            ));
        }
        let packet = build_usb_switch_packet(request_type)?;
        self.write(&packet)?;
        let frame = self
            .wait_for_cmd(RESP_USB_SWITCH)?
            .ok_or(SerialError::Timeout)?;
        if frame.raw.len() < USB_SWITCH_RESPONSE_SIZE {
            return Err(SerialError::Protocol(format!(
                "short USB switch reply: {} bytes",
                frame.raw.len()
            )));
        }
        let status = parse_usb_switch_response(&frame.raw[..USB_SWITCH_RESPONSE_SIZE])?;
        Ok(match status {
            0x01 => UsbMode::Target,
            0x00 => UsbMode::Host,
            _ => UsbMode::Unknown,
        })
    }
}

fn is_port_level_error(error: &SerialError) -> bool {
    matches!(error, SerialError::NotFound | SerialError::AccessDenied)
}

fn is_probe_retryable(error: &SerialError) -> bool {
    matches!(error, SerialError::Timeout | SerialError::Protocol(_))
}

fn with_baudrate(device: &DeviceInfo, baudrate: u32) -> DeviceInfo {
    let mut next = device.clone();
    next.set_default_baudrate(baudrate);
    next
}

/// Baudrate probe order for CH9329-compatible chips: device hint if it is a
/// supported rate, otherwise 9600, followed by the alternate rate.
fn ch9329_probe_candidates(device: &DeviceInfo) -> Vec<u32> {
    let hint = device.default_baudrate();
    let first = if hint == BAUDRATE_LOW || hint == BAUDRATE_HIGH {
        hint
    } else {
        BAUDRATE_LOW
    };
    let second = if first == BAUDRATE_LOW {
        BAUDRATE_HIGH
    } else {
        BAUDRATE_LOW
    };
    vec![first, second]
}

fn ch9329_checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, &byte| acc.wrapping_add(byte))
}

/// Build the CH9329 `SET_PARA_CFG` (`0x09`) frame for `target` baudrate.
pub fn build_set_para_cfg(target: u32, mode: u8) -> Result<Vec<u8>, SerialError> {
    let mut frame = match target {
        BAUDRATE_LOW => SET_PARA_CFG_PREFIX_9600.to_vec(),
        BAUDRATE_HIGH => SET_PARA_CFG_PREFIX_115200.to_vec(),
        other => {
            return Err(SerialError::Unsupported(format!(
                "unsupported CH9329 baudrate {other}"
            )))
        }
    };
    frame[5] = mode;
    frame.extend_from_slice(&SET_PARA_CFG_MID);
    let checksum = ch9329_checksum(&frame);
    frame.push(checksum);
    Ok(frame)
}

fn check_command_status(frame: &Frame) -> Result<(), SerialError> {
    match frame.packet.data.first() {
        Some(&0x00) => Ok(()),
        Some(&code) => Err(SerialError::Protocol(format!(
            "CH9329 command failed: 0x{code:02x} ({})",
            ch9329_status_label(code)
        ))),
        None => Err(SerialError::Protocol(
            "CH9329 command reply has no status byte".into(),
        )),
    }
}

fn ch9329_status_label(code: u8) -> &'static str {
    match code {
        0xE1 => "receive timeout",
        0xE2 => "header error",
        0xE3 => "command error",
        0xE4 => "checksum error",
        0xE5 => "parameter error",
        0xE6 => "execution error",
        _ => "unknown error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_para_cfg_frames_match_reference_prefixes() {
        let fast = build_set_para_cfg(115200, 0x02).expect("115200 frame");
        assert_eq!(fast.len(), 56);
        assert_eq!(&fast[..5], &SET_PARA_CFG_PREFIX_115200[..5]);
        assert_eq!(&fast[6..12], &SET_PARA_CFG_PREFIX_115200[6..12]);
        assert_eq!(fast[5], 0x02);
        assert_eq!(fast[4], 0x32);
        assert_eq!(
            ch9329_checksum(&fast[..55]),
            fast[55],
            "checksum appended exactly once"
        );

        let slow = build_set_para_cfg(9600, 0x02).expect("9600 frame");
        assert_eq!(slow.len(), 56);
        assert_eq!(&slow[..5], &SET_PARA_CFG_PREFIX_9600[..5]);
        assert_eq!(&slow[6..12], &SET_PARA_CFG_PREFIX_9600[6..12]);
        assert_eq!(slow[5], 0x02);
        assert_eq!(ch9329_checksum(&slow[..55]), slow[55]);
        assert_ne!(fast, slow);

        assert_eq!(
            build_set_para_cfg(38400, 0x02),
            Err(SerialError::Unsupported(
                "unsupported CH9329 baudrate 38400".into()
            ))
        );
    }

    #[test]
    fn request_frames_have_valid_checksums() {
        for frame in [CMD_GET_INFO, CMD_GET_PARA_CFG, CMD_RESET] {
            assert_eq!(&frame[..2], &[0x57, 0xAB]);
            assert_eq!(ch9329_checksum(&frame[..5]), frame[5]);
        }
        assert_eq!(CMD_GET_INFO[3], 0x01);
        assert_eq!(CMD_GET_PARA_CFG[3], 0x08);
        assert_eq!(CMD_RESET[3], 0x0F);
        assert_eq!(RESP_RESET, 0x0F | 0x80);
    }

    #[test]
    fn status_mapping_distinguishes_open_failures() {
        assert_eq!(
            SerialError::from_status(Status::NotFound),
            SerialError::NotFound
        );
        assert_eq!(
            SerialError::from_status(Status::Busy),
            SerialError::AccessDenied
        );
        assert_eq!(
            SerialError::from_status(Status::Timeout),
            SerialError::Timeout
        );
        assert_eq!(
            SerialError::from_status(Status::Uninitialized),
            SerialError::NotOpen
        );
        assert!(matches!(
            SerialError::from(CoreError::Status(Status::Io)),
            SerialError::Io(_)
        ));
        assert!(matches!(
            SerialError::from_status(Status::NotSupported),
            SerialError::Unsupported(_)
        ));
    }

    #[test]
    fn probe_candidates_try_both_ch9329_rates() {
        let mut device = DeviceInfo::new();
        device.set_vendor_product(0x1A86, 0x7523);
        assert_eq!(ch9329_probe_candidates(&device), vec![9600, 115200]);
        device.set_default_baudrate(115200);
        assert_eq!(ch9329_probe_candidates(&device), vec![115200, 9600]);
        device.set_default_baudrate(57600);
        assert_eq!(ch9329_probe_candidates(&device), vec![9600, 115200]);
    }
}
