//! Linux host backends: sysfs enumeration, hidraw feature reports and POSIX
//! serial ports.
//!
//! - HID: `/sys/class/hidraw/hidraw*` devices are enumerated from their
//!   `device/uevent` (`HID_ID`, `HID_NAME`, `HID_PHYS`, `HID_UNIQ`) and report
//!   descriptor; feature reports use the `HIDIOCGFEATURE`/`HIDIOCSFEATURE`
//!   ioctls. The hidraw wire buffer always starts with the report ID byte
//!   (0 for unnumbered reports) followed by the report payload.
//! - Serial: `/dev/ttyUSB*` and `/dev/ttyACM*` are paired with their USB
//!   ancestor (`idVendor`/`idProduct`) through sysfs and driven with POSIX
//!   termios plus a background reader thread.
//!
//! A HID locator (`DeviceInfo::hid_path`) is the `/dev/hidrawN` path.

use std::collections::BTreeMap;
use std::ffi::{c_int, c_void, CString};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use openterface_kvm_essential_core::{
    register_backends, BackendRegistration, DeviceInfo, HidBackend, SerialBackend, SerialChipKind,
    Status,
};

use crate::hid_report::parse_feature_report_sizes;
use crate::match_rules::{HidInterface, SerialPortDescriptor};

pub const BACKEND_NAME: &str = "hidraw+posix";

// ── sysfs helpers ────────────────────────────────────────────────────────

/// Walk up from `start` (usually a device/interface sysfs path) to the first
/// directory carrying `idVendor`/`idProduct`.
///
/// Returns `(vendor_id, product_id, devpath)` where `devpath` is the USB port
/// path such as `"2.1"` (empty when the sysfs node has no `devpath`).
pub(crate) fn usb_device_ancestor(start: &Path) -> Option<(u16, u16, String)> {
    let canonical = fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    let mut current = canonical.as_path();
    for _ in 0..12 {
        let vendor = fs::read_to_string(current.join("idVendor")).ok();
        let product = fs::read_to_string(current.join("idProduct")).ok();
        if let (Some(vendor), Some(product)) = (vendor, product) {
            let vid = u16::from_str_radix(vendor.trim(), 16).ok();
            let pid = u16::from_str_radix(product.trim(), 16).ok();
            if let (Some(vid), Some(pid)) = (vid, pid) {
                let devpath = fs::read_to_string(current.join("devpath"))
                    .map(|text| text.trim().to_string())
                    .unwrap_or_default();
                return Some((vid, pid, devpath));
            }
        }
        match current.parent() {
            Some(parent) if parent != current => current = parent,
            _ => break,
        }
    }
    None
}

/// Parse a sysfs `uevent` file (`KEY=VALUE` lines) into a map.
fn parse_uevent(text: &str) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim_end_matches(['\r', '\n']);
        if let Some((key, value)) = line.split_once('=') {
            fields.insert(key.trim().to_string(), value.to_string());
        }
    }
    fields
}

/// Parse a `HID_ID` uevent value such as `0003:0000534D:00002109` into
/// `(vendor_id, product_id)` (low 16 bits of the 32-bit ids).
fn parse_hid_id(value: &str) -> Option<(u16, u16)> {
    let mut parts = value.trim().split(':');
    let _bus = parts.next()?;
    let vendor = parts.next()?;
    let product = parts.next()?;
    let parse = |text: &str| -> Option<u16> {
        let trimmed = text
            .trim()
            .trim_start_matches("0x")
            .trim_start_matches("0X");
        u32::from_str_radix(trimmed, 16).ok().map(|raw| raw as u16)
    };
    Some((parse(vendor)?, parse(product)?))
}

/// Extract the primary `(usage_page, usage)` from a HID report descriptor.
///
/// Only the first global Usage Page and first local Usage are used; this is
/// enough to recognise the vendor-defined `0xFF00` register interface.
fn parse_descriptor_usage(descriptor: &[u8]) -> (u16, u16) {
    let mut usage_page = 0u16;
    let mut usage: Option<u16> = None;
    let mut index = 0usize;
    while index < descriptor.len() {
        let prefix = descriptor[index];
        index += 1;
        if prefix == 0xFE {
            // Long item: data size byte followed by data.
            if index >= descriptor.len() {
                break;
            }
            let data_size = descriptor[index] as usize;
            index += 1;
            if index + data_size > descriptor.len() {
                break;
            }
            index += data_size;
            continue;
        }
        let size = match prefix & 0x03 {
            0 => 0usize,
            1 => 1,
            2 => 2,
            _ => 4,
        };
        if index + size > descriptor.len() {
            break;
        }
        let mut value = 0u32;
        for offset in 0..size {
            value |= (descriptor[index + offset] as u32) << (8 * offset);
        }
        index += size;
        let item_type = (prefix >> 2) & 0x03;
        let tag = prefix >> 4;
        if item_type == 1 && tag == 0 {
            usage_page = (value & 0xFFFF) as u16;
        } else if item_type == 2 && tag == 0 && usage.is_none() && value <= 0xFFFF {
            usage = Some(value as u16);
        }
        if usage_page != 0 && usage.is_some() {
            break;
        }
    }
    (usage_page, usage.unwrap_or(0))
}

