//! macOS host backends: IOKit HID feature reports and POSIX serial ports.
//!
//! The HID backend talks to `IOHIDDevice` directly through the IOKit and
//! CoreFoundation frameworks (no extra crates). The serial backend uses
//! `libc` POSIX termios, opens the callout device (`/dev/cu.*`) in raw
//! 8N1 mode and clears DTR after opening so CDC-ACM firmware is not reset.
//!
//! A HID locator (`DeviceInfo::hid_path`) uses the format
//! `"<vid>:<pid>@<location>"` with lowercase hex, e.g. `"345f:2132@01140000"`.
//! When only the VID/PID are set, the backend picks the first vendor-defined
//! usage-page interface (`0xFF00`).

use std::collections::BTreeMap;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use openterface_core::{
    register_backends, BackendRegistration, DeviceInfo, HidBackend, SerialBackend, SerialChipKind,
    Status,
};
use serde::Serialize;

use crate::enumerate::UsbDevice;
use crate::match_rules::SerialPortDescriptor;

pub const BACKEND_NAME: &str = "iokit+posix";

// ── IOKit / CoreFoundation FFI ───────────────────────────────────────────

type IoReturn = c_int;
type CfIndex = isize;
type CfTypeId = usize;

const K_IO_HID_OPTIONS_TYPE_NONE: u32 = 0;
const K_IO_HID_REPORT_TYPE_FEATURE: c_int = 2;
const K_CF_NUMBER_SINT32_TYPE: c_int = 3;
const K_CF_NUMBER_SINT64_TYPE: c_int = 4;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
/// `kIOMainPortDefault` (0) is the modern spelling of `kIOMasterPortDefault`.
const K_IO_MAIN_PORT_DEFAULT: u32 = 0;

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOHIDManagerCreate(allocator: *const c_void, options: u32) -> *mut c_void;
    fn IOHIDManagerSetDeviceMatching(manager: *mut c_void, matching: *const c_void);
    fn IOHIDManagerCopyDevices(manager: *mut c_void) -> *const c_void;
    fn IOHIDDeviceGetProperty(device: *mut c_void, key: *const c_void) -> *const c_void;
    fn IOHIDDeviceOpen(device: *mut c_void, options: u32) -> IoReturn;
    fn IOHIDDeviceClose(device: *mut c_void, options: u32) -> IoReturn;
    fn IOHIDDeviceSetReport(
        device: *mut c_void,
        report_type: c_int,
        report_id: CfIndex,
        report: *const u8,
        report_length: CfIndex,
    ) -> IoReturn;
    fn IOHIDDeviceGetReport(
        device: *mut c_void,
        report_type: c_int,
        report_id: CfIndex,
        report: *mut u8,
        report_length: *mut CfIndex,
    ) -> IoReturn;
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingServices(
        main_port: u32,
        matching: *const c_void,
        existing: *mut u32,
    ) -> IoReturn;
    fn IOIteratorNext(iterator: u32) -> u32;
    fn IOObjectRelease(object: u32) -> IoReturn;
    fn IORegistryEntryCreateCFProperty(
        entry: u32,
        key: *const c_void,
        allocator: *const c_void,
        options: u32,
    ) -> *const c_void;
    fn IORegistryEntryGetParentEntry(
        entry: u32,
        plane: *const c_char,
        parent: *mut u32,
    ) -> IoReturn;
    fn IORegistryEntryGetName(entry: u32, name: *mut c_char) -> IoReturn;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(value: *const c_void);
    fn CFRetain(value: *const c_void) -> *const c_void;
    fn CFSetGetCount(set: *const c_void) -> CfIndex;
    fn CFSetGetValues(set: *const c_void, values: *mut *const c_void);
    fn CFGetTypeID(value: *const c_void) -> CfTypeId;
    fn CFNumberGetTypeID() -> CfTypeId;
    fn CFStringGetTypeID() -> CfTypeId;
    fn CFNumberGetValue(number: *const c_void, number_type: c_int, value: *mut c_void) -> u8;
    fn CFStringCreateWithCString(
        allocator: *const c_void,
        string: *const c_char,
        encoding: u32,
    ) -> *const c_void;
    fn CFStringGetCString(
        string: *const c_void,
        buffer: *mut c_char,
        buffer_size: CfIndex,
        encoding: u32,
    ) -> u8;
    fn CFDataGetTypeID() -> CfTypeId;
    fn CFDataGetBytePtr(data: *const c_void) -> *const u8;
    fn CFDataGetLength(data: *const c_void) -> CfIndex;
}

/// IOHIDDevice property keys are CFString values; the `kIOHID*Key` globals
/// are exported by the SDK but not as linkable framework symbols.
const KEY_VENDOR_ID: &str = "VendorID";
const KEY_PRODUCT_ID: &str = "ProductID";
const KEY_LOCATION_ID: &str = "LocationID";
const KEY_PRIMARY_USAGE_PAGE: &str = "PrimaryUsagePage";
const KEY_PRIMARY_USAGE: &str = "PrimaryUsage";
const KEY_PRODUCT: &str = "Product";
const KEY_MANUFACTURER: &str = "Manufacturer";
const KEY_SERIAL_NUMBER: &str = "SerialNumber";
const KEY_TRANSPORT: &str = "Transport";
const KEY_REPORT_DESCRIPTOR: &str = "ReportDescriptor";

// ── HID device enumeration ───────────────────────────────────────────────

/// Summary of one macOS HID device (IOKit properties).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MacHidDevice {
    pub vendor_id: u16,
    pub product_id: u16,
    pub location_id: u32,
    pub usage_page: u16,
    pub usage: u16,
    pub product: String,
    pub manufacturer: String,
    pub serial_number: String,
    pub transport: String,
}

impl MacHidDevice {
    /// Locator string accepted by [`MacHidBackend`] through `hid_path`.
    pub fn locator(&self) -> String {
        format!(
            "{:04x}:{:04x}@{:08x}",
            self.vendor_id, self.product_id, self.location_id
        )
    }

