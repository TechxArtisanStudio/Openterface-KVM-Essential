//! Win32 HID enumeration and feature-report backend.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::mem::size_of;

use ::windows::Win32::Devices::HumanInterfaceDevice::{
    HidD_FreePreparsedData, HidD_GetAttributes, HidD_GetFeature, HidD_GetHidGuid,
    HidD_GetManufacturerString, HidD_GetPreparsedData, HidD_GetProductString,
    HidD_GetSerialNumberString, HidD_SetFeature, HidP_GetCaps, HIDD_ATTRIBUTES, HIDP_CAPS,
    PHIDP_PREPARSED_DATA,
};
use ::windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_DEVICE_NOT_CONNECTED,
    ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, ERROR_SHARING_VIOLATION, GENERIC_READ, HANDLE,
};
use ::windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE,
    OPEN_EXISTING,
};
use ::windows::Win32::System::IO::DeviceIoControl;

use super::{for_each_device_interface, pcwstr, to_wide, wide_ptr_to_string};
use crate::hid_report::{
    normalize_feature_report, parse_feature_report_sizes, plan_get_feature_report,
    write_unnumbered_core_response,
};
use crate::match_rules::HidInterface;
use openterface_kvm_essential_core::{DeviceInfo, HidBackend, Status};

/// `IOCTL_HID_GET_REPORT_DESCRIPTOR` (`HID_CTL_CODE(0)`).
const IOCTL_HID_GET_REPORT_DESCRIPTOR: u32 = 0x000B_0003;

fn last_error_code() -> u32 {
    unsafe { GetLastError().0 }
}

fn hid_trace(message: &str) {
    if std::env::var_os("OPENTERFACE_KVM_ESSENTIAL_HID_TRACE").is_some() {
        eprintln!("[openterface-hid:win] {message}");
    }
}

fn hid_error_status(code: u32) -> Status {
    match code {
        code if code == ERROR_FILE_NOT_FOUND.0
            || code == ERROR_PATH_NOT_FOUND.0
            || code == ERROR_DEVICE_NOT_CONNECTED.0 =>
        {
            Status::NotFound
        }
        code if code == ERROR_ACCESS_DENIED.0 || code == ERROR_SHARING_VIOLATION.0 => Status::Busy,
        _ => Status::Io,
    }
}

/// Normalize a HID interface path for `CreateFileW`.
fn normalize_hid_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with(r"\\?\") || trimmed.starts_with(r"\\.\") {
        Some(trimmed.to_string())
    } else if trimmed.starts_with("hid#") || trimmed.starts_with("usb#") {
        Some(format!(r"\\?\{trimmed}"))
    } else {
        None
    }
}

unsafe fn hid_string(handle: HANDLE, kind: u8) -> String {
    let mut buffer = [0u16; 128];
    let bytes = (buffer.len() * 2) as u32;
    let ok = match kind {
        0 => HidD_GetProductString(handle, buffer.as_mut_ptr() as *mut c_void, bytes),
        1 => HidD_GetManufacturerString(handle, buffer.as_mut_ptr() as *mut c_void, bytes),
        _ => HidD_GetSerialNumberString(handle, buffer.as_mut_ptr() as *mut c_void, bytes),
    };
    if ok == 0 {
        return String::new();
    }
    wide_ptr_to_string(buffer.as_ptr(), buffer.len())
}

