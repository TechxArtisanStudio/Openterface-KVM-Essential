//! Win32 serial port enumeration and backend.

use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ::windows::Win32::Devices::Communication::{
    EscapeCommFunction, GetCommState, PurgeComm, SetCommState, SetCommTimeouts, CLRDTR,
    COMMTIMEOUTS, DCB, NOPARITY, ONESTOPBIT, PURGE_COMM_FLAGS, PURGE_RXABORT, PURGE_RXCLEAR,
    PURGE_TXABORT, PURGE_TXCLEAR, SETDTR,
};
use ::windows::Win32::Devices::DeviceAndDriverInstallation::SPDRP_FRIENDLYNAME;
use ::windows::Win32::Devices::SerialCommunication::{
    DEVPKEY_DeviceInterface_Serial_PortName, DEVPKEY_DeviceInterface_Serial_UsbProductId,
    DEVPKEY_DeviceInterface_Serial_UsbVendorId,
};
use ::windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_DEVICE_NOT_CONNECTED,
    ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION, ERROR_TIMEOUT,
    GENERIC_READ, GENERIC_WRITE, HANDLE, WIN32_ERROR,
};
use ::windows::Win32::Storage::FileSystem::{
    CreateFileW, QueryDosDeviceW, ReadFile, WriteFile, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_MODE,
    OPEN_EXISTING,
};
use openterface_kvm_essential_core::{DeviceInfo, SerialBackend, SerialChipKind, Status};

use super::{
    for_each_device_interface, interface_property_bytes, parse_usb_path, pcwstr,
    registry_property_string, to_wide, wide_bytes_to_string, EnumeratedInterface,
    GUID_DEVINTERFACE_COMPORT,
};
use crate::match_rules::SerialPortDescriptor;

/// Default read timeout waiting for the first response byte.
const SERIAL_READ_TIMEOUT: Duration = Duration::from_millis(1500);
/// Idle gap used to decide a response frame is complete.
const SERIAL_FRAME_IDLE: Duration = Duration::from_millis(60);
/// Timeout for a blocking write.
const SERIAL_WRITE_TIMEOUT_MS: u32 = 1000;
/// Fallback baudrate when neither the device nor the chip specifies one.
const SERIAL_FALLBACK_BAUDRATE: u32 = 9600;
const CH32V208_VID: u16 = 0x1a86;
const CH32V208_PID: u16 = 0xfe0c;

/// Read-only CH9329 USB role query (`0x17`, query mode).
const CH9329_USB_SWITCH_QUERY: [u8; 11] = [
    0x57, 0xAB, 0x00, 0x17, 0x05, 0x00, 0x00, 0x00, 0x00, 0x03, 0x21,
];
/// CH9329 system reset (`0x31`, empty payload). Reboots the CH32V208.
const CH9329_SYSTEM_RESET: [u8; 6] = [0x57, 0xAB, 0x00, 0x31, 0x00, 0x33];
const SERIAL_PROBE_TIMEOUT: Duration = Duration::from_millis(600);
const SERIAL_REENUM_TIMEOUT: Duration = Duration::from_secs(10);

/// DCB bitfield bits (winbase.h layout).
const DCB_F_BINARY: u32 = 1 << 0;
const DCB_F_OUTXCTSFLOW: u32 = 1 << 2;
const DCB_F_OUTXDSRFLOW: u32 = 1 << 3;
const DCB_F_DTRCONTROL_SHIFT: u32 = 4;
const DCB_F_DSRSENSITIVITY: u32 = 1 << 6;
const DCB_F_OUTX: u32 = 1 << 8;
const DCB_F_INX: u32 = 1 << 9;
const DCB_F_ERRORCHAR: u32 = 1 << 10;
const DCB_F_NULL: u32 = 1 << 11;
const DCB_F_RTSCONTROL_SHIFT: u32 = 12;
const DCB_F_ABORTONERROR: u32 = 1 << 14;
const DTR_CONTROL_ENABLE: u32 = 1;
const RTS_CONTROL_ENABLE: u32 = 1;

fn last_error() -> u32 {
    unsafe { GetLastError().0 }
}

fn serial_trace(message: &str) {
    if std::env::var_os("OPENTERFACE_KVM_ESSENTIAL_SERIAL_TRACE").is_some() {
        eprintln!("[openterface-serial:win] {message}");
    }
}