    pub fn id_string(&self) -> String {
        format!("{:04x}:{:04x}", self.vendor_id, self.product_id)
    }
}

unsafe fn number_property(device: *mut c_void, key: &str) -> Option<i32> {
    let c_key = CString::new(key).ok()?;
    let cf_key = CFStringCreateWithCString(ptr::null(), c_key.as_ptr(), K_CF_STRING_ENCODING_UTF8);
    if cf_key.is_null() {
        return None;
    }
    let value = IOHIDDeviceGetProperty(device, cf_key);
    CFRelease(cf_key);
    if value.is_null() || CFGetTypeID(value) != CFNumberGetTypeID() {
        return None;
    }
    let mut out: i32 = 0;
    if CFNumberGetValue(
        value,
        K_CF_NUMBER_SINT32_TYPE,
        &mut out as *mut i32 as *mut c_void,
    ) == 0
    {
        return None;
    }
    Some(out)
}

unsafe fn string_property(device: *mut c_void, key: &str) -> String {
    let Ok(c_key) = CString::new(key) else {
        return String::new();
    };
    let cf_key = CFStringCreateWithCString(ptr::null(), c_key.as_ptr(), K_CF_STRING_ENCODING_UTF8);
    if cf_key.is_null() {
        return String::new();
    }
    let value = IOHIDDeviceGetProperty(device, cf_key);
    CFRelease(cf_key);
    if value.is_null() || CFGetTypeID(value) != CFStringGetTypeID() {
        return String::new();
    }
    let mut buffer = [0 as c_char; 256];
    if CFStringGetCString(
        value,
        buffer.as_mut_ptr(),
        buffer.len() as CfIndex,
        K_CF_STRING_ENCODING_UTF8,
    ) == 0
    {
        return String::new();
    }
    CStr::from_ptr(buffer.as_ptr())
        .to_string_lossy()
        .into_owned()
}

/// Read a CFData property (used for `ReportDescriptor`).
unsafe fn data_property(device: *mut c_void, key: &str) -> Option<Vec<u8>> {
    let c_key = CString::new(key).ok()?;
    let cf_key = CFStringCreateWithCString(ptr::null(), c_key.as_ptr(), K_CF_STRING_ENCODING_UTF8);
    if cf_key.is_null() {
        return None;
    }
    let value = IOHIDDeviceGetProperty(device, cf_key);
    CFRelease(cf_key);
    if value.is_null() || CFGetTypeID(value) != CFDataGetTypeID() {
        return None;
    }
    let length = CFDataGetLength(value);
    if length <= 0 {
        return Some(Vec::new());
    }
    let bytes = CFDataGetBytePtr(value);
    if bytes.is_null() {
        return None;
    }
    Some(std::slice::from_raw_parts(bytes, length as usize).to_vec())
}

/// Parse a HID report descriptor and return the total Feature report size
/// (including the report ID byte for non-zero IDs) per report ID.
///
/// Core sends fixed-size MS2130S requests (11/65 bytes with report IDs 1/0)
/// derived from Linux/Windows transports. macOS IOKit requires the report to
/// match the descriptor: the KVM-GO MS2130S exposes feature reports
/// 1/2/3 with total sizes 9/64/4096 and no report ID 0. Sending a malformed
/// length or an unknown report ID can hang the HID interface until the
/// device is power-cycled, so the backend aligns requests to this layout.
fn parse_feature_report_sizes(descriptor: &[u8]) -> BTreeMap<u8, usize> {
    let mut sizes: BTreeMap<u8, usize> = BTreeMap::new();
    let mut report_id: u8 = 0;
    let mut report_size: u32 = 0;
    let mut report_count: u32 = 0;
    let mut stack: Vec<(u8, u32, u32)> = Vec::new();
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
        if item_type == 0 {
            // Main item
            if tag == 0x0B {
                // Feature
                let bits = report_size as u64 * report_count as u64;
                let bytes = bits.div_ceil(8) as usize;
                *sizes.entry(report_id).or_insert(0) += bytes;
            }
        } else if item_type == 1 {
            // Global item
            match tag {
                0x07 => report_size = value,
                0x08 => report_id = (value & 0xFF) as u8,
                0x09 => report_count = value,
                0x0A => stack.push((report_id, report_size, report_count)),
                0x0B => {
                    if let Some((id, size, count)) = stack.pop() {
                        report_id = id;
                        report_size = size;
                        report_count = count;
                    }
                }
                _ => {}
            }
        }
        // Local items do not affect feature report sizes.
    }
    sizes
        .into_iter()
        .map(|(id, payload)| (id, payload + usize::from(id != 0)))
        .collect()
}

/// Align a Core feature-report request with the device's report descriptor.
///
/// When the descriptor is known, the report must address a known report ID
/// and is truncated (or zero-padded) to the descriptor's total length.
/// Requests for unknown report IDs are rejected without touching the device.
fn normalize_feature_report(
    report: &[u8],
    feature_sizes: &BTreeMap<u8, usize>,
) -> Result<Vec<u8>, Status> {
    let Some(&report_id) = report.first() else {
        return Err(Status::InvalidArgument);
    };
    if feature_sizes.is_empty() {
        return Ok(report.to_vec());
    }
    let Some(&expected) = feature_sizes.get(&report_id) else {
        return Err(Status::InvalidArgument);
    };
    let mut normalized = vec![0u8; expected];
    let copy = report.len().min(expected);
    normalized[..copy].copy_from_slice(&report[..copy]);
    Ok(normalized)
}

unsafe fn read_hid_device(device: *mut c_void) -> MacHidDevice {
    MacHidDevice {
        vendor_id: number_property(device, KEY_VENDOR_ID)
            .unwrap_or(0)
            .clamp(0, 0xFFFF) as u16,
        product_id: number_property(device, KEY_PRODUCT_ID)
            .unwrap_or(0)
            .clamp(0, 0xFFFF) as u16,
        location_id: number_property(device, KEY_LOCATION_ID).unwrap_or(0) as u32,
        usage_page: number_property(device, KEY_PRIMARY_USAGE_PAGE)
            .unwrap_or(0)
            .clamp(0, 0xFFFF) as u16,
        usage: number_property(device, KEY_PRIMARY_USAGE)
            .unwrap_or(0)
            .clamp(0, 0xFFFF) as u16,
        product: string_property(device, KEY_PRODUCT),
        manufacturer: string_property(device, KEY_MANUFACTURER),
        serial_number: string_property(device, KEY_SERIAL_NUMBER),
        transport: string_property(device, KEY_TRANSPORT),
    }
}