fn open_query_handle(path: &str) -> Option<HANDLE> {
    let wide = to_wide(path);
    unsafe {
        CreateFileW(
            pcwstr(&wide),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
        .ok()
    }
}

/// Query one HID interface through a zero-access handle.
fn query_hid_interface(path: &str) -> Option<HidInterface> {
    let handle = open_query_handle(path)?;
    let mut attributes = HIDD_ATTRIBUTES {
        Size: size_of::<HIDD_ATTRIBUTES>() as u32,
        ..Default::default()
    };
    let attributes_ok = unsafe { HidD_GetAttributes(handle, &mut attributes) != 0 };
    if !attributes_ok {
        unsafe {
            let _ = CloseHandle(handle);
        }
        return None;
    }
    let mut preparsed: PHIDP_PREPARSED_DATA = PHIDP_PREPARSED_DATA::default();
    let mut caps = HIDP_CAPS::default();
    let caps_ok = unsafe { HidD_GetPreparsedData(handle, &mut preparsed) != 0 };
    let (usage_page, usage, caps_ok) = if caps_ok {
        let status = unsafe { HidP_GetCaps(preparsed, &mut caps) };
        unsafe {
            let _ = HidD_FreePreparsedData(preparsed);
        }
        (caps.UsagePage, caps.Usage, status.0 >= 0)
    } else {
        (0, 0, false)
    };
    let product = unsafe { hid_string(handle, 0) };
    let manufacturer = unsafe { hid_string(handle, 1) };
    let serial_number = unsafe { hid_string(handle, 2) };
    unsafe {
        let _ = CloseHandle(handle);
    }
    Some(hid_interface_from_parts(
        path,
        attributes.VendorID,
        attributes.ProductID,
        if caps_ok { usage_page } else { 0 },
        if caps_ok { usage } else { 0 },
        product,
        manufacturer,
        serial_number,
    ))
}

/// Build a [`HidInterface`] from queried device attributes.
#[allow(clippy::too_many_arguments)]
fn hid_interface_from_parts(
    path: &str,
    vendor_id: u16,
    product_id: u16,
    usage_page: u16,
    usage: u16,
    product: String,
    manufacturer: String,
    serial_number: String,
) -> HidInterface {
    let lower = path.to_ascii_lowercase();
    let transport = if lower.contains("usb#") || lower.contains("vid_") {
        "USB"
    } else {
        "HID"
    };
    HidInterface {
        vendor_id,
        product_id,
        location: 0,
        usage_page,
        usage,
        product,
        manufacturer,
        serial_number,
        transport: transport.to_string(),
        path: path.to_string(),
    }
}

/// Enumerate HID interfaces visible through `HidD_GetHidGuid`.
pub fn enumerate_hid_devices() -> Vec<HidInterface> {
    let guid = unsafe { HidD_GetHidGuid() };
    let mut devices = Vec::new();
    for_each_device_interface(guid, |_set, entry| {
        if let Some(device) = query_hid_interface(&entry.path) {
            devices.push(device);
        }
    });
    devices.sort_by(|a, b| {
        (a.vendor_id, a.product_id, a.usage_page, a.path.clone()).cmp(&(
            b.vendor_id,
            b.product_id,
            b.usage_page,
            b.path.clone(),
        ))
    });
    devices.dedup_by(|a, b| a.path == b.path);
    devices
}

/// Alias used by the platform-neutral facade.
pub fn enumerate_hid_interfaces() -> Vec<HidInterface> {
    enumerate_hid_devices()
}

/// Read the raw HID report descriptor via `IOCTL_HID_GET_REPORT_DESCRIPTOR`.
///
/// The query uses a separate synchronous handle with zero access so the
/// overlapped I/O handle is not involved. Returns an empty descriptor when
/// the device/driver rejects the request (feature-report normalization then
/// passes reports through unchanged).
fn read_report_descriptor(path: &str) -> Vec<u8> {
    let Some(handle) = open_query_handle(path) else {
        return Vec::new();
    };
    let mut buffer = [0u8; 4096];
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            IOCTL_HID_GET_REPORT_DESCRIPTOR,
            None,
            0,
            Some(buffer.as_mut_ptr() as *mut c_void),
            buffer.len() as u32,
            Some(&mut returned),
            None,
        )
        .is_ok()
    };
    unsafe {
        let _ = CloseHandle(handle);
    }
    if ok && returned > 0 {
        buffer[..(returned as usize).min(buffer.len())].to_vec()
    } else {
        Vec::new()
    }
}

fn resolve_device_path(device: &DeviceInfo) -> Option<String> {
    let raw = device.hid_path();
    if let Some(path) = normalize_hid_path(&raw) {
        return Some(path);
    }
    let devices = enumerate_hid_interfaces();
    crate::find_hid_interface(&devices, device.vendor_id(), device.product_id(), &raw)
        .map(|interface| interface.path.clone())
}

/// Win32 HID feature-report backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsHidBackend;

/// Per-session HID device handle.
pub struct WindowsHidContext {
    path: String,
    handle: Option<HANDLE>,
    feature_report_sizes: BTreeMap<u8, usize>,
}

// HANDLE is a kernel object handle; Core calls the backend from a serialized
// worker thread, which Win32 allows for overlapped file handles.
unsafe impl Send for WindowsHidContext {}