fn open_error_status(code: u32) -> Status {
    match code {
        code if code == ERROR_FILE_NOT_FOUND.0
            || code == ERROR_PATH_NOT_FOUND.0
            || code == ERROR_DEVICE_NOT_CONNECTED.0 =>
        {
            Status::NotFound
        }
        code if code == ERROR_ACCESS_DENIED.0 || code == ERROR_SHARING_VIOLATION.0 => Status::Busy,
        code if code == ERROR_TIMEOUT.0 => Status::Timeout,
        _ => Status::Io,
    }
}

fn io_error_status(code: u32) -> Status {
    let code = WIN32_ERROR(code);
    if code == ERROR_TIMEOUT {
        Status::Timeout
    } else {
        Status::Io
    }
}

/// Normalize a COM port path (`"COM15"` -> `"\\.\COM15"`).
pub fn normalize_serial_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with(r"\\?\") || trimmed.starts_with(r"\\.\") {
        return Some(trimmed.to_string());
    }
    let upper = trimmed.to_ascii_uppercase();
    if let Some(digits) = upper.strip_prefix("COM") {
        if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Some(format!(r"\\.\COM{digits}"));
        }
    }
    None
}

/// Extract `COMxx` from a friendly name such as `"USB 串行设备 (COM15)"`.
fn parse_com_port_name(text: &str) -> Option<String> {
    let upper = text.to_ascii_uppercase();
    let bytes = upper.as_bytes();
    let mut index = 0usize;
    while index + 3 < bytes.len() {
        if &bytes[index..index + 3] == b"COM" {
            let start = index + 3;
            let mut end = start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end > start {
                return Some(format!("COM{}", &upper[start..end]));
            }
        }
        index += 1;
    }
    None
}

fn supported_baudrate(baudrate: u32) -> bool {
    matches!(
        baudrate,
        1200 | 2400 | 4800 | 9600 | 19200 | 38400 | 57600 | 115200 | 230400 | 460800 | 921600
    )
}

fn resolve_baudrate(device: &DeviceInfo) -> u32 {
    let chip = SerialChipKind::from_vid_pid(device.vendor_id(), device.product_id());
    let candidates = [
        device.default_baudrate(),
        chip.default_baudrate(),
        SERIAL_FALLBACK_BAUDRATE,
    ];
    candidates
        .into_iter()
        .find(|baudrate| *baudrate != 0 && supported_baudrate(*baudrate))
        .unwrap_or(SERIAL_FALLBACK_BAUDRATE)
}

/// Build 8N1, no-flow-control DCB fields (pure; covered by unit tests).
fn configure_dcb_fields(dcb: &mut DCB, baudrate: u32) {
    dcb.DCBlength = size_of::<DCB>() as u32;
    dcb.BaudRate = baudrate;
    dcb.ByteSize = 8;
    dcb.Parity = NOPARITY;
    dcb.StopBits = ONESTOPBIT;
    dcb.XonLim = 0;
    dcb.XoffLim = 0;
    dcb._bitfield |= DCB_F_BINARY
        | (DTR_CONTROL_ENABLE << DCB_F_DTRCONTROL_SHIFT)
        | (RTS_CONTROL_ENABLE << DCB_F_RTSCONTROL_SHIFT);
    dcb._bitfield &= !(DCB_F_OUTXCTSFLOW
        | DCB_F_OUTXDSRFLOW
        | DCB_F_DSRSENSITIVITY
        | DCB_F_OUTX
        | DCB_F_INX
        | DCB_F_ERRORCHAR
        | DCB_F_NULL
        | DCB_F_ABORTONERROR);
}