/// Enumerate all HID devices known to IOKit.
pub fn enumerate_hid_devices() -> Vec<MacHidDevice> {
    unsafe {
        let manager = IOHIDManagerCreate(ptr::null(), K_IO_HID_OPTIONS_TYPE_NONE);
        if manager.is_null() {
            return Vec::new();
        }
        // NULL matching dictionary selects every HID device.
        IOHIDManagerSetDeviceMatching(manager, ptr::null());
        let set = IOHIDManagerCopyDevices(manager);
        if set.is_null() {
            CFRelease(manager);
            return Vec::new();
        }
        let count = CFSetGetCount(set);
        let mut devices = Vec::new();
        if count > 0 {
            let mut values: Vec<*const c_void> = vec![ptr::null(); count as usize];
            CFSetGetValues(set, values.as_mut_ptr());
            for value in values {
                if value.is_null() {
                    continue;
                }
                devices.push(read_hid_device(value as *mut c_void));
            }
        }
        CFRelease(set);
        CFRelease(manager);
        devices.sort_by(|a, b| {
            (a.vendor_id, a.product_id, a.location_id, a.usage_page).cmp(&(
                b.vendor_id,
                b.product_id,
                b.location_id,
                b.usage_page,
            ))
        });
        devices.dedup();
        devices
    }
}

/// Locate the HID device described by `device`.
///
/// `hid_path` accepts `"<vid>:<pid>@<location>"` (hex). A parsable locator
/// selects the HID interface it names even when the device info describes a
/// companion node (e.g. a serial `DeviceInfo` carrying the video HID locator).
/// An empty or unparsable path falls back to VID/PID from the device info.
/// Among candidates, a vendor-defined usage page (`0xFF00`) wins.
pub fn find_hid_device<'a>(
    devices: &'a [MacHidDevice],
    vendor_id: u16,
    product_id: u16,
    hid_path: &str,
) -> Option<&'a MacHidDevice> {
    let locator = parse_hid_locator(hid_path);
    let (vid, pid) = if let Some((vid, pid, _)) = locator {
        (vid, pid)
    } else if vendor_id != 0 || product_id != 0 {
        (vendor_id, product_id)
    } else {
        return None;
    };
    let mut candidates: Vec<&MacHidDevice> = devices
        .iter()
        .filter(|device| device.vendor_id == vid && device.product_id == pid)
        .collect();
    // Prefer the vendor-defined usage page even among interfaces sharing a
    // location (a composite device exposes several HID interfaces there).
    candidates.sort_by_key(|device| u8::from(device.usage_page != 0xFF00));
    if let Some((_, _, Some(location))) = locator {
        if let Some(device) = candidates
            .iter()
            .find(|device| device.location_id == location)
        {
            return Some(device);
        }
    }
    candidates.first().copied()
}

/// Parse `"<vid>:<pid>@<location>"` (all hex, optional `0x` prefixes and
/// separators).
pub fn parse_hid_locator(path: &str) -> Option<(u16, u16, Option<u32>)> {
    let trimmed = path
        .trim()
        .trim_start_matches("0x")
        .trim_start_matches("0X");
    if trimmed.is_empty() {
        return None;
    }
    let (ids, location) = match trimmed.split_once('@') {
        Some((ids, location)) => (ids, Some(location)),
        None => (trimmed, None),
    };
    let (vid, pid) = ids.split_once(':')?;
    let vid = u16::from_str_radix(vid.trim().trim_start_matches("0x"), 16).ok()?;
    let pid = u16::from_str_radix(pid.trim().trim_start_matches("0x"), 16).ok()?;
    let location = match location {
        Some(value) => Some(u32::from_str_radix(value.trim().trim_start_matches("0x"), 16).ok()?),
        None => None,
    };
    Some((vid, pid, location))
}

/// Build a locator string for a HID device.
pub fn hid_locator(vendor_id: u16, product_id: u16, location_id: u32) -> String {
    format!("{vendor_id:04x}:{product_id:04x}@{location_id:08x}")
}

// ── HID backend ──────────────────────────────────────────────────────────

fn hid_trace(message: &str) {
    if std::env::var_os("OPENTERFACE_HID_TRACE").is_some() {
        eprintln!("[openterface-hid] {message}");
    }
}

/// macOS IOKit HID feature-report backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacHidBackend;

/// Per-session IOKit HID device handle.
pub struct MacHidContext {
    device: *mut c_void,
    opened: bool,
    /// Feature report total sizes (including report ID) parsed from the
    /// device's HID report descriptor.
    feature_report_sizes: BTreeMap<u8, usize>,
}

// The IOHIDDevice handle is thread-safe once opened; Core may call the
// backend from a serialized worker thread.
unsafe impl Send for MacHidContext {}

impl HidBackend for MacHidBackend {
    type Context = MacHidContext;

