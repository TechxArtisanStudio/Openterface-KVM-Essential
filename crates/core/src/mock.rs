//! In-process mock platform backends used by unit/integration tests.
//!
//! `MockHidBackend` emulates the Core stub: feature reports carry xdata
//! read/write commands (`0xB5` read, `0xB6` write) with a 16-bit big-endian
//! register address in bytes 2..4. `MockSerialBackend` records all written
//! bytes and answers CH9329 USB-switch (`0x17`) packets.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::backend::{HidBackend, SerialBackend};
use crate::device::DeviceInfo;
use crate::status::Status;
use crate::usb_mode::UsbMode;

const CMD_XDATA_READ: u8 = 0xB5;
const CMD_XDATA_WRITE: u8 = 0xB6;
const CMD_USB_SWITCH: u8 = 0x17;
const RESP_USB_SWITCH: u8 = 0x97;

// ── Mock HID backend ─────────────────────────────────────────────────────

/// Shared observable state of [`MockHidBackend`].
#[derive(Debug, Default)]
pub struct MockHidState {
    pub opened: bool,
    pub fail_open: bool,
    /// XDATA register table keyed by 16-bit address.
    pub registers: HashMap<u16, u8>,
    /// Every feature report sent by Core, in order.
    pub sent_reports: Vec<Vec<u8>>,
    /// Pending response returned by the next `get_feature_report`.
    pub pending_report: Vec<u8>,
    /// When true every `send_feature_report` fails with [`Status::Io`].
    pub fail_all: bool,
    /// Report ids whose `send_feature_report` fails with
    /// [`Status::InvalidArgument`] (the chip controller stops retrying).
    pub invalid_report_ids: Vec<u8>,
    /// `(report_id, report_len)` pairs whose `send_feature_report` fails with
    /// [`Status::Io`] (the chip controller falls back to the next attempt).
    pub fail_reports: Vec<(u8, usize)>,
    /// `(report_id, report_len)` pairs whose read response is truncated to
    /// the stored byte count (triggers the next read attempt).
    pub truncated_responses: HashMap<(u8, usize), usize>,
    /// When true XDATA write commands (`0xB6`) fail with [`Status::Io`]
    /// while reads still succeed.
    pub fail_writes: bool,
    /// When true `get_feature_report` fails with [`Status::Io`].
    pub fail_get_report: bool,
    /// Number of `get_feature_report` calls.
    pub get_report_calls: usize,
}

/// HID backend mock with inspectable state.
#[derive(Debug, Clone, Default)]
pub struct MockHidBackend {
    state: Arc<Mutex<MockHidState>>,
}

impl MockHidBackend {
    pub fn new() -> Self {
        Self::default()
    }

    /// Shared state handle; keep it for assertions after registration.
    pub fn state(&self) -> Arc<Mutex<MockHidState>> {
        Arc::clone(&self.state)
    }

    fn lock(&self) -> MutexGuard<'_, MockHidState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl HidBackend for MockHidBackend {
    type Context = ();

    fn create_context(&self, _device: &DeviceInfo) -> Option<Self::Context> {
        Some(())
    }

    fn destroy_context(&self, _context: Self::Context) {}

    fn open(&self, _context: &mut Self::Context) -> Status {
        let mut state = self.lock();
        if state.fail_open {
            return Status::Io;
        }
        state.opened = true;
        Status::Ok
    }

    fn close(&self, _context: &mut Self::Context) -> Status {
        self.lock().opened = false;
        Status::Ok
    }