fn read_u16_property(
    set: &::windows::Win32::Devices::DeviceAndDriverInstallation::HDEVINFO,
    interface_data: &::windows::Win32::Devices::DeviceAndDriverInstallation::SP_DEVICE_INTERFACE_DATA,
    key: &::windows::Win32::Foundation::DEVPROPKEY,
) -> Option<u16> {
    let bytes = interface_property_bytes(set, interface_data, key)?;
    if bytes.len() < 2 {
        return None;
    }
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

/// Build a serial descriptor from SetupAPI interface properties and path.
///
/// Pure helper: `port_name` is the device interface PortName property (or
/// `None`), `friendly` the device friendly name fallback, and `usb_vendor_id`
/// / `usb_product_id` the optional interface USB properties. Missing USB
/// properties fall back to the VID/PID embedded in the interface path.
fn serial_descriptor_from_parts(
    port_name: Option<&str>,
    friendly: Option<&str>,
    path: &str,
    usb_vendor_id: Option<u16>,
    usb_product_id: Option<u16>,
) -> Option<SerialPortDescriptor> {
    let port_name = port_name
        .filter(|name| !name.trim().is_empty())
        .map(|name| name.to_string())
        .or_else(|| friendly.and_then(parse_com_port_name))?;
    let normalized = normalize_serial_path(&port_name)?;
    let parsed = parse_usb_path(path);
    let vendor_id = usb_vendor_id.or_else(|| parsed.as_ref().map(|parsed| parsed.vendor_id));
    let product_id = usb_product_id.or_else(|| parsed.as_ref().map(|parsed| parsed.product_id));
    Some(SerialPortDescriptor {
        path: normalized,
        vendor_id,
        product_id,
        location: None,
    })
}

/// Enumerate COM ports with USB VID/PID metadata when available.
pub fn enumerate_serial_ports() -> Vec<SerialPortDescriptor> {
    let mut ports = Vec::new();
    for_each_device_interface(GUID_DEVINTERFACE_COMPORT, |set, entry| {
        let EnumeratedInterface {
            path,
            interface_data,
            device_info,
        } = entry;
        let port_name = interface_property_bytes(
            set,
            interface_data,
            &DEVPKEY_DeviceInterface_Serial_PortName,
        )
        .map(|bytes| wide_bytes_to_string(&bytes));
        let friendly = registry_property_string(set, device_info, SPDRP_FRIENDLYNAME);
        let vendor_prop = read_u16_property(
            set,
            interface_data,
            &DEVPKEY_DeviceInterface_Serial_UsbVendorId,
        );
        let product_prop = read_u16_property(
            set,
            interface_data,
            &DEVPKEY_DeviceInterface_Serial_UsbProductId,
        );
        if let Some(descriptor) = serial_descriptor_from_parts(
            port_name.as_deref(),
            friendly.as_deref(),
            path,
            vendor_prop,
            product_prop,
        ) {
            ports.push(descriptor);
        }
    });
    ports.sort_by(|a, b| a.path.cmp(&b.path));
    ports.dedup_by(|a, b| a.path.eq_ignore_ascii_case(&b.path));
    ports
}

/// Prefer the first USB-backed COM port, then any COM port.
pub fn default_serial_port() -> Option<String> {
    let ports = enumerate_serial_ports();
    ports
        .iter()
        .find(|port| port.vendor_id.is_some() && port.product_id.is_some())
        .or_else(|| ports.first())
        .map(|port| port.path.clone())
}

fn clear_dtr(handle: HANDLE) {
    unsafe {
        let _ = EscapeCommFunction(handle, CLRDTR);
    }
}

fn configure_serial(handle: HANDLE, baudrate: u32) -> Result<(), Status> {
    let mut dcb = DCB::default();
    unsafe {
        if GetCommState(handle, &mut dcb).is_err() {
            return Err(Status::Io);
        }
        configure_dcb_fields(&mut dcb, baudrate);
        if SetCommState(handle, &dcb).is_err() {
            return Err(Status::Io);
        }
        let timeouts = COMMTIMEOUTS {
            ReadIntervalTimeout: u32::MAX,
            ReadTotalTimeoutMultiplier: 0,
            ReadTotalTimeoutConstant: 5,
            WriteTotalTimeoutMultiplier: 0,
            WriteTotalTimeoutConstant: SERIAL_WRITE_TIMEOUT_MS,
        };
        if SetCommTimeouts(handle, &timeouts).is_err() {
            return Err(Status::Io);
        }
    }
    Ok(())
}

fn open_serial_handle(path: &str, baudrate: u32) -> Result<HANDLE, Status> {
    let wide = to_wide(path);
    let handle = unsafe {
        CreateFileW(
            pcwstr(&wide),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_MODE(0),
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    };
    let handle = match handle {
        Ok(handle) => handle,
        Err(_) => return Err(open_error_status(last_error())),
    };
    // CDC-ACM firmware can reset when DTR is asserted on open; deassert
    // before and after configuring the line.
    clear_dtr(handle);
    if configure_serial(handle, baudrate).is_err() {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return Err(Status::Io);
    }
    clear_dtr(handle);
    let purge =
        PURGE_COMM_FLAGS(PURGE_RXABORT.0 | PURGE_RXCLEAR.0 | PURGE_TXABORT.0 | PURGE_TXCLEAR.0);
    unsafe {
        let _ = PurgeComm(handle, purge);
    }
    Ok(handle)
}

fn read_once(handle: HANDLE, buffer: &mut [u8]) -> Result<usize, Status> {
    let mut read = 0u32;
    match unsafe { ReadFile(handle, Some(buffer), Some(&mut read), None) } {
        Ok(()) => Ok(read as usize),
        Err(_) => Err(io_error_status(last_error())),
    }
}

fn write_all_handle(handle: HANDLE, data: &[u8]) -> Result<(), Status> {
    let mut offset = 0usize;
    while offset < data.len() {
        let mut written = 0u32;
        let result = unsafe { WriteFile(handle, Some(&data[offset..]), Some(&mut written), None) };
        match result {
            Ok(()) if written > 0 => offset += written as usize,
            Ok(()) => return Err(Status::Io),
            Err(_) => return Err(io_error_status(last_error())),
        }
    }
    Ok(())
}

fn ch9329_checksum(frame_without_checksum: &[u8]) -> u8 {
    frame_without_checksum
        .iter()
        .fold(0u8, |sum, byte| sum.wrapping_add(*byte))
}

/// Find a valid CH9329 `0x17` response in a byte stream (possibly preceded
/// by boot `0x81` GET_INFO frames) and return its status byte.
fn find_usb_switch_reply(bytes: &[u8]) -> Option<u8> {
    let mut index = 0usize;
    while index + 6 <= bytes.len() {
        if bytes[index] != 0x57 || bytes[index + 1] != 0xAB {
            index += 1;
            continue;
        }
        let len = bytes[index + 4] as usize;
        let total = 6 + len;
        if index + total > bytes.len() {
            return None;
        }
        let frame = &bytes[index..index + total];
        if ch9329_checksum(&frame[..total - 1]) != frame[total - 1] {
            index += total;
            continue;
        }
        if frame[3] == 0x97 && len == 1 {
            return Some(frame[5]);
        }
        index += total;
    }
    None
}

/// Send one `0x17` query and wait for its `0x97` reply.
fn probe_ch32v208(handle: HANDLE, timeout: Duration) -> bool {
    if write_all_handle(handle, &CH9329_USB_SWITCH_QUERY).is_err() {
        return false;
    }
    let deadline = Instant::now() + timeout;
    let mut accumulator = Vec::new();
    let mut buffer = [0u8; 64];
    while Instant::now() < deadline {
        match read_once(handle, &mut buffer) {
            Ok(0) => std::thread::sleep(Duration::from_millis(2)),
            Ok(read) => {
                accumulator.extend_from_slice(&buffer[..read]);
                if find_usb_switch_reply(&accumulator).is_some() {
                    // Drain any extra frames already queued.
                    let idle_deadline = Instant::now() + Duration::from_millis(40);
                    while Instant::now() < idle_deadline {
                        match read_once(handle, &mut buffer) {
                            Ok(0) => break,
                            Ok(_) => {}
                            Err(_) => break,
                        }
                    }
                    return true;
                }
            }
            Err(_) => return false,
        }
    }
    false
}

fn probe_ch32v208_with_retries(handle: HANDLE, attempts: usize) -> bool {
    for attempt in 0..attempts {
        if probe_ch32v208(handle, SERIAL_PROBE_TIMEOUT) {
            return true;
        }
        if attempt + 1 < attempts {
            std::thread::sleep(Duration::from_millis(150));
        }
    }
    false
}

fn serial_node_exists(path: &str) -> bool {
    let trimmed = path.trim_start_matches(r"\\.\").trim_start_matches(r"\\?\");
    if trimmed.is_empty() {
        return false;
    }
    let wide = to_wide(trimmed);
    let mut buffer = [0u16; 256];
    unsafe { QueryDosDeviceW(pcwstr(&wide), Some(&mut buffer)) > 0 }
}

/// Wait for a CH32V208 to re-enumerate after a `0x31` system reset.
fn wait_for_serial_node(path: &str) -> bool {
    let vanish_deadline = Instant::now() + Duration::from_secs(2);
    let mut vanished = false;
    while Instant::now() < vanish_deadline {
        if !serial_node_exists(path) {
            vanished = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !vanished {
        return true;
    }
    let deadline = Instant::now() + SERIAL_REENUM_TIMEOUT;
    while Instant::now() < deadline {
        if serial_node_exists(path) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Pulse DTR on a COM port (legacy CH9329 USB switch path).
pub fn pulse_serial_dtr(path: &str, hold: Duration) -> bool {
    let Some(path) = normalize_serial_path(path) else {
        return false;
    };
    let wide = to_wide(&path);
    let handle = unsafe {
        CreateFileW(
            pcwstr(&wide),
            GENERIC_READ.0 | GENERIC_WRITE.0,
            FILE_SHARE_MODE(0),
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    };
    let Ok(handle) = handle else {
        return false;
    };
    let asserted = unsafe { EscapeCommFunction(handle, SETDTR).is_ok() };
    if asserted {
        std::thread::sleep(hold);
    }
    let deasserted = unsafe { EscapeCommFunction(handle, CLRDTR).is_ok() };
    unsafe {
        let _ = CloseHandle(handle);
    }
    asserted && deasserted
}

/// One event delivered by the background serial reader thread.
enum WinReadEvent {
    Data(Vec<u8>),
    Closed(Status),
}

/// Background reader state owned by [`WindowsSerialContext`].
///
/// Continuously drains the COM port so device ACK frames (sent for every
/// keyboard/mouse report) never fill the driver input queue and stall input.
struct WindowsSerialReader {
    rx: Receiver<WinReadEvent>,
    stop: Arc<AtomicBool>,
    disconnected: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WindowsSerialReader {
    fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }

    fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::SeqCst)
    }
}

fn serial_reader_loop(
    handle: HANDLE,
    tx: Sender<WinReadEvent>,
    stop: Arc<AtomicBool>,
    disconnected: Arc<AtomicBool>,
) {
    let mut buffer = [0u8; 256];
    while !stop.load(Ordering::SeqCst) {
        match read_once(handle, &mut buffer) {
            Ok(0) => continue,
            Ok(read) => {
                serial_trace(&format!(
                    "reader data len={read} bytes={:02x?}",
                    &buffer[..read]
                ));
                if tx
                    .send(WinReadEvent::Data(buffer[..read].to_vec()))
                    .is_err()
                {
                    break;
                }
            }
            Err(status) => {
                serial_trace(&format!("reader error status={status:?}"));
                disconnected.store(true, Ordering::SeqCst);
                let _ = tx.send(WinReadEvent::Closed(status));
                break;
            }
        }
    }
}

fn spawn_serial_reader(handle: HANDLE) -> Option<WindowsSerialReader> {
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let disconnected = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let thread_disconnected = Arc::clone(&disconnected);
    // Pass the kernel handle as an integer; the handle stays valid until the
    // context joins this thread before closing it.
    let raw_handle = handle.0 as usize;
    let thread = std::thread::Builder::new()
        .name("openterface-serial-reader".into())
        .spawn(move || {
            serial_reader_loop(
                HANDLE(raw_handle as *mut core::ffi::c_void),
                tx,
                thread_stop,
                thread_disconnected,
            )
        })
        .ok()?;
    Some(WindowsSerialReader {
        rx,
        stop,
        disconnected,
        thread: Some(thread),
    })
}

/// Win32 serial backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsSerialBackend;

/// Per-session serial port state.
pub struct WindowsSerialContext {
    path: String,
    baudrate: u32,
    is_ch32v208: bool,
    handle: Option<HANDLE>,
    reader: Option<WindowsSerialReader>,
    pending: Vec<u8>,
    read_timeout: Duration,
    write_lock: Mutex<()>,
    closed_by_peer: bool,
}

// HANDLE is a kernel handle; Core drives the backend from its session thread.
unsafe impl Send for WindowsSerialContext {}

impl WindowsSerialContext {
    fn lock_writes(&self) -> Option<MutexGuard<'_, ()>> {
        self.write_lock.lock().ok()
    }

    fn install_handle(&mut self, handle: HANDLE) -> Status {
        let Some(reader) = spawn_serial_reader(handle) else {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Status::Io;
        };
        self.handle = Some(handle);
        self.reader = Some(reader);
        self.pending.clear();
        self.closed_by_peer = false;
        Status::Ok
    }

    fn close_handle(&mut self) {
        if let Some(mut reader) = self.reader.take() {
            reader.stop();
        }
        if let Some(handle) = self.handle.take() {
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
        self.pending.clear();
        self.closed_by_peer = false;
    }

    fn disconnected(&self) -> bool {
        self.closed_by_peer
            || self
                .reader
                .as_ref()
                .is_some_and(WindowsSerialReader::is_disconnected)
    }
}

impl SerialBackend for WindowsSerialBackend {
    type Context = WindowsSerialContext;

    fn create_context(&self, device: &DeviceInfo) -> Option<Self::Context> {
        let path = normalize_serial_path(&device.serial_path())?;
        let is_ch32v208 = device.vendor_id() == CH32V208_VID && device.product_id() == CH32V208_PID;
        Some(WindowsSerialContext {
            path,
            baudrate: resolve_baudrate(device),
            is_ch32v208,
            handle: None,
            reader: None,
            pending: Vec::new(),
            read_timeout: SERIAL_READ_TIMEOUT,
            write_lock: Mutex::new(()),
            closed_by_peer: false,
        })
    }

    fn destroy_context(&self, mut context: Self::Context) {
        context.close_handle();
    }

    fn open(&self, context: &mut Self::Context) -> Status {
        if context.handle.is_some() {
            return Status::Ok;
        }
        let handle = match open_serial_handle(&context.path, context.baudrate) {
            Ok(handle) => handle,
            Err(status) => return status,
        };
        if !context.is_ch32v208 {
            return context.install_handle(handle);
        }
        if probe_ch32v208_with_retries(handle, 2) {
            return context.install_handle(handle);
        }
        // Same firmware recovery as macOS: send 0x31 SYSTEM_RESET, wait for
        // re-enumeration, reopen and probe again.
        let _ = write_all_handle(handle, &CH9329_SYSTEM_RESET);
        unsafe {
            let _ = CloseHandle(handle);
        }
        if !wait_for_serial_node(&context.path) {
            return Status::Timeout;
        }
        let handle = match open_serial_handle(&context.path, context.baudrate) {
            Ok(handle) => handle,
            Err(status) => return status,
        };
        if !probe_ch32v208_with_retries(handle, 5) {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return Status::Timeout;
        }
        context.install_handle(handle)
    }

    fn close(&self, context: &mut Self::Context) -> Status {
        context.close_handle();
        Status::Ok
    }

    fn read(&self, context: &mut Self::Context, buffer: &mut [u8]) -> Result<usize, Status> {
        if context.handle.is_none() {
            return Err(Status::Uninitialized);
        }
        if buffer.is_empty() {
            return Ok(0);
        }
        let Some(reader) = context.reader.as_ref() else {
            return Err(Status::Uninitialized);
        };
        if context.pending.is_empty() {
            match reader.rx.recv_timeout(context.read_timeout) {
                Ok(WinReadEvent::Data(bytes)) => context.pending.extend_from_slice(&bytes),
                Ok(WinReadEvent::Closed(status)) => {
                    context.closed_by_peer = true;
                    return Err(status);
                }
                Err(RecvTimeoutError::Timeout) => return Err(Status::Timeout),
                Err(RecvTimeoutError::Disconnected) => {
                    context.closed_by_peer = true;
                    return Err(Status::Io);
                }
            }
        }
        // Coalesce chunks arriving within the frame idle gap so callers get a
        // complete response in one read.
        while context.pending.len() < buffer.len() {
            match reader.rx.recv_timeout(SERIAL_FRAME_IDLE) {
                Ok(WinReadEvent::Data(bytes)) => context.pending.extend_from_slice(&bytes),
                Ok(WinReadEvent::Closed(_)) => {
                    context.closed_by_peer = true;
                    break;
                }
                Err(_) => break,
            }
        }
        let count = context.pending.len().min(buffer.len());
        buffer[..count].copy_from_slice(&context.pending[..count]);
        context.pending.drain(..count);
        serial_trace(&format!(
            "read out cap={} count={} bytes={:02x?} pending_left={}",
            buffer.len(),
            count,
            &buffer[..count],
            context.pending.len()
        ));
        Ok(count)
    }

    fn write(&self, context: &mut Self::Context, data: &[u8]) -> Status {
        let Some(handle) = context.handle else {
            return Status::Uninitialized;
        };
        if context.disconnected() {
            return Status::Io;
        }
        serial_trace(&format!("write len={} bytes={:02x?}", data.len(), data));
        let result = {
            let Some(_guard) = context.lock_writes() else {
                return Status::Io;
            };
            write_all_handle(handle, data)
        };
        serial_trace(&format!("write result={result:?}"));
        match result {
            Ok(()) => Status::Ok,
            Err(status) => {
                context.closed_by_peer = true;
                status
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serial_reader_thread_forwards_pipe_data_and_close() {
        use ::windows::Win32::System::Pipes::CreatePipe;
        unsafe {
            let mut read = HANDLE(std::ptr::null_mut());
            let mut write = HANDLE(std::ptr::null_mut());
            CreatePipe(&mut read, &mut write, None, 0).expect("pipe");
            let mut reader = spawn_serial_reader(read).expect("reader thread");
            let payload = b"hello";
            let mut written = 0u32;
            WriteFile(write, Some(payload), Some(&mut written), None).expect("write");
            assert_eq!(written as usize, payload.len());
            match reader.rx.recv_timeout(Duration::from_secs(2)) {
                Ok(WinReadEvent::Data(bytes)) => assert_eq!(bytes, payload),
                other => panic!(
                    "expected data event, got {:?}",
                    other.err().map(|_| "timeout/disconnected")
                ),
            }
            assert!(!reader.is_disconnected());
            let _ = CloseHandle(write);
            match reader.rx.recv_timeout(Duration::from_secs(2)) {
                Ok(WinReadEvent::Closed(status)) => assert_eq!(status, Status::Io),
                _ => panic!("expected closed event after pipe close"),
            }
            assert!(reader.is_disconnected());
            reader.stop();
            let _ = CloseHandle(read);
        }
    }

    #[test]
    fn serial_path_normalization_and_com_parsing() {
        assert_eq!(
            normalize_serial_path("COM15").as_deref(),
            Some(r"\\.\COM15")
        );
        assert_eq!(
            normalize_serial_path(" com7 ").as_deref(),
            Some(r"\\.\COM7")
        );
        assert_eq!(
            normalize_serial_path(r"\\.\COM15").as_deref(),
            Some(r"\\.\COM15")
        );
        assert_eq!(
            normalize_serial_path(r"\\?\usb#vid_1a86&pid_fe0c#x").as_deref(),
            Some(r"\\?\usb#vid_1a86&pid_fe0c#x")
        );
        assert_eq!(normalize_serial_path("COM"), None);
        assert_eq!(normalize_serial_path("/dev/cu.usbmodem1"), None);
        assert_eq!(
            parse_com_port_name("USB 串行设备 (COM15)").as_deref(),
            Some("COM15")
        );
        assert_eq!(parse_com_port_name("COM3").as_deref(), Some("COM3"));
        assert_eq!(
            parse_com_port_name("Standard Serial over Bluetooth (COM12)").as_deref(),
            Some("COM12")
        );
        assert_eq!(parse_com_port_name("USB Serial Device"), None);
    }

    #[test]
    fn builds_serial_descriptors_from_interface_fixtures() {
        let usb_path = r"\\?\usb#vid_1a86&pid_fe0c&mi_00#7&2f4c1b3a&0&0000#{86e0d1e0-8089-11d0-9ce4-08003e301f73}";
        let descriptor = serial_descriptor_from_parts(Some("COM15"), None, usb_path, None, None)
            .expect("path fallback");
        assert_eq!(descriptor.path, r"\\.\COM15");
        assert_eq!(descriptor.vendor_id, Some(0x1A86));
        assert_eq!(descriptor.product_id, Some(0xFE0C));

        let descriptor = serial_descriptor_from_parts(
            None,
            Some("USB 串行设备 (COM15)"),
            usb_path,
            Some(0x345F),
            Some(0x2132),
        )
        .expect("friendly fallback");
        assert_eq!(descriptor.path, r"\\.\COM15");
        assert_eq!(descriptor.vendor_id, Some(0x345F));
        assert_eq!(descriptor.product_id, Some(0x2132));

        let acpi = serial_descriptor_from_parts(
            Some("COM1"),
            None,
            r"\\?\acpi#pnp0501#1#{86e0d1e0-8089-11d0-9ce4-08003e301f73}",
            None,
            None,
        )
        .expect("non-usb");
        assert_eq!(acpi.path, r"\\.\COM1");
        assert_eq!(acpi.vendor_id, None);
        assert_eq!(acpi.product_id, None);

        assert!(serial_descriptor_from_parts(
            None,
            Some("USB Serial Device"),
            usb_path,
            None,
            None
        )
        .is_none());
        assert!(serial_descriptor_from_parts(Some("LPT1"), None, usb_path, None, None).is_none());
    }

    #[test]
    fn dcb_configuration_is_8n1_no_flow_control() {
        let mut dcb = DCB::default();
        configure_dcb_fields(&mut dcb, 115200);
        assert_eq!(dcb.DCBlength, size_of::<DCB>() as u32);
        assert_eq!(dcb.BaudRate, 115200);
        assert_eq!(dcb.ByteSize, 8);
        assert_eq!(dcb.Parity, NOPARITY);
        assert_eq!(dcb.StopBits, ONESTOPBIT);
        assert!(dcb._bitfield & DCB_F_BINARY != 0);
        assert!(dcb._bitfield & DCB_F_OUTXCTSFLOW == 0);
        assert!(dcb._bitfield & DCB_F_OUTXDSRFLOW == 0);
        assert!(dcb._bitfield & DCB_F_OUTX == 0);
        assert!(dcb._bitfield & DCB_F_INX == 0);
        assert!(dcb._bitfield & DCB_F_ABORTONERROR == 0);
    }

    #[test]
    fn baudrate_and_error_mapping() {
        let mut device = DeviceInfo::new();
        assert_eq!(resolve_baudrate(&device), SERIAL_FALLBACK_BAUDRATE);
        device.set_vendor_product(0x1a86, 0x7523);
        assert_eq!(resolve_baudrate(&device), 9600);
        device.set_default_baudrate(115200);
        assert_eq!(resolve_baudrate(&device), 115200);
        device.set_default_baudrate(12345);
        assert_eq!(resolve_baudrate(&device), 9600);
        let mut ch32 = DeviceInfo::new();
        ch32.set_vendor_product(CH32V208_VID, CH32V208_PID);
        assert_eq!(resolve_baudrate(&ch32), 115200);
        ch32.set_default_baudrate(9600);
        assert_eq!(resolve_baudrate(&ch32), 9600);

        assert_eq!(open_error_status(ERROR_FILE_NOT_FOUND.0), Status::NotFound);
        assert_eq!(
            open_error_status(ERROR_DEVICE_NOT_CONNECTED.0),
            Status::NotFound
        );
        assert_eq!(open_error_status(ERROR_ACCESS_DENIED.0), Status::Busy);
        assert_eq!(open_error_status(ERROR_SHARING_VIOLATION.0), Status::Busy);
        assert_eq!(open_error_status(ERROR_TIMEOUT.0), Status::Timeout);
        assert_eq!(open_error_status(9999), Status::Io);
        assert_eq!(io_error_status(ERROR_TIMEOUT.0), Status::Timeout);
        assert_eq!(io_error_status(31), Status::Io);
    }

    #[test]
    fn ch9329_frames_checksum_and_reply_parsing() {
        assert_eq!(
            ch9329_checksum(&CH9329_USB_SWITCH_QUERY[..10]),
            CH9329_USB_SWITCH_QUERY[10]
        );
        assert_eq!(
            ch9329_checksum(&CH9329_SYSTEM_RESET[..5]),
            CH9329_SYSTEM_RESET[5]
        );
        let boot = [
            0x57, 0xAB, 0x00, 0x81, 0x08, 0x01, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x92,
        ];
        let reply = [0x57, 0xAB, 0x00, 0x97, 0x01, 0x01, 0x9B];
        let mut stream = vec![0x00, 0xFF];
        stream.extend_from_slice(&boot);
        stream.extend_from_slice(&reply);
        assert_eq!(find_usb_switch_reply(&boot), None);
        assert_eq!(find_usb_switch_reply(&reply[..6]), None);
        assert_eq!(find_usb_switch_reply(&stream), Some(0x01));
        let bad = [0x57, 0xAB, 0x00, 0x97, 0x01, 0x01, 0x00];
        let good = [0x57, 0xAB, 0x00, 0x97, 0x01, 0x00, 0x9A];
        let mut stream = bad.to_vec();
        stream.extend_from_slice(&good);
        assert_eq!(find_usb_switch_reply(&stream), Some(0x00));
    }
}