    fn create_context(&self, device: &DeviceInfo) -> Option<Self::Context> {
        let devices = enumerate_hid_devices();
        let summary = find_hid_device(
            &devices,
            device.vendor_id(),
            device.product_id(),
            &device.hid_path(),
        )?;
        // Re-enumerate and retain the actual IOHIDDeviceRef for this summary
        // (the summary list is dropped afterwards).
        unsafe {
            let manager = IOHIDManagerCreate(ptr::null(), K_IO_HID_OPTIONS_TYPE_NONE);
            if manager.is_null() {
                return None;
            }
            IOHIDManagerSetDeviceMatching(manager, ptr::null());
            let set = IOHIDManagerCopyDevices(manager);
            if set.is_null() {
                CFRelease(manager);
                return None;
            }
            let count = CFSetGetCount(set).max(0) as usize;
            let mut values: Vec<*const c_void> = vec![ptr::null(); count];
            if count > 0 {
                CFSetGetValues(set, values.as_mut_ptr());
            }
            let mut selected: Option<*mut c_void> = None;
            for value in values {
                if value.is_null() {
                    continue;
                }
                let candidate = read_hid_device(value as *mut c_void);
                if candidate == *summary {
                    let retained = CFRetain(value) as *mut c_void;
                    selected = Some(retained);
                    break;
                }
            }
            CFRelease(set);
            CFRelease(manager);
            let device = selected?;
            let feature_report_sizes = data_property(device, KEY_REPORT_DESCRIPTOR)
                .map(|descriptor| parse_feature_report_sizes(&descriptor))
                .unwrap_or_default();
            Some(MacHidContext {
                device,
                opened: false,
                feature_report_sizes,
            })
        }
    }

    fn destroy_context(&self, context: Self::Context) {
        if context.opened {
            unsafe {
                IOHIDDeviceClose(context.device, K_IO_HID_OPTIONS_TYPE_NONE);
            }
        }
        unsafe {
            CFRelease(context.device);
        }
    }

    fn open(&self, context: &mut Self::Context) -> Status {
        if context.opened {
            return Status::Ok;
        }
        let options = if std::env::var_os("OPENTERFACE_HID_SEIZE").is_some() {
            1
        } else {
            K_IO_HID_OPTIONS_TYPE_NONE
        };
        let result = unsafe { IOHIDDeviceOpen(context.device, options) };
        hid_trace(&format!("open options={options} result=0x{result:08x}"));
        if result == 0 {
            context.opened = true;
            Status::Ok
        } else {
            Status::Io
        }
    }

    fn close(&self, context: &mut Self::Context) -> Status {
        if context.opened {
            let result = unsafe { IOHIDDeviceClose(context.device, K_IO_HID_OPTIONS_TYPE_NONE) };
            hid_trace(&format!("close result=0x{result:08x}"));
            context.opened = false;
        }
        Status::Ok
    }

    fn send_feature_report(&self, context: &mut Self::Context, report: &[u8]) -> Status {
        if !context.opened {
            return Status::Uninitialized;
        }
        if report.is_empty() {
            return Status::InvalidArgument;
        }
        let normalized = match normalize_feature_report(report, &context.feature_report_sizes) {
            Ok(report) => report,
            Err(status) => {
                hid_trace(&format!(
                    "set_report id=0x{:02x} len={} rejected (not in report descriptor)",
                    report[0],
                    report.len()
                ));
                return status;
            }
        };
        if normalized.len() != report.len() {
            hid_trace(&format!(
                "set_report id=0x{:02x} normalized len {} -> {}",
                report[0],
                report.len(),
                normalized.len()
            ));
        }
        let report_id = CfIndex::from(normalized[0]);
        let result = unsafe {
            IOHIDDeviceSetReport(
                context.device,
                K_IO_HID_REPORT_TYPE_FEATURE,
                report_id,
                normalized.as_ptr(),
                normalized.len() as CfIndex,
            )
        };
        hid_trace(&format!(
            "set_report id=0x{report_id:02x} len={} result=0x{result:08x}",
            normalized.len()
        ));
        if result == 0 {
            Status::Ok
        } else {
            Status::Io
        }
    }

    fn get_feature_report(
        &self,
        context: &mut Self::Context,
        buffer: &mut [u8],
    ) -> Result<usize, Status> {
        if !context.opened {
            return Err(Status::Uninitialized);
        }
        if buffer.is_empty() {
            return Err(Status::InvalidArgument);
        }
        let report_id_byte = buffer[0];
        let expected = context.feature_report_sizes.get(&report_id_byte).copied();
        if !context.feature_report_sizes.is_empty() && expected.is_none() {
            hid_trace(&format!(
                "get_report id=0x{report_id_byte:02x} len={} rejected (not in report descriptor)",
                buffer.len()
            ));
            return Err(Status::InvalidArgument);
        }
        let report_id = CfIndex::from(report_id_byte);
        let mut length = expected
            .map(|size| size.min(buffer.len()))
            .unwrap_or(buffer.len()) as CfIndex;
        let result = unsafe {
            IOHIDDeviceGetReport(
                context.device,
                K_IO_HID_REPORT_TYPE_FEATURE,
                report_id,
                buffer.as_mut_ptr(),
                &mut length,
            )
        };
        hid_trace(&format!(
            "get_report id=0x{report_id:02x} len={} result=0x{result:08x} out_len={length}",
            buffer.len()
        ));
        if result == 0 {
            Ok((length.max(0) as usize).min(buffer.len()))
        } else {
            Err(Status::Io)
        }
    }
}

// ── Serial backend ───────────────────────────────────────────────────────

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

/// Background reader state owned by [`MacSerialContext`].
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
///
/// A `POLLHUP`/`POLLERR`/`POLLNVAL` wakeup with no readable bytes (or a
/// non-retryable `read` error) marks the line disconnected and emits one
/// [`ReadEvent::Closed`] before exiting.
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

/// macOS POSIX serial backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct MacSerialBackend;

/// Per-session serial port state.
///
/// A background reader thread drains the tty with `poll` + `read` and queues
/// bytes to this session, so [`SerialBackend::read`] is a bounded channel
/// wait instead of a blocking `poll` loop. Writes are serialized through
/// `write_lock`. The reader also reports `POLLHUP`/EOF/read errors as one
/// closed event, which surfaces as [`Status::Io`] and marks the line
/// disconnected.
pub struct MacSerialContext {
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

impl MacSerialContext {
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

impl SerialBackend for MacSerialBackend {
    type Context = MacSerialContext;