    fn send_feature_report(&self, _context: &mut Self::Context, report: &[u8]) -> Status {
        if report.len() < 4 {
            return Status::InvalidArgument;
        }
        let mut state = self.lock();
        state.sent_reports.push(report.to_vec());
        if state.fail_all {
            return Status::Io;
        }
        let report_id = report[0];
        if state.invalid_report_ids.contains(&report_id) {
            return Status::InvalidArgument;
        }
        if state.fail_reports.contains(&(report_id, report.len())) {
            return Status::Io;
        }

        let command = report[1];
        if state.fail_writes && command == CMD_XDATA_WRITE {
            return Status::Io;
        }
        let address = (u16::from(report[2]) << 8) | u16::from(report[3]);
        match command {
            CMD_XDATA_READ => {
                let mut response = report.to_vec();
                if response.len() < 5 {
                    response.resize(5, 0);
                }
                response[4] = state.registers.get(&address).copied().unwrap_or(0);
                if let Some(&limit) = state.truncated_responses.get(&(report_id, report.len())) {
                    response.truncate(limit.min(response.len()));
                }
                state.pending_report = response;
                Status::Ok
            }
            CMD_XDATA_WRITE => {
                for (index, &byte) in report.iter().enumerate().skip(4).take(4) {
                    let register = address.wrapping_add((index - 4) as u16);
                    state.registers.insert(register, byte);
                }
                state.pending_report = report.to_vec();
                Status::Ok
            }
            _ => {
                state.pending_report.clear();
                Status::NotSupported
            }
        }
    }

    fn get_feature_report(
        &self,
        _context: &mut Self::Context,
        buffer: &mut [u8],
    ) -> Result<usize, Status> {
        let mut state = self.lock();
        state.get_report_calls += 1;
        if state.fail_get_report || state.pending_report.is_empty() {
            return Err(Status::Io);
        }
        let report = std::mem::take(&mut state.pending_report);
        let count = report.len().min(buffer.len());
        buffer[..count].copy_from_slice(&report[..count]);
        Ok(count)
    }
}

// ── Mock serial backend ──────────────────────────────────────────────────

/// Shared observable state of [`MockSerialBackend`].
#[derive(Debug)]
pub struct MockSerialState {
    pub opened: bool,
    pub fail_open: bool,
    /// When set, `open` returns this status (takes precedence over `fail_open`).
    pub open_status: Option<Status>,
    /// When true, `read` and `write` report [`Status::Io`] (simulated unplug).
    pub disconnected: bool,
    /// Every write call, preserved separately.
    pub writes: Vec<Vec<u8>>,
    /// Every byte written by Core/transport, concatenated in order.
    pub written: Vec<u8>,
    /// Queued bytes returned by `read` as a stream (FIFO).
    pub pending_response: Vec<u8>,
    /// Simulated USB role; starts at Host so a CH9329 query reports host.
    pub usb_mode: UsbMode,
    /// Simulated device-side serial baudrate. When set, writes made at a
    /// different line rate are ignored (no reply), like a real baud mismatch.
    pub device_baudrate: Option<u32>,
    /// Baudrate staged by a `SET_PARA_CFG` frame, applied on `CMD_RESET`.
    pub configured_baudrate: Option<u32>,
    /// Mode byte reported by `GET_PARA_CFG` (0x02 keyboard+mouse).
    pub config_mode: u8,
    /// Status byte returned for `SET_PARA_CFG` (0x00 success).
    pub set_para_status: u8,
    /// `targetConnected` flag reported by `GET_INFO`.
    pub target_connected: bool,
    /// Lock LED indicator bits reported by `GET_INFO`.
    pub indicators: u8,
    /// Hardware selector / board version byte reported by `GET_INFO` (`data[0]`).
    pub info_version: u8,
    /// Firmware version byte reported by `GET_INFO` (`data[3]`).
    pub firmware_version: u8,
    /// Capability bitmap reported by `GET_INFO` (`data[4]`, bit0 = mouse extension).
    pub capabilities: u8,
    /// When true, frames other than `CMD_RESET` are ignored with no reply,
    /// simulating a wedged CH9329 whose HID output stopped responding.
    pub unresponsive: bool,
    /// When true, every frame is ignored with no reply until the port is
    /// reopened, simulating a wedged USB serial endpoint that only recovers
    /// after close/reopen (Qt `restartPort`).
    pub requires_reopen: bool,
}