/// Read the HID report descriptor for `/dev/hidrawN` from sysfs.
fn read_report_descriptor(hidraw_path: &str) -> Vec<u8> {
    let name = Path::new(hidraw_path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if name.is_empty() {
        return Vec::new();
    }
    fs::read(format!("/sys/class/hidraw/{name}/device/report_descriptor")).unwrap_or_default()
}

// ── HID enumeration ──────────────────────────────────────────────────────

/// Enumerate `/sys/class/hidraw/hidraw*` devices as matching-rule inputs.
///
/// `path` is the `/dev/hidrawN` device node; `location` stays 0 because
/// Linux USB devpaths (`"2.1"`) are not numeric location ids.
pub fn enumerate_hid_interfaces() -> Vec<HidInterface> {
    let mut interfaces = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/hidraw") else {
        return interfaces;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let dir = entry.path();
        let uevent = fs::read_to_string(dir.join("device/uevent")).unwrap_or_default();
        let fields = parse_uevent(&uevent);
        let Some((vendor_id, product_id)) =
            fields.get("HID_ID").and_then(|value| parse_hid_id(value))
        else {
            continue;
        };
        let descriptor = fs::read(dir.join("device/report_descriptor")).unwrap_or_default();
        let (usage_page, usage) = parse_descriptor_usage(&descriptor);
        let phys = fields.get("HID_PHYS").map(String::as_str).unwrap_or("");
        let transport = if phys.starts_with("usb-") {
            "USB".to_string()
        } else if phys.starts_with("bluetooth") {
            "Bluetooth".to_string()
        } else {
            String::new()
        };
        let serial_number = fields
            .get("HID_UNIQ")
            .map(|value| value.trim().to_string())
            .filter(|value| !value.chars().all(|c| c == '?'))
            .unwrap_or_default();
        interfaces.push(HidInterface {
            vendor_id,
            product_id,
            location: 0,
            usage_page,
            usage,
            product: fields.get("HID_NAME").cloned().unwrap_or_default(),
            manufacturer: String::new(),
            serial_number,
            transport,
            path: format!("/dev/{name}"),
        });
    }
    interfaces.sort_by(|a, b| {
        (a.vendor_id, a.product_id, a.usage_page, a.path.clone()).cmp(&(
            b.vendor_id,
            b.product_id,
            b.usage_page,
            b.path.clone(),
        ))
    });
    interfaces
}

fn hid_trace(message: &str) {
    if std::env::var_os("OPENTERFACE_KVM_ESSENTIAL_HID_TRACE").is_some() {
        eprintln!("[openterface-hid] {message}");
    }
}

// ── hidraw ioctls ────────────────────────────────────────────────────────

/// `_IOC(dir, type, nr, size)` on Linux (`asm-generic/ioctl.h`).
const fn linux_ioc(dir: u64, kind: u8, nr: u8, size: usize) -> u64 {
    (dir << 30) | ((kind as u64) << 8) | (nr as u64) | ((size as u64) << 16)
}

/// `HIDIOCGFEATURE(len)` = `_IOC(_IOC_READ|_IOC_WRITE, 'H', 0x07, len)`.
fn hid_ioc_gfeature(len: usize) -> u64 {
    linux_ioc(3, b'H', 0x07, len)
}

/// `HIDIOCSFEATURE(len)` = `_IOC(_IOC_READ|_IOC_WRITE, 'H', 0x06, len)`.
fn hid_ioc_sfeature(len: usize) -> u64 {
    linux_ioc(3, b'H', 0x06, len)
}

fn hidraw_error_status(errno: c_int) -> Status {
    match errno {
        libc::ENOENT | libc::ENODEV | libc::ENXIO => Status::NotFound,
        libc::EACCES | libc::EPERM | libc::EBUSY => Status::Busy,
        libc::EINVAL => Status::InvalidArgument,
        libc::ETIMEDOUT => Status::Timeout,
        _ => Status::Io,
    }
}

/// Total report length including the report ID byte per report ID.
///
/// `parse_feature_report_sizes` reports the payload size for unnumbered
/// reports (report ID 0) and the total size (ID byte included) for numbered
/// reports; hidraw always expects the report ID byte on the wire, so
/// unnumbered reports occupy one extra byte.
fn hidraw_wire_len(report_id: u8, sizes: &BTreeMap<u8, usize>) -> Option<usize> {
    if sizes.is_empty() {
        return None;
    }
    let expected = *sizes.get(&report_id)?;
    Some(if report_id == 0 {
        expected + 1
    } else {
        expected
    })
}

/// Align a Core feature-report request to the hidraw wire layout.
///
/// Unlike IOKit/Win32, hidraw expects the report ID byte at `buffer[0]` even
/// for unnumbered reports (report ID 0), so Core's buffer is kept as-is and
/// padded/truncated to the descriptor's total report size.
fn prepare_hidraw_report(report: &[u8], sizes: &BTreeMap<u8, usize>) -> Result<Vec<u8>, Status> {
    let Some(&report_id) = report.first() else {
        return Err(Status::InvalidArgument);
    };
    let Some(wire_len) = hidraw_wire_len(report_id, sizes) else {
        if sizes.is_empty() {
            return Ok(report.to_vec());
        }
        return Err(Status::InvalidArgument);
    };
    let mut normalized = vec![0u8; wire_len];
    let copy = report.len().min(wire_len);
    normalized[..copy].copy_from_slice(&report[..copy]);
    Ok(normalized)
}