    fn create_context(&self, device: &DeviceInfo) -> Option<Self::Context> {
        let raw = device.serial_path();
        let path = normalize_serial_path(&raw)?;
        let is_ch32v208 = device.vendor_id() == CH32V208_VID && device.product_id() == CH32V208_PID;
        let baudrate = resolve_baudrate(device);
        Some(MacSerialContext {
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
        // re-enumeration, then reopen and probe again (the reboot clears
        // USBD_Endp3_Busy and re-queues the boot GET_INFO frame).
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

/// Normalize a serial device path (`"cu.usbmodem11201"` -> `/dev/cu...`).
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

/// Pick the first `/dev/cu.usbmodem*` callout device (sorted by name).
pub fn default_serial_port() -> Option<String> {
    let entries = std::fs::read_dir("/dev").ok()?;
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("cu.usbmodem"))
        .collect();
    names.sort();
    names.first().map(|name| format!("/dev/{name}"))
}

// ── USB device enumeration (IOKit) ──────────────────────────────────────

/// Enumerate `IOUSBHostDevice` registry entries directly through IOKit.
///
/// Returns `None` only when the IOKit lookup itself fails (matching
/// dictionary or iterator unavailable), so callers can fall back to
/// `system_profiler`/`ioreg`. An empty `Some` list means no USB host devices
/// are present in the registry. This keeps the 1 s hot-plug poll and
/// `--probe` in the millisecond range instead of spawning `system_profiler`
/// and `ioreg` (whose fallback path took ~4 s).
pub fn enumerate_usb_devices() -> Option<Vec<UsbDevice>> {
    unsafe {
        let matching = IOServiceMatching(c"IOUSBHostDevice".as_ptr());
        if matching.is_null() {
            return None;
        }
        let mut iterator: u32 = 0;
        // `IOServiceGetMatchingServices` consumes the matching dictionary.
        let kr = IOServiceGetMatchingServices(
            K_IO_MAIN_PORT_DEFAULT,
            matching as *const c_void,
            &mut iterator as *mut u32,
        );
        if kr != 0 {
            return None;
        }
        let mut devices = Vec::new();
        if iterator == 0 {
            return Some(devices);
        }
        loop {
            let entry = IOIteratorNext(iterator);
            if entry == 0 {
                break;
            }
            if let Some(device) = usb_device_from_entry(entry) {
                devices.push(device);
            }
            IOObjectRelease(entry);
        }
        IOObjectRelease(iterator);
        devices.sort_by(|a, b| {
            (a.vendor_id, a.product_id, &a.location).cmp(&(b.vendor_id, b.product_id, &b.location))
        });
        devices.dedup_by(|a, b| {
            a.vendor_id == b.vendor_id && a.product_id == b.product_id && a.location == b.location
        });
        Some(devices)
    }
}

unsafe fn usb_device_from_entry(entry: u32) -> Option<UsbDevice> {
    let vendor_id = iokit_number_property(entry, "idVendor").and_then(|v| u16::try_from(v).ok())?;
    let product_id =
        iokit_number_property(entry, "idProduct").and_then(|v| u16::try_from(v).ok())?;
    let location = iokit_number_property(entry, "locationID")
        .and_then(|v| u32::try_from(v).ok())
        .map(|id| format!("{id:08x}"))
        .unwrap_or_default();
    let pick_string = |keys: &[&str]| -> String {
        keys.iter()
            .find_map(|key| {
                let value = iokit_string_property(entry, key);
                value.filter(|text| !text.is_empty())
            })
            .unwrap_or_default()
    };
    let mut name = pick_string(&["USB Product Name", "kUSBProductString"]);
    if name.is_empty() {
        let mut buffer = [0 as c_char; 256];
        if IORegistryEntryGetName(entry, buffer.as_mut_ptr()) == 0 {
            name = CStr::from_ptr(buffer.as_ptr())
                .to_string_lossy()
                .into_owned();
        }
    }
    let manufacturer = pick_string(&["USB Vendor Name", "kUSBVendorString"]);
    let serial_number = pick_string(&["USB Serial Number", "kUSBSerialNumberString"]);
    Some(UsbDevice {
        vendor_id,
        product_id,
        name,
        manufacturer,
        serial_number,
        location,
        backend: "iokit".to_string(),
    })
}

// ── Serial port enumeration (IOKit) ─────────────────────────────────────

/// USB metadata found on one IOKit ancestor of an `IOSerialBSDClient`.
///
/// Walking up the IOService plane goes `IOSerialBSDClient` -> USB ACM data /
/// interface -> `IOUSBHostDevice`; VID/PID usually appear first and the
/// port `locationID` only on the device node.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct UsbAncestorProps {
    vendor_id: Option<u32>,
    product_id: Option<u32>,
    location_id: Option<u32>,
}

/// Merge the first available USB metadata from an ancestor chain ordered from
/// the serial client towards the root.
fn merge_serial_metadata(
    ancestors: &[UsbAncestorProps],
) -> (Option<u16>, Option<u16>, Option<u32>) {
    let mut vendor_id = None;
    let mut product_id = None;
    let mut location = None;
    for props in ancestors {
        if vendor_id.is_none() {
            vendor_id = props
                .vendor_id
                .and_then(|value| u16::try_from(value).ok())
                .filter(|value| *value != 0);
        }
        if product_id.is_none() {
            product_id = props
                .product_id
                .and_then(|value| u16::try_from(value).ok())
                .filter(|value| *value != 0);
        }
        if location.is_none() {
            location = props.location_id.filter(|value| *value != 0);
        }
        if vendor_id.is_some() && product_id.is_some() && location.is_some() {
            break;
        }
    }
    (vendor_id, product_id, location)
}

unsafe fn cf_key(key: &str) -> *const c_void {
    match CString::new(key) {
        Ok(c_key) => {
            CFStringCreateWithCString(ptr::null(), c_key.as_ptr(), K_CF_STRING_ENCODING_UTF8)
        }
        Err(_) => ptr::null(),
    }
}

/// Read a registry entry property; returns an owned CF object or null.
unsafe fn iokit_property(entry: u32, key: &str) -> *const c_void {
    let cf_key = cf_key(key);
    if cf_key.is_null() {
        return ptr::null();
    }
    let value = IORegistryEntryCreateCFProperty(entry, cf_key, ptr::null(), 0);
    CFRelease(cf_key);
    value
}

unsafe fn iokit_number_property(entry: u32, key: &str) -> Option<i64> {
    let value = iokit_property(entry, key);
    if value.is_null() {
        return None;
    }
    let result = if CFGetTypeID(value) == CFNumberGetTypeID() {
        let mut out: i64 = 0;
        if CFNumberGetValue(
            value,
            K_CF_NUMBER_SINT64_TYPE,
            &mut out as *mut i64 as *mut c_void,
        ) != 0
        {
            Some(out)
        } else {
            None
        }
    } else {
        None
    };
    CFRelease(value);
    result
}

unsafe fn iokit_string_property(entry: u32, key: &str) -> Option<String> {
    let value = iokit_property(entry, key);
    if value.is_null() {
        return None;
    }
    let result = if CFGetTypeID(value) == CFStringGetTypeID() {
        let mut buffer = [0 as c_char; 1024];
        if CFStringGetCString(
            value,
            buffer.as_mut_ptr(),
            buffer.len() as CfIndex,
            K_CF_STRING_ENCODING_UTF8,
        ) != 0
        {
            Some(
                CStr::from_ptr(buffer.as_ptr())
                    .to_string_lossy()
                    .into_owned(),
            )
        } else {
            None
        }
    } else {
        None
    };
    CFRelease(value);
    result
}

/// Collect USB metadata from the ancestors of `entry` (IOService plane).
///
/// The caller keeps ownership of `entry`; every parent reference acquired
/// here is released before returning.
unsafe fn collect_usb_ancestors(entry: u32) -> Vec<UsbAncestorProps> {
    let mut ancestors = Vec::new();
    let plane = c"IOService";
    let mut current = entry;
    let mut owned: Option<u32> = None;
    for _ in 0..32 {
        let mut parent: u32 = 0;
        let kr = IORegistryEntryGetParentEntry(current, plane.as_ptr(), &mut parent as *mut u32);
        if let Some(object) = owned.take() {
            IOObjectRelease(object);
        }
        if kr != 0 || parent == 0 {
            break;
        }
        owned = Some(parent);
        current = parent;
        let props = UsbAncestorProps {
            vendor_id: iokit_number_property(current, "idVendor")
                .and_then(|value| u32::try_from(value).ok()),
            product_id: iokit_number_property(current, "idProduct")
                .and_then(|value| u32::try_from(value).ok()),
            location_id: iokit_number_property(current, "locationID")
                .and_then(|value| u32::try_from(value).ok()),
        };
        if props.vendor_id.is_some() || props.product_id.is_some() || props.location_id.is_some() {
            ancestors.push(props);
        }
        if props.vendor_id.is_some() && props.product_id.is_some() && props.location_id.is_some() {
            break;
        }
    }
    if let Some(object) = owned {
        IOObjectRelease(object);
    }
    ancestors
}

unsafe fn serial_port_from_entry(entry: u32) -> Option<SerialPortDescriptor> {
    let raw_path = iokit_string_property(entry, "IOCalloutDevice")?;
    let path = normalize_serial_path(&raw_path)?;
    let ancestors = collect_usb_ancestors(entry);
    let (vendor_id, product_id, location) = merge_serial_metadata(&ancestors);
    // Skip non-USB nodes (debug console, Bluetooth); they carry no USB
    // ancestor and would otherwise act as wildcard fallbacks.
    if vendor_id.is_none() && product_id.is_none() {
        return None;
    }
    Some(SerialPortDescriptor {
        path,
        vendor_id,
        product_id,
        location,
    })
}

/// Enumerate `/dev/cu.*` serial callout devices with USB VID/PID/location.
///
/// Uses IOKit directly (`IOSerialBSDClient` -> USB ancestors) so no external
/// `ioreg` process is spawned and the call stays in the millisecond range.
pub fn enumerate_serial_ports() -> Vec<SerialPortDescriptor> {
    unsafe {
        let matching = IOServiceMatching(c"IOSerialBSDClient".as_ptr());
        if matching.is_null() {
            return Vec::new();
        }
        let mut iterator: u32 = 0;
        // `IOServiceGetMatchingServices` consumes the matching dictionary.
        let kr = IOServiceGetMatchingServices(
            K_IO_MAIN_PORT_DEFAULT,
            matching as *const c_void,
            &mut iterator as *mut u32,
        );
        if kr != 0 || iterator == 0 {
            return Vec::new();
        }
        let mut ports = Vec::new();
        loop {
            let entry = IOIteratorNext(iterator);
            if entry == 0 {
                break;
            }
            if let Some(port) = serial_port_from_entry(entry) {
                ports.push(port);
            }
            IOObjectRelease(entry);
        }
        IOObjectRelease(iterator);
        ports.sort_by(|a, b| a.path.cmp(&b.path));
        ports.dedup_by(|a, b| a.path == b.path);
        ports
    }
}

/// Pulse DTR on a serial callout device.
///
/// Legacy CH9329 USB switching expects a short DTR toggle after the serial
/// command; the Core transport vtable cannot express modem-line control, so
/// the host backend opens the callout node, asserts DTR, waits `hold`, then
/// deasserts DTR and closes it again.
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

/// Register the macOS HID and serial backends with Core.
pub fn register() -> openterface_core::CoreResult<&'static str> {
    let _registration: BackendRegistration = register_backends(MacHidBackend, MacSerialBackend)?;
    Ok(BACKEND_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locator_roundtrip_and_parsing() {
        let locator = hid_locator(0x345F, 0x2132, 0x0114_0000);
        assert_eq!(locator, "345f:2132@01140000");
        assert_eq!(
            parse_hid_locator(&locator),
            Some((0x345F, 0x2132, Some(0x0114_0000)))
        );
        assert_eq!(parse_hid_locator("1a86:fe0c"), Some((0x1A86, 0xFE0C, None)));
        assert_eq!(parse_hid_locator(""), None);
        assert_eq!(parse_hid_locator("not-a-locator"), None);
    }

    #[test]
    fn hid_device_selection_prefers_location_then_vendor_page() {
        let devices = vec![
            MacHidDevice {
                vendor_id: 0x345F,
                product_id: 0x2132,
                location_id: 0x0114_0000,
                usage_page: 0x000C,
                usage: 0x0001,
                product: "USB2 Video".into(),
                manufacturer: "MACROSILICON".into(),
                serial_number: String::new(),
                transport: "USB".into(),
            },
            MacHidDevice {
                vendor_id: 0x345F,
                product_id: 0x2132,
                location_id: 0x0114_0000,
                usage_page: 0xFF00,
                usage: 0x0001,
                product: "USB2 Video".into(),
                manufacturer: "MACROSILICON".into(),
                serial_number: String::new(),
                transport: "USB".into(),
            },
        ];
        let chosen = find_hid_device(&devices, 0x345F, 0x2132, "").expect("fallback");
        assert_eq!(chosen.usage_page, 0xFF00);
        let chosen = find_hid_device(&devices, 0, 0, "345f:2132@01140000").expect("locator");
        assert_eq!(chosen.usage_page, 0xFF00);
        assert!(find_hid_device(&devices, 0x1234, 0x5678, "").is_none());
    }

    #[test]
    fn serial_path_normalization() {
        assert_eq!(
            normalize_serial_path("/dev/cu.usbmodem11201").as_deref(),
            Some("/dev/cu.usbmodem11201")
        );
        assert_eq!(
            normalize_serial_path("cu.usbmodem11201").as_deref(),
            Some("/dev/cu.usbmodem11201")
        );
        assert_eq!(normalize_serial_path("  "), None);
    }

    fn decode_hex(input: &str) -> Vec<u8> {
        input
            .as_bytes()
            .chunks(2)
            .map(|pair| u8::from_str_radix(std::str::from_utf8(pair).unwrap(), 16).unwrap())
            .collect()
    }

    #[test]
    fn parses_kvm_go_ms2130s_feature_report_sizes() {
        // Report descriptor reported by KVM-GO (345F:2132, usage ff00:0001):
        // feature report IDs 1/2/3 with 8/63/4095 payload bytes.
        let descriptor = decode_hex(
            "0600ff0901a1018501150026ff00750895080901b1028502150026ff007508953f0901b1028503150026ff00750896ff0f0901b102c0",
        );
        let sizes = parse_feature_report_sizes(&descriptor);
        assert_eq!(sizes.get(&1), Some(&9));
        assert_eq!(sizes.get(&2), Some(&64));
        assert_eq!(sizes.get(&3), Some(&4096));
        assert_eq!(sizes.get(&0), None);
    }

    #[test]
    fn feature_reports_align_to_descriptor_and_reject_unknown_ids() {
        let descriptor = decode_hex(
            "0600ff0901a1018501150026ff00750895080901b1028502150026ff007508953f0901b1028503150026ff00750896ff0f0901b102c0",
        );
        let sizes = parse_feature_report_sizes(&descriptor);
        // Core's 11-byte MS2130S read request becomes the descriptor's
        // 9-byte report ID 1 request.
        let core_read = [0x01, 0xB5, 0xFA, 0x8D, 0, 0, 0, 0, 0, 0, 0];
        let normalized = normalize_feature_report(&core_read, &sizes).expect("known id");
        assert_eq!(normalized.len(), 9);
        assert_eq!(&normalized[..4], &[0x01, 0xB5, 0xFA, 0x8D]);
        // Report ID 0 is not in the descriptor and must not be sent.
        let core_fallback = [0x00, 0xB5, 0xFA, 0x8D, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            normalize_feature_report(&core_fallback, &sizes),
            Err(Status::InvalidArgument)
        );
        let core_large_fallback = [0u8; 65];
        assert_eq!(
            normalize_feature_report(&core_large_fallback, &sizes),
            Err(Status::InvalidArgument)
        );
        // Unknown descriptor layout falls back to pass-through.
        assert_eq!(
            normalize_feature_report(&core_read, &BTreeMap::new()).unwrap(),
            core_read.to_vec()
        );
        assert_eq!(
            normalize_feature_report(&[], &sizes),
            Err(Status::InvalidArgument)
        );
    }

    #[test]
    fn ch9329_raw_frames_have_valid_checksums() {
        assert_eq!(
            ch9329_checksum(&CH9329_USB_SWITCH_QUERY[..10]),
            CH9329_USB_SWITCH_QUERY[10]
        );
        assert_eq!(
            ch9329_checksum(&CH9329_SYSTEM_RESET[..5]),
            CH9329_SYSTEM_RESET[5]
        );
    }

    #[test]
    fn find_usb_switch_reply_skips_boot_frames_and_noise() {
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
    }

    #[test]
    fn find_usb_switch_reply_rejects_bad_checksum() {
        let bad = [0x57, 0xAB, 0x00, 0x97, 0x01, 0x01, 0x00];
        let good = [0x57, 0xAB, 0x00, 0x97, 0x01, 0x00, 0x9A];
        let mut stream = bad.to_vec();
        stream.extend_from_slice(&good);
        assert_eq!(find_usb_switch_reply(&stream), Some(0x00));
    }

    #[test]
    fn write_all_fd_writes_every_byte_to_pipe() {
        let mut fds = [0 as c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        assert!(write_all_fd(fds[1], &CH9329_USB_SWITCH_QUERY));
        let mut received = [0u8; 11];
        let mut total = 0usize;
        while total < received.len() {
            let read = unsafe {
                libc::read(
                    fds[0],
                    received[total..].as_mut_ptr() as *mut c_void,
                    received.len() - total,
                )
            };
            assert!(read > 0);
            total += read as usize;
        }
        assert_eq!(received, CH9329_USB_SWITCH_QUERY);
        unsafe {
            libc::close(fds[0]);
            libc::close(fds[1]);
        }
    }

    #[test]
    fn baudrate_table_and_open_error_mapping() {
        assert_eq!(baud_to_speed(9600), Some(libc::B9600));
        assert_eq!(baud_to_speed(115200), Some(libc::B115200));
        assert_eq!(baud_to_speed(230400), Some(libc::B230400));
        assert_eq!(baud_to_speed(12345), None);

        assert_eq!(open_error_status(libc::ENOENT), Status::NotFound);
        assert_eq!(open_error_status(libc::ENODEV), Status::NotFound);
        assert_eq!(open_error_status(libc::EACCES), Status::Busy);
        assert_eq!(open_error_status(libc::EBUSY), Status::Busy);
        assert_eq!(open_error_status(libc::EIO), Status::Io);
    }

    #[test]
    fn resolve_baudrate_prefers_device_hint_then_chip_default() {
        let mut device = DeviceInfo::new();
        assert_eq!(resolve_baudrate(&device), SERIAL_FALLBACK_BAUDRATE);

        device.set_vendor_product(0x1a86, 0x7523); // CH9329
        assert_eq!(resolve_baudrate(&device), 9600);
        device.set_default_baudrate(115200);
        assert_eq!(resolve_baudrate(&device), 115200);
        // Unsupported hint falls through to the chip default.
        device.set_default_baudrate(12345);
        assert_eq!(resolve_baudrate(&device), 9600);

        let mut ch32 = DeviceInfo::new();
        ch32.set_vendor_product(CH32V208_VID, CH32V208_PID);
        assert_eq!(resolve_baudrate(&ch32), 115200);
        ch32.set_default_baudrate(9600);
        assert_eq!(resolve_baudrate(&ch32), 9600);
    }

    #[test]
    fn serial_reader_reports_data_then_hangup() {
        let mut fds = [0 as c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let mut reader = spawn_serial_reader(fds[0]).expect("reader thread");
        let payload = b"hello";
        let written =
            unsafe { libc::write(fds[1], payload.as_ptr() as *const c_void, payload.len()) };
        assert_eq!(written as usize, payload.len());
        match reader.rx.recv_timeout(Duration::from_secs(2)) {
            Ok(ReadEvent::Data(bytes)) => assert_eq!(bytes, payload),
            other => panic!(
                "expected data event, got {:?}",
                other.err().map(|_| "timeout/disconnected")
            ),
        }
        assert!(!reader.is_disconnected());
        unsafe {
            libc::close(fds[1]);
        }
        match reader.rx.recv_timeout(Duration::from_secs(2)) {
            Ok(ReadEvent::Closed(status)) => assert_eq!(status, Status::Io),
            _ => panic!("expected closed event after hangup"),
        }
        assert!(reader.is_disconnected());
        reader.stop();
        unsafe {
            libc::close(fds[0]);
        }
    }

    #[test]
    fn serial_context_read_times_out_reads_and_detects_disconnect() {
        let mut fds = [0 as c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let reader = spawn_serial_reader(fds[0]).expect("reader thread");
        let mut context = MacSerialContext {
            path: "/dev/null".into(),
            baudrate: 9600,
            is_ch32v208: false,
            fd: Some(fds[0]),
            reader: Some(reader),
            pending: Vec::new(),
            read_timeout: Duration::from_millis(80),
            write_lock: Mutex::new(()),
            closed_by_peer: false,
        };
        let backend = MacSerialBackend;

        let mut buffer = [0u8; 16];
        assert_eq!(
            SerialBackend::read(&backend, &mut context, &mut buffer),
            Err(Status::Timeout)
        );
        assert!(!context.disconnected());

        let payload = b"abc";
        let written =
            unsafe { libc::write(fds[1], payload.as_ptr() as *const c_void, payload.len()) };
        assert_eq!(written as usize, payload.len());
        let read = SerialBackend::read(&backend, &mut context, &mut buffer).expect("data");
        assert_eq!(&buffer[..read], payload);
        assert!(!context.disconnected());

        unsafe {
            libc::close(fds[1]);
        }
        assert_eq!(
            SerialBackend::read(&backend, &mut context, &mut buffer),
            Err(Status::Io)
        );
        assert!(context.disconnected());
        // Writes fail fast once the peer is gone.
        assert_eq!(
            SerialBackend::write(&backend, &mut context, payload),
            Status::Io
        );

        context.shutdown();
    }

    #[test]
    fn merge_serial_metadata_walks_usb_ancestors() {
        // Mirrors the real KVM-GO chain:
        // AppleUSBACMData (vid/pid) -> IOUSBHostInterface (vid/pid) ->
        // IOUSBHostDevice (locationID 0x00120000).
        let ancestors = [
            UsbAncestorProps {
                vendor_id: Some(0x1A86),
                product_id: Some(0xFE0C),
                location_id: None,
            },
            UsbAncestorProps {
                vendor_id: Some(0x1A86),
                product_id: Some(0xFE0C),
                location_id: None,
            },
            UsbAncestorProps {
                vendor_id: Some(0x1A86),
                product_id: Some(0xFE0C),
                location_id: Some(0x0012_0000),
            },
        ];
        assert_eq!(
            merge_serial_metadata(&ancestors),
            (Some(0x1A86), Some(0xFE0C), Some(0x0012_0000))
        );
    }

    #[test]
    fn merge_serial_metadata_ignores_zero_and_overflow() {
        let ancestors = [
            UsbAncestorProps {
                vendor_id: Some(0),
                product_id: Some(0x1_0000),
                location_id: Some(0),
            },
            UsbAncestorProps {
                vendor_id: Some(0x534D),
                product_id: Some(0x2109),
                location_id: Some(0x0011_0000),
            },
        ];
        assert_eq!(
            merge_serial_metadata(&ancestors),
            (Some(0x534D), Some(0x2109), Some(0x0011_0000))
        );
        assert_eq!(merge_serial_metadata(&[]), (None, None, None));
    }

    #[test]
    fn enumerated_serial_ports_are_usb_callout_nodes() {
        for port in enumerate_serial_ports() {
            assert!(
                port.path.starts_with("/dev/cu."),
                "unexpected serial path {}",
                port.path
            );
            assert!(port.vendor_id.is_some() && port.product_id.is_some());
        }
    }
}