impl WindowsHidContext {
    fn close_handle(&mut self) {
        if let Some(handle) = self.handle.take() {
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
        self.feature_report_sizes.clear();
    }
}

impl HidBackend for WindowsHidBackend {
    type Context = WindowsHidContext;

    fn create_context(&self, device: &DeviceInfo) -> Option<Self::Context> {
        let path = resolve_device_path(device)?;
        Some(WindowsHidContext {
            path,
            handle: None,
            feature_report_sizes: BTreeMap::new(),
        })
    }

    fn destroy_context(&self, mut context: Self::Context) {
        context.close_handle();
    }

    fn open(&self, context: &mut Self::Context) -> Status {
        if context.handle.is_some() {
            return Status::Ok;
        }
        let wide = to_wide(&context.path);
        let handle = unsafe {
            CreateFileW(
                pcwstr(&wide),
                GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                None,
            )
        };
        match handle {
            Ok(handle) => {
                let descriptor = read_report_descriptor(&context.path);
                let sizes = parse_feature_report_sizes(&descriptor);
                hid_trace(&format!(
                    "open path={} descriptor_len={} feature_sizes={:?}",
                    context.path,
                    descriptor.len(),
                    sizes
                ));
                context.feature_report_sizes = sizes;
                context.handle = Some(handle);
                Status::Ok
            }
            Err(_) => {
                let code = last_error_code();
                hid_trace(&format!("open failed path={} error={}", context.path, code));
                hid_error_status(code)
            }
        }
    }

    fn close(&self, context: &mut Self::Context) -> Status {
        context.close_handle();
        Status::Ok
    }

    fn send_feature_report(&self, context: &mut Self::Context, report: &[u8]) -> Status {
        let Some(handle) = context.handle else {
            return Status::Uninitialized;
        };
        if report.is_empty() {
            return Status::InvalidArgument;
        }
        let report_id_byte = report[0];
        let normalized = match normalize_feature_report(report, &context.feature_report_sizes) {
            Ok(normalized) => normalized,
            Err(status) => {
                hid_trace(&format!(
                    "set_report id=0x{:02x} len={} rejected (not in descriptor)",
                    report_id_byte,
                    report.len()
                ));
                return status;
            }
        };
        // Match the legacy transport: retry once unless the device vanished.
        for attempt in 0..2 {
            let ok = unsafe {
                HidD_SetFeature(
                    handle,
                    normalized.as_ptr() as *const c_void,
                    normalized.len() as u32,
                ) != 0
            };
            if ok {
                hid_trace(&format!(
                    "set_report id=0x{report_id_byte:02x} len={} ok",
                    normalized.len()
                ));
                return Status::Ok;
            }
            let code = last_error_code();
            hid_trace(&format!(
                "set_report id=0x{report_id_byte:02x} len={} failed error={}",
                normalized.len(),
                code
            ));
            if attempt == 1 || code == ERROR_DEVICE_NOT_CONNECTED.0 {
                return hid_error_status(code);
            }
        }
        Status::Io
    }