/// Validate Core's get-feature buffer and compute the hidraw wire length.
fn plan_hidraw_get(buffer: &[u8], sizes: &BTreeMap<u8, usize>) -> Result<Option<usize>, Status> {
    let Some(&report_id) = buffer.first() else {
        return Err(Status::InvalidArgument);
    };
    if sizes.is_empty() {
        return Ok(None);
    }
    hidraw_wire_len(report_id, sizes)
        .map(Some)
        .ok_or(Status::InvalidArgument)
}

/// Linux hidraw HID feature-report backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxHidBackend;

/// Per-session hidraw device handle.
pub struct LinuxHidContext {
    path: String,
    fd: Option<c_int>,
    feature_report_sizes: BTreeMap<u8, usize>,
}

impl LinuxHidContext {
    fn close_fd(&mut self) {
        if let Some(fd) = self.fd.take() {
            unsafe {
                libc::close(fd);
            }
        }
    }
}

impl HidBackend for LinuxHidBackend {
    type Context = LinuxHidContext;

    fn create_context(&self, device: &DeviceInfo) -> Option<Self::Context> {
        let interfaces = enumerate_hid_interfaces();
        let selected = crate::find_hid_interface(
            &interfaces,
            device.vendor_id(),
            device.product_id(),
            &device.hid_path(),
        )?;
        let descriptor = read_report_descriptor(&selected.path);
        let feature_report_sizes = parse_feature_report_sizes(&descriptor);
        hid_trace(&format!(
            "context path={} descriptor_len={} feature_sizes={:?}",
            selected.path,
            descriptor.len(),
            feature_report_sizes
        ));
        Some(LinuxHidContext {
            path: selected.path.clone(),
            fd: None,
            feature_report_sizes,
        })
    }

    fn destroy_context(&self, mut context: Self::Context) {
        context.close_fd();
    }

    fn open(&self, context: &mut Self::Context) -> Status {
        if context.fd.is_some() {
            return Status::Ok;
        }
        let Ok(c_path) = CString::new(context.path.as_str()) else {
            return Status::InvalidArgument;
        };
        let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_CLOEXEC) };
        if fd < 0 {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            hid_trace(&format!("open failed path={} errno={errno}", context.path));
            return hidraw_error_status(errno);
        }
        context.fd = Some(fd);
        Status::Ok
    }

    fn close(&self, context: &mut Self::Context) -> Status {
        context.close_fd();
        Status::Ok
    }

    fn send_feature_report(&self, context: &mut Self::Context, report: &[u8]) -> Status {
        let Some(fd) = context.fd else {
            return Status::Uninitialized;
        };
        if report.is_empty() {
            return Status::InvalidArgument;
        }
        let report_id_byte = report[0];
        let wire = match prepare_hidraw_report(report, &context.feature_report_sizes) {
            Ok(wire) => wire,
            Err(status) => {
                hid_trace(&format!(
                    "set_report id=0x{report_id_byte:02x} len={} rejected (not in report descriptor)",
                    report.len()
                ));
                return status;
            }
        };
        if wire.len() != report.len() {
            hid_trace(&format!(
                "set_report id=0x{report_id_byte:02x} normalized len {} -> {}",
                report.len(),
                wire.len()
            ));
        }
        let result = unsafe { libc::ioctl(fd, hid_ioc_sfeature(wire.len()) as _, wire.as_ptr()) };
        if result < 0 {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            hid_trace(&format!(
                "set_report id=0x{report_id_byte:02x} len={} failed errno={errno}",
                wire.len()
            ));
            return hidraw_error_status(errno);
        }
        hid_trace(&format!(
            "set_report id=0x{report_id_byte:02x} len={} ok",
            wire.len()
        ));
        Status::Ok
    }

    fn get_feature_report(
        &self,
        context: &mut Self::Context,
        buffer: &mut [u8],
    ) -> Result<usize, Status> {
        let Some(fd) = context.fd else {
            return Err(Status::Uninitialized);
        };
        if buffer.is_empty() {
            return Err(Status::InvalidArgument);
        }
        let report_id_byte = buffer[0];
        let wire_len = match plan_hidraw_get(buffer, &context.feature_report_sizes) {
            Ok(Some(wire_len)) => wire_len,
            Ok(None) => buffer.len(),
            Err(status) => {
                hid_trace(&format!(
                    "get_report id=0x{report_id_byte:02x} len={} rejected (not in report descriptor)",
                    buffer.len()
                ));
                return Err(status);
            }
        };
        let mut wire = vec![0u8; wire_len];
        wire[0] = report_id_byte;
        let result =
            unsafe { libc::ioctl(fd, hid_ioc_gfeature(wire.len()) as _, wire.as_mut_ptr()) };
        if result < 0 {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            hid_trace(&format!(
                "get_report id=0x{report_id_byte:02x} len={} failed errno={errno}",
                wire.len()
            ));
            return Err(hidraw_error_status(errno));
        }
        hid_trace(&format!(
            "get_report id=0x{report_id_byte:02x} len={} ok",
            wire.len()
        ));
        let count = wire.len().min(buffer.len());
        buffer[..count].copy_from_slice(&wire[..count]);
        Ok(count)
    }
}