impl Default for MockSerialState {
    fn default() -> Self {
        Self {
            opened: false,
            fail_open: false,
            open_status: None,
            disconnected: false,
            writes: Vec::new(),
            written: Vec::new(),
            pending_response: Vec::new(),
            usb_mode: UsbMode::Host,
            device_baudrate: None,
            configured_baudrate: None,
            config_mode: 0x02,
            set_para_status: 0x00,
            target_connected: false,
            indicators: 0,
            info_version: 0x01,
            firmware_version: 0,
            capabilities: 0,
            unresponsive: false,
            requires_reopen: false,
        }
    }
}

const CMD_GET_INFO: u8 = 0x01;
const RESP_GET_INFO: u8 = 0x81;
const CMD_GET_PARA_CFG: u8 = 0x08;
const RESP_GET_PARA_CFG: u8 = 0x88;
const CMD_SET_PARA_CFG: u8 = 0x09;
const RESP_SET_PARA_CFG: u8 = 0x89;
const CMD_RESET: u8 = 0x0F;
const RESP_RESET: u8 = 0x8F;

/// Per-session mock serial context remembering the line rate chosen at
/// `create_context` (from `DeviceInfo::default_baudrate`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MockSerialContext {
    pub baudrate: u32,
}

impl MockSerialContext {
    pub fn default_baudrate(device: &DeviceInfo) -> u32 {
        let baudrate = device.default_baudrate();
        if baudrate == 0 {
            9600
        } else {
            baudrate
        }
    }
}

fn mock_checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |acc, &byte| acc.wrapping_add(byte))
}

fn mock_push_frame(state: &mut MockSerialState, cmd: u8, payload: &[u8]) {
    let mut frame = Vec::with_capacity(6 + payload.len());
    frame.extend_from_slice(&[0x57, 0xAB, 0x00, cmd, payload.len() as u8]);
    frame.extend_from_slice(payload);
    let sum = mock_checksum(&frame);
    frame.push(sum);
    state.pending_response.extend_from_slice(&frame);
}

fn mock_handle_frame(state: &mut MockSerialState, frame: &[u8]) {
    let cmd = frame[3];
    if state.requires_reopen {
        return;
    }
    if state.unresponsive && cmd != CMD_RESET {
        return;
    }
    let payload_len = frame[4] as usize;
    let payload = &frame[5..5 + payload_len];
    match cmd {
        CMD_GET_INFO => {
            let info = [
                state.info_version,
                u8::from(state.target_connected),
                state.indicators,
                state.firmware_version,
                state.capabilities,
                0,
                0,
                0,
            ];
            mock_push_frame(state, RESP_GET_INFO, &info);
        }
        CMD_GET_PARA_CFG => {
            let baudrate = state
                .configured_baudrate
                .or(state.device_baudrate)
                .unwrap_or(9600);
            let mut config = vec![0u8; 50];
            config[0] = state.config_mode;
            config[1] = 0x80; // cfg
            config[2] = 0x00; // addr2
            config[3..7].copy_from_slice(&baudrate.to_be_bytes());
            mock_push_frame(state, RESP_GET_PARA_CFG, &config);
        }
        CMD_SET_PARA_CFG if payload.len() >= 7 => {
            if state.set_para_status != 0x00 {
                mock_push_frame(state, RESP_SET_PARA_CFG, &[state.set_para_status]);
            } else {
                let baudrate = u32::from_be_bytes([payload[3], payload[4], payload[5], payload[6]]);
                state.configured_baudrate = Some(baudrate);
                state.config_mode = payload[0] & 0x7F;
                mock_push_frame(state, RESP_SET_PARA_CFG, &[0x00]);
            }
        }
        CMD_RESET => {
            // A wedged chip still accepts `CMD_RESET` and resumes replying.
            state.unresponsive = false;
            state.pending_response.clear();
            mock_push_frame(state, RESP_RESET, &[0x00]);
            if let Some(baudrate) = state.configured_baudrate.take() {
                state.device_baudrate = Some(baudrate);
            }
        }
        CMD_USB_SWITCH => {
            if payload.len() >= 5 {
                match payload[4] {
                    0x00 => state.usb_mode = UsbMode::Host,
                    0x01 => state.usb_mode = UsbMode::Target,
                    _ => {}
                }
            }
            let status_byte = u8::from(state.usb_mode == UsbMode::Target);
            let mut frame = vec![0x57, 0xAB, 0x00, RESP_USB_SWITCH, 0x01, status_byte];
            let sum = mock_checksum(&frame);
            frame.push(sum);
            state.pending_response.extend_from_slice(&frame);
        }
        // Keyboard (0x02), media (0x03), mouse absolute (0x04) and relative
        // (0x05) commands are acknowledged with a status byte.
        0x02..=0x05 => {
            mock_push_frame(state, cmd | 0x80, &[0x00]);
        }
        _ => {}
    }
}