    fn get_feature_report(
        &self,
        context: &mut Self::Context,
        buffer: &mut [u8],
    ) -> Result<usize, Status> {
        let Some(handle) = context.handle else {
            return Err(Status::Uninitialized);
        };
        if buffer.is_empty() {
            return Err(Status::InvalidArgument);
        }
        let report_id = buffer[0];
        let plan = match plan_get_feature_report(buffer, &context.feature_report_sizes) {
            Ok(plan) => plan,
            Err(status) => {
                hid_trace(&format!(
                    "get_report id=0x{report_id:02x} len={} rejected (not in descriptor)",
                    buffer.len()
                ));
                return Err(status);
            }
        };
        if plan.unnumbered {
            // Unnumbered reports (report ID 0) omit the ID byte from the
            // wire buffer on Windows as well; prefix it back for Core.
            let mut report = vec![0u8; plan.native_len];
            let ok = unsafe {
                HidD_GetFeature(
                    handle,
                    report.as_mut_ptr() as *mut c_void,
                    plan.native_len as u32,
                ) != 0
            };
            if ok {
                let count = write_unnumbered_core_response(buffer, &report);
                hid_trace(&format!(
                    "get_report id=0x{report_id:02x} native_len={} ok",
                    plan.native_len
                ));
                return Ok(count);
            }
            let error = last_error_code();
            hid_trace(&format!(
                "get_report id=0x{report_id:02x} native_len={} failed error={error}",
                plan.native_len
            ));
            return Err(hid_error_status(error));
        }
        let length = plan.native_len;
        let mut report = vec![0u8; length];
        report[0] = report_id;
        let ok = unsafe {
            HidD_GetFeature(handle, report.as_mut_ptr() as *mut c_void, length as u32) != 0
        };
        if ok {
            let count = length.min(buffer.len());
            buffer[..count].copy_from_slice(&report[..count]);
            hid_trace(&format!("get_report id=0x{report_id:02x} len={length} ok"));
            return Ok(count);
        }
        let first_error = last_error_code();
        hid_trace(&format!(
            "get_report id=0x{report_id:02x} len={length} failed error={first_error}"
        ));
        // Legacy fallback when the descriptor is unknown: retry with explicit
        // report IDs 0x00 and 0x01.
        if context.feature_report_sizes.is_empty() {
            for fallback_id in [0x00u8, 0x01u8] {
                report.fill(0);
                report[0] = fallback_id;
                let ok = unsafe {
                    HidD_GetFeature(handle, report.as_mut_ptr() as *mut c_void, length as u32) != 0
                };
                if ok {
                    let count = length.min(buffer.len());
                    buffer[..count].copy_from_slice(&report[..count]);
                    return Ok(count);
                }
            }
        }
        Err(hid_error_status(first_error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_hid_paths_and_maps_errors() {
        assert_eq!(
            normalize_hid_path(r"\\?\hid#vid_345f&pid_2132").as_deref(),
            Some(r"\\?\hid#vid_345f&pid_2132")
        );
        assert_eq!(
            normalize_hid_path("hid#vid_345f&pid_2132").as_deref(),
            Some(r"\\?\hid#vid_345f&pid_2132")
        );
        assert_eq!(
            normalize_hid_path("usb#vid_345f&pid_2132").as_deref(),
            Some(r"\\?\usb#vid_345f&pid_2132")
        );
        assert_eq!(normalize_hid_path("   "), None);
        assert_eq!(normalize_hid_path("345f:2132@01140000"), None);

        assert_eq!(hid_error_status(ERROR_FILE_NOT_FOUND.0), Status::NotFound);
        assert_eq!(
            hid_error_status(ERROR_DEVICE_NOT_CONNECTED.0),
            Status::NotFound
        );
        assert_eq!(hid_error_status(ERROR_ACCESS_DENIED.0), Status::Busy);
        assert_eq!(hid_error_status(ERROR_SHARING_VIOLATION.0), Status::Busy);
        assert_eq!(hid_error_status(1234), Status::Io);
    }

    #[test]
    fn builds_hid_interfaces_from_descriptor_fixtures() {
        let path = r"\\?\hid#vid_345f&pid_2132&mi_04#9&3b41dfbe&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        // Contract: an unopened context reports Uninitialized and rejects
        // malformed feature reports before touching the device.
        let mut context = WindowsHidContext {
            path: r"\?\hid#vid_345f&pid_2132".into(),
            handle: None,
            feature_report_sizes: BTreeMap::new(),
        };
        let backend = WindowsHidBackend;
        assert_eq!(
            backend.send_feature_report(&mut context, &[1, 2]),
            Status::Uninitialized
        );
        assert_eq!(
            backend.get_feature_report(&mut context, &mut [0u8; 8]),
            Err(Status::Uninitialized)
        );
        context.handle = Some(HANDLE(std::ptr::null_mut()));
        assert_eq!(
            backend.send_feature_report(&mut context, &[]),
            Status::InvalidArgument
        );
        assert_eq!(
            backend.get_feature_report(&mut context, &mut []),
            Err(Status::InvalidArgument)
        );
        context.handle = None;
        let device = hid_interface_from_parts(
            path,
            0x345F,
            0x2132,
            0xFF00,
            0x0001,
            "USB2 Video".into(),
            "MACROSILICON".into(),
            String::new(),
        );
        assert_eq!(device.vendor_id, 0x345F);
        assert_eq!(device.product_id, 0x2132);
        assert_eq!(device.usage_page, 0xFF00);
        assert_eq!(device.transport, "USB");
        assert_eq!(device.path, path);
        assert_eq!(
            hid_interface_from_parts(
                r"\\?\root#hid#0000",
                0,
                0,
                0,
                0,
                String::new(),
                String::new(),
                String::new()
            )
            .transport,
            "HID"
        );
    }
}