// ── Serial backend (POSIX termios) ───────────────────────────────────────

/// Default read timeout waiting for the first response byte.
const SERIAL_READ_TIMEOUT: Duration = Duration::from_millis(1500);
/// Idle gap used to decide a response frame is complete.
const SERIAL_FRAME_IDLE: Duration = Duration::from_millis(60);
/// Timeout for a blocking write.
const SERIAL_WRITE_TIMEOUT: Duration = Duration::from_millis(1000);
/// Poll interval of the background reader thread; bounds how long `close`
/// waits for the reader to observe its stop flag.
const SERIAL_READER_POLL: Duration = Duration::from_millis(50);
/// Fallback baudrate when neither the device nor the chip specifies one.
const SERIAL_FALLBACK_BAUDRATE: u32 = 9600;
/// CH32V208 USB IDs (KVM-GO serial/control chip).
const CH32V208_VID: u16 = 0x1a86;
const CH32V208_PID: u16 = 0xfe0c;

/// Read-only CH9329 USB role query (`0x17`, query mode).
const CH9329_USB_SWITCH_QUERY: [u8; 11] = [
    0x57, 0xAB, 0x00, 0x17, 0x05, 0x00, 0x00, 0x00, 0x00, 0x03, 0x21,
];
/// CH9329 system reset (`0x31`, empty payload). Reboots the CH32V208.
const CH9329_SYSTEM_RESET: [u8; 6] = [0x57, 0xAB, 0x00, 0x31, 0x00, 0x33];
/// Open-time probe window per attempt.
const SERIAL_PROBE_TIMEOUT: Duration = Duration::from_millis(600);
/// How long to wait for the port node to vanish and come back after reset.
const SERIAL_REENUM_TIMEOUT: Duration = Duration::from_secs(10);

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
            return None; // incomplete frame in the buffer so far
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

/// One event delivered by the background reader thread.
enum ReadEvent {
    Data(Vec<u8>),
    Closed(Status),
}

/// Background reader state owned by [`LinuxSerialContext`].
struct SerialReader {
    rx: Receiver<ReadEvent>,
    stop: Arc<AtomicBool>,
    disconnected: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl SerialReader {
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

/// Poll `fd` and forward bytes to the channel until stopped, EOF/HUP or error.
fn serial_reader_loop(
    fd: c_int,
    tx: Sender<ReadEvent>,
    stop: Arc<AtomicBool>,
    disconnected: Arc<AtomicBool>,
) {
    let mut buffer = [0u8; 256];
    let poll_ms = SERIAL_READER_POLL.as_millis() as c_int;
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let mut pollfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pollfd, 1, poll_ms) };
        if ready == 0 {
            continue;
        }
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            disconnected.store(true, Ordering::SeqCst);
            let _ = tx.send(ReadEvent::Closed(Status::Io));
            break;
        }
        let hangup = pollfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0;
        if pollfd.revents & libc::POLLIN == 0 && !hangup {
            continue;
        }
        let read = unsafe { libc::read(fd, buffer.as_mut_ptr() as *mut c_void, buffer.len()) };
        if read > 0 {
            if tx
                .send(ReadEvent::Data(buffer[..read as usize].to_vec()))
                .is_err()
            {
                break;
            }
            continue;
        }
        if read == 0 {
            if hangup {
                disconnected.store(true, Ordering::SeqCst);
                let _ = tx.send(ReadEvent::Closed(Status::Io));
                break;
            }
            // VMIN=0/VTIME=0 returns 0 when no bytes are pending.
            continue;
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) | Some(libc::EAGAIN) => continue,
            _ => {
                disconnected.store(true, Ordering::SeqCst);
                let _ = tx.send(ReadEvent::Closed(Status::Io));
                break;
            }
        }
    }
}