/// Serial backend mock with inspectable state.
#[derive(Debug, Clone, Default)]
pub struct MockSerialBackend {
    state: Arc<Mutex<MockSerialState>>,
}

impl MockSerialBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn state(&self) -> Arc<Mutex<MockSerialState>> {
        Arc::clone(&self.state)
    }

    fn lock(&self) -> MutexGuard<'_, MockSerialState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl SerialBackend for MockSerialBackend {
    type Context = MockSerialContext;

    fn create_context(&self, device: &DeviceInfo) -> Option<Self::Context> {
        Some(MockSerialContext {
            baudrate: MockSerialContext::default_baudrate(device),
        })
    }

    fn destroy_context(&self, _context: Self::Context) {}

    fn open(&self, _context: &mut Self::Context) -> Status {
        let mut state = self.lock();
        if let Some(status) = state.open_status {
            return status;
        }
        if state.fail_open {
            return Status::Io;
        }
        state.opened = true;
        state.requires_reopen = false;
        Status::Ok
    }

    fn close(&self, _context: &mut Self::Context) -> Status {
        self.lock().opened = false;
        Status::Ok
    }

    fn read(&self, _context: &mut Self::Context, buffer: &mut [u8]) -> Result<usize, Status> {
        let mut state = self.lock();
        if !state.opened {
            return Err(Status::Uninitialized);
        }
        if state.disconnected {
            return Err(Status::Io);
        }
        if buffer.is_empty() {
            return Ok(0);
        }
        if state.pending_response.is_empty() {
            return Err(Status::Timeout);
        }
        let count = state.pending_response.len().min(buffer.len());
        let response: Vec<u8> = state.pending_response.drain(..count).collect();
        buffer[..count].copy_from_slice(&response);
        Ok(count)
    }

    fn write(&self, context: &mut Self::Context, data: &[u8]) -> Status {
        let mut state = self.lock();
        if !state.opened {
            return Status::Uninitialized;
        }
        state.writes.push(data.to_vec());
        state.written.extend_from_slice(data);
        if state.disconnected {
            return Status::Io;
        }
        // Emulate a real device that only decodes frames at its own line rate.
        if let Some(device_baudrate) = state.device_baudrate {
            if device_baudrate != context.baudrate {
                return Status::Ok;
            }
        }

        let mut offset = 0usize;
        while offset + 6 <= data.len() {
            if data[offset] != 0x57 || data[offset + 1] != 0xAB {
                offset += 1;
                continue;
            }
            let payload_len = data[offset + 4] as usize;
            let total = 6 + payload_len;
            if offset + total > data.len() {
                break;
            }
            let frame = &data[offset..offset + total];
            if mock_checksum(&frame[..total - 1]) != frame[total - 1] {
                offset += total;
                continue;
            }
            mock_handle_frame(&mut state, frame);
            offset += total;
        }
        Status::Ok
    }
}