fn spawn_serial_reader(fd: c_int) -> Option<SerialReader> {
    let (tx, rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let disconnected = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let thread_disconnected = Arc::clone(&disconnected);
    let handle = std::thread::Builder::new()
        .name("openterface-serial-reader".into())
        .spawn(move || serial_reader_loop(fd, tx, thread_stop, thread_disconnected))
        .ok()?;
    Some(SerialReader {
        rx,
        stop,
        disconnected,
        thread: Some(handle),
    })
}

/// Write all bytes to a non-blocking fd, retrying on EINTR/EAGAIN.
fn write_all_fd(fd: c_int, data: &[u8]) -> bool {
    let mut offset = 0usize;
    while offset < data.len() {
        let written = unsafe {
            libc::write(
                fd,
                data[offset..].as_ptr() as *const c_void,
                data.len() - offset,
            )
        };
        if written > 0 {
            offset += written as usize;
            continue;
        }
        let error = std::io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => continue,
            Some(libc::EAGAIN) => {
                if !wait_writable(fd, SERIAL_WRITE_TIMEOUT) {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

/// Map an `open(2)` errno to a Core status so callers can tell a missing
/// port from one that is busy or not accessible.
fn open_error_status(errno: c_int) -> Status {
    match errno {
        libc::ENOENT | libc::ENODEV | libc::ENXIO => Status::NotFound,
        libc::EACCES | libc::EPERM | libc::EBUSY => Status::Busy,
        libc::ETIMEDOUT => Status::Timeout,
        _ => Status::Io,
    }
}

/// Pick the baudrate for a device: explicit device hint, then chip default,
/// then 9600, skipping rates the POSIX termios table cannot represent.
fn resolve_baudrate(device: &DeviceInfo) -> u32 {
    let chip = SerialChipKind::from_vid_pid(device.vendor_id(), device.product_id());
    let candidates = [
        device.default_baudrate(),
        chip.default_baudrate(),
        SERIAL_FALLBACK_BAUDRATE,
    ];
    candidates
        .into_iter()
        .find(|baudrate| *baudrate != 0 && baud_to_speed(*baudrate).is_some())
        .unwrap_or(SERIAL_FALLBACK_BAUDRATE)
}

fn open_serial_fd(path: &str, baudrate: u32) -> Result<c_int, Status> {
    let Ok(c_path) = CString::new(path) else {
        return Err(Status::InvalidArgument);
    };
    let flags = libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK | libc::O_CLOEXEC;
    let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
    if fd < 0 {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        return Err(open_error_status(errno));
    }
    // CDC-ACM firmware can reset when DTR is asserted on open; deassert
    // before touching termios and again after configuration.
    clear_dtr(fd);
    if configure_serial(fd, baudrate) != 0 {
        unsafe {
            libc::close(fd);
        }
        return Err(Status::Io);
    }
    clear_dtr(fd);
    unsafe {
        libc::tcflush(fd, libc::TCIOFLUSH);
    }
    Ok(fd)
}

/// Send one `0x17` query and wait for its `0x97` reply. Boot `GET_INFO`
/// frames queued before the reply are skipped. On success any trailing
/// readable bytes are drained so the next command starts clean.
fn probe_ch32v208(fd: c_int, timeout: Duration) -> bool {
    if !write_all_fd(fd, &CH9329_USB_SWITCH_QUERY) {
        return false;
    }
    let deadline = std::time::Instant::now() + timeout;
    let mut accumulator = Vec::new();
    let mut buffer = [0u8; 64];
    while std::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if !wait_readable(fd, remaining.min(Duration::from_millis(100))) {
            continue;
        }
        let read = unsafe { libc::read(fd, buffer.as_mut_ptr() as *mut c_void, buffer.len()) };
        if read > 0 {
            accumulator.extend_from_slice(&buffer[..read as usize]);
            if find_usb_switch_reply(&accumulator).is_some() {
                // Drain any extra frames already queued in the tty buffer.
                while wait_readable(fd, Duration::from_millis(40)) {
                    let extra =
                        unsafe { libc::read(fd, buffer.as_mut_ptr() as *mut c_void, buffer.len()) };
                    if extra <= 0 {
                        break;
                    }
                }
                return true;
            }
        } else if read < 0 {
            let error = std::io::Error::last_os_error();
            if !matches!(error.raw_os_error(), Some(libc::EINTR) | Some(libc::EAGAIN)) {
                return false;
            }
        }
    }
    false
}

fn probe_ch32v208_with_retries(fd: c_int, attempts: usize) -> bool {
    for attempt in 0..attempts {
        if probe_ch32v208(fd, SERIAL_PROBE_TIMEOUT) {
            return true;
        }
        if attempt + 1 < attempts {
            std::thread::sleep(Duration::from_millis(150));
        }
    }
    false
}

/// Wait for the CH32V208 to re-enumerate after a `0x31` system reset.
fn wait_for_serial_node(path: &str) -> bool {
    let node = std::path::Path::new(path);
    let vanish_deadline = std::time::Instant::now() + Duration::from_secs(2);
    let mut vanished = false;
    while std::time::Instant::now() < vanish_deadline {
        if !node.exists() {
            vanished = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if !vanished {
        return true;
    }
    let deadline = std::time::Instant::now() + SERIAL_REENUM_TIMEOUT;
    while std::time::Instant::now() < deadline {
        if node.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

/// Linux POSIX serial backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxSerialBackend;

/// Per-session serial port state.
pub struct LinuxSerialContext {
    path: String,
    baudrate: u32,
    is_ch32v208: bool,
    fd: Option<c_int>,
    reader: Option<SerialReader>,
    pending: Vec<u8>,
    read_timeout: Duration,
    write_lock: Mutex<()>,
    closed_by_peer: bool,
}

impl LinuxSerialContext {
    fn shutdown(&mut self) {
        if let Some(mut reader) = self.reader.take() {
            reader.stop();
        }
        if let Some(fd) = self.fd.take() {
            unsafe {
                libc::close(fd);
            }
        }
        self.pending.clear();
    }

    fn install_fd(&mut self, fd: c_int) -> Status {
        let Some(reader) = spawn_serial_reader(fd) else {
            unsafe {
                libc::close(fd);
            }
            return Status::Io;
        };
        self.fd = Some(fd);
        self.reader = Some(reader);
        self.pending.clear();
        self.closed_by_peer = false;
        Status::Ok
    }

    fn disconnected(&self) -> bool {
        self.closed_by_peer
            || self
                .reader
                .as_ref()
                .is_some_and(SerialReader::is_disconnected)
    }
}

impl SerialBackend for LinuxSerialBackend {
    type Context = LinuxSerialContext;

    fn create_context(&self, device: &DeviceInfo) -> Option<Self::Context> {
        let raw = device.serial_path();
        let path = normalize_serial_path(&raw)?;
        let is_ch32v208 = device.vendor_id() == CH32V208_VID && device.product_id() == CH32V208_PID;
        let baudrate = resolve_baudrate(device);
        Some(LinuxSerialContext {
            path,
            baudrate,
            is_ch32v208,
            fd: None,
            reader: None,
            pending: Vec::new(),
            read_timeout: SERIAL_READ_TIMEOUT,
            write_lock: Mutex::new(()),
            closed_by_peer: false,
        })
    }

    fn destroy_context(&self, mut context: Self::Context) {
        context.shutdown();
    }

    fn open(&self, context: &mut Self::Context) -> Status {
        if context.fd.is_some() {
            return Status::Ok;
        }
        let fd = match open_serial_fd(&context.path, context.baudrate) {
            Ok(fd) => fd,
            Err(status) => return status,
        };
        if !context.is_ch32v208 {
            return context.install_fd(fd);
        }
        // A freshly reset/booted CH32V208 often drops the first command
        // written after tty configuration, so retry the probe once before
        // assuming the ACM IN endpoint is stuck.
        if probe_ch32v208_with_retries(fd, 2) {
            return context.install_fd(fd);
        }
        // Firmware workaround: after cold attach / SET_LINE_CODING
        // cancellation the CH32V208 can leave EP3 IN marked busy forever,
        // swallowing every CH9329 response. The bulk OUT path still works,
        // so send the firmware's real `0x31` SYSTEM_RESET, wait for USB
        // re-enumeration, then reopen and probe again.
        let _ = write_all_fd(fd, &CH9329_SYSTEM_RESET);
        unsafe {
            libc::close(fd);
        }
        if !wait_for_serial_node(&context.path) {
            return Status::Timeout;
        }
        let fd = match open_serial_fd(&context.path, context.baudrate) {
            Ok(fd) => fd,
            Err(status) => return status,
        };
        if !probe_ch32v208_with_retries(fd, 5) {
            unsafe {
                libc::close(fd);
            }
            return Status::Timeout;
        }
        context.install_fd(fd)
    }

    fn close(&self, context: &mut Self::Context) -> Status {
        context.shutdown();
        Status::Ok
    }

    fn read(&self, context: &mut Self::Context, buffer: &mut [u8]) -> Result<usize, Status> {
        if context.fd.is_none() {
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
                Ok(ReadEvent::Data(bytes)) => context.pending.extend_from_slice(&bytes),
                Ok(ReadEvent::Closed(status)) => {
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
        // Coalesce chunks that arrive within one frame idle gap so callers
        // get a complete response in one `read`, as with the old poll loop.
        while context.pending.len() < buffer.len() {
            match reader.rx.recv_timeout(SERIAL_FRAME_IDLE) {
                Ok(ReadEvent::Data(bytes)) => context.pending.extend_from_slice(&bytes),
                Ok(ReadEvent::Closed(_)) => {
                    context.closed_by_peer = true;
                    break;
                }
                Err(_) => break,
            }
        }
        let count = context.pending.len().min(buffer.len());
        buffer[..count].copy_from_slice(&context.pending[..count]);
        context.pending.drain(..count);
        Ok(count)
    }

    fn write(&self, context: &mut Self::Context, data: &[u8]) -> Status {
        let Some(fd) = context.fd else {
            return Status::Uninitialized;
        };
        if context.disconnected() {
            return Status::Io;
        }
        let Ok(_guard) = context.write_lock.lock() else {
            return Status::Io;
        };
        let mut offset = 0usize;
        while offset < data.len() {
            let written = unsafe {
                libc::write(
                    fd,
                    data[offset..].as_ptr() as *const c_void,
                    data.len() - offset,
                )
            };
            if written > 0 {
                offset += written as usize;
                continue;
            }
            if written == 0 {
                return Status::Io;
            }
            let error = std::io::Error::last_os_error();
            match error.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => {
                    if !wait_writable(fd, SERIAL_WRITE_TIMEOUT) {
                        return Status::Timeout;
                    }
                }
                _ => return Status::Io,
            }
        }
        Status::Ok
    }
}

/// Normalize a serial device path (`"ttyUSB0"` -> `/dev/ttyUSB0`).
pub fn normalize_serial_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('/') {
        Some(trimmed.to_string())
    } else {
        Some(format!("/dev/{trimmed}"))
    }
}

/// Enumerate USB-backed serial ports (`/dev/ttyUSB*`, `/dev/ttyACM*`).
///
/// Each port is paired with the `idVendor`/`idProduct` of its USB device
/// ancestor in sysfs so the matching rules can bind it to the companion node.
pub fn enumerate_serial_ports() -> Vec<SerialPortDescriptor> {
    let mut ports = Vec::new();
    let Ok(entries) = fs::read_dir("/sys/class/tty") else {
        return ports;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !(name.starts_with("ttyUSB") || name.starts_with("ttyACM")) {
            continue;
        }
        let device_link = entry.path().join("device");
        let Some((vendor_id, product_id, _devpath)) = usb_device_ancestor(&device_link) else {
            continue;
        };
        ports.push(SerialPortDescriptor {
            path: format!("/dev/{name}"),
            vendor_id: Some(vendor_id),
            product_id: Some(product_id),
            // sysfs devpaths ("1-2.2") are not numeric location ids.
            location: None,
        });
    }
    ports.sort_by(|a, b| a.path.cmp(&b.path));
    ports.dedup_by(|a, b| a.path == b.path);
    ports
}

/// Pick the first `/dev/ttyUSB*` (then `/dev/ttyACM*`) serial node.
pub fn default_serial_port() -> Option<String> {
    let entries = fs::read_dir("/dev").ok()?;
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("ttyUSB") || name.starts_with("ttyACM"))
        .collect();
    names.sort_by(|a, b| {
        let rank = |name: &str| u8::from(!name.starts_with("ttyUSB"));
        (rank(a), a).cmp(&(rank(b), b))
    });
    names.first().map(|name| format!("/dev/{name}"))
}

/// Pulse DTR on a serial device.
pub fn pulse_serial_dtr(path: &str, hold: Duration) -> bool {
    let Some(path) = normalize_serial_path(path) else {
        return false;
    };
    let Ok(c_path) = CString::new(path) else {
        return false;
    };
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_NONBLOCK,
        )
    };
    if fd < 0 {
        return false;
    }
    let asserted = set_dtr(fd, true);
    if asserted {
        std::thread::sleep(hold);
    }
    let deasserted = set_dtr(fd, false);
    unsafe {
        libc::close(fd);
    }
    asserted && deasserted
}

fn baud_to_speed(baudrate: u32) -> Option<libc::speed_t> {
    Some(match baudrate {
        1200 => libc::B1200,
        2400 => libc::B2400,
        4800 => libc::B4800,
        9600 => libc::B9600,
        19200 => libc::B19200,
        38400 => libc::B38400,
        57600 => libc::B57600,
        115200 => libc::B115200,
        230400 => libc::B230400,
        460800 => libc::B460800,
        500000 => libc::B500000,
        576000 => libc::B576000,
        921600 => libc::B921600,
        1000000 => libc::B1000000,
        1152000 => libc::B1152000,
        1500000 => libc::B1500000,
        2000000 => libc::B2000000,
        _ => return None,
    })
}

fn configure_serial(fd: c_int, baudrate: u32) -> c_int {
    let Some(speed) = baud_to_speed(baudrate) else {
        return -1;
    };
    unsafe {
        let mut termios: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut termios) != 0 {
            return -1;
        }
        libc::cfmakeraw(&mut termios);
        termios.c_cflag |= libc::CLOCAL | libc::CREAD;
        termios.c_cflag &= !(libc::PARENB | libc::CSTOPB | libc::CRTSCTS);
        termios.c_cflag &= !libc::CSIZE;
        termios.c_cflag |= libc::CS8;
        termios.c_iflag &= !(libc::IXON | libc::IXOFF | libc::IXANY);
        termios.c_cc[libc::VMIN] = 0;
        termios.c_cc[libc::VTIME] = 0;
        libc::cfsetspeed(&mut termios, speed);
        libc::tcsetattr(fd, libc::TCSANOW, &termios)
    }
}

/// Assert or deassert DTR on `fd`. CDC-ACM firmware can reset when DTR is
/// asserted, so the backend deasserts it before and after configuration.
fn set_dtr(fd: c_int, asserted: bool) -> bool {
    unsafe {
        let bits: c_int = libc::TIOCM_DTR;
        let request = if asserted {
            libc::TIOCMBIS
        } else {
            libc::TIOCMBIC
        };
        libc::ioctl(fd, request, &bits) == 0
    }
}

fn clear_dtr(fd: c_int) {
    let _ = set_dtr(fd, false);
}

fn wait_readable(fd: c_int, timeout: Duration) -> bool {
    let mut pollfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout_ms = timeout.as_millis().min(c_int::MAX as u128) as c_int;
    let result = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
    result > 0 && (pollfd.revents & libc::POLLIN) != 0
}

fn wait_writable(fd: c_int, timeout: Duration) -> bool {
    let mut pollfd = libc::pollfd {
        fd,
        events: libc::POLLOUT,
        revents: 0,
    };
    let timeout_ms = timeout.as_millis().min(c_int::MAX as u128) as c_int;
    let result = unsafe { libc::poll(&mut pollfd, 1, timeout_ms) };
    result > 0 && (pollfd.revents & libc::POLLOUT) != 0
}

/// Register the Linux HID and serial backends with Core.
pub fn register() -> openterface_kvm_essential_core::CoreResult<&'static str> {
    let _registration: BackendRegistration =
        register_backends(LinuxHidBackend, LinuxSerialBackend)?;
    Ok(BACKEND_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mini_kvm_descriptor() -> Vec<u8> {
        let hex = "0600ff0901a101150026ff001901290275089508b102c0";
        hex.as_bytes()
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    #[test]
    fn parses_uevent_and_hid_ids() {
        let fields = parse_uevent(
            "DRIVER=hid-generic\nHID_ID=0003:0000534D:00002109\nHID_NAME=MACROSILICON Openterface\nHID_PHYS=usb-0000:00:14.0-2.1/input4\nHID_UNIQ=\n",
        );
        assert_eq!(
            fields.get("HID_NAME").map(String::as_str),
            Some("MACROSILICON Openterface")
        );
        assert_eq!(
            parse_hid_id("0003:0000534D:00002109"),
            Some((0x534D, 0x2109))
        );
        assert_eq!(
            parse_hid_id("0003:00001A86:0000FE00"),
            Some((0x1A86, 0xFE00))
        );
        assert_eq!(parse_hid_id("bogus"), None);
        assert_eq!(parse_hid_id(""), None);
    }

    #[test]
    fn parses_descriptor_usage_page_and_usage() {
        assert_eq!(
            parse_descriptor_usage(&mini_kvm_descriptor()),
            (0xFF00, 0x0001)
        );
        // Keyboard boot descriptor: usage page 0x01, usage 0x06.
        let keyboard = [0x05, 0x01, 0x09, 0x06, 0xA1, 0x01];
        assert_eq!(parse_descriptor_usage(&keyboard), (0x0001, 0x0006));
        assert_eq!(parse_descriptor_usage(&[]), (0, 0));
    }

    #[test]
    fn keeps_report_id_byte_for_hidraw_wire_reports() {
        let sizes = parse_feature_report_sizes(&mini_kvm_descriptor());
        assert_eq!(sizes.get(&0), Some(&8));
        // Unnumbered report: hidraw buffer is report ID 0 + 8-byte payload.
        let core = [0x00, 0xB5, 0xFA, 0x8C, 0, 0, 0, 0, 0];
        let wire = prepare_hidraw_report(&core, &sizes).expect("known id");
        assert_eq!(wire.len(), 9);
        assert_eq!(wire, core);
        // Unknown report IDs are rejected before touching the device.
        assert_eq!(
            prepare_hidraw_report(&[0x01, 0xB5, 0xFA, 0x8C], &sizes),
            Err(Status::InvalidArgument)
        );
        assert_eq!(
            prepare_hidraw_report(&[], &sizes),
            Err(Status::InvalidArgument)
        );

        // Numbered report: descriptor size already includes the ID byte.
        let numbered = [
            0x06, 0x00, 0xFF, 0x09, 0x01, 0xA1, 0x01, 0x85, 0x01, 0x15, 0x00, 0x26, 0xFF, 0x00,
            0x75, 0x08, 0x95, 0x08, 0x09, 0x01, 0xB1, 0x02, 0xC0,
        ];
        let sizes = parse_feature_report_sizes(&numbered);
        assert_eq!(sizes.get(&1), Some(&9));
        let core = [0x01, 0xB5, 0xFA, 0x8D];
        let wire = prepare_hidraw_report(&core, &sizes).expect("numbered");
        assert_eq!(wire.len(), 9);
        assert_eq!(&wire[..4], &core);
    }

    #[test]
    fn plans_get_feature_and_passes_through_without_descriptor() {
        let sizes = parse_feature_report_sizes(&mini_kvm_descriptor());
        let core = [0x00, 0xB5, 0xFA, 0x8C, 0, 0, 0, 0, 0];
        assert_eq!(plan_hidraw_get(&core, &sizes), Ok(Some(9)));
        assert_eq!(
            plan_hidraw_get(&[0x01, 0xB5], &sizes),
            Err(Status::InvalidArgument)
        );
        assert_eq!(plan_hidraw_get(&[], &sizes), Err(Status::InvalidArgument));
        let empty = BTreeMap::new();
        assert_eq!(plan_hidraw_get(&core, &empty), Ok(None));
        assert_eq!(prepare_hidraw_report(&core, &empty).unwrap(), core.to_vec());
    }

    #[test]
    fn normalizes_serial_paths() {
        assert_eq!(
            normalize_serial_path("ttyUSB0").as_deref(),
            Some("/dev/ttyUSB0")
        );
        assert_eq!(
            normalize_serial_path("/dev/ttyACM0").as_deref(),
            Some("/dev/ttyACM0")
        );
        assert_eq!(normalize_serial_path("  "), None);
    }

    #[test]
    fn finds_ch9329_usb_switch_reply_in_stream() {
        assert_eq!(find_usb_switch_reply(&[0x57, 0xAB, 0x00, 0x97]), None);
        let mut frame = vec![0x57, 0xAB, 0x00, 0x97, 0x01, 0x00, 0x00];
        frame[6] = ch9329_checksum(&frame[..6]);
        let mut stream = vec![0x81, 0x00, 0x00];
        stream.extend_from_slice(&frame);
        assert_eq!(find_usb_switch_reply(&stream), Some(0x00));
    }
}
