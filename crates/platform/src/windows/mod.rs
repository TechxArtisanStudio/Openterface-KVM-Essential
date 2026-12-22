//! Windows host backends: SetupAPI enumeration, Win32 HID feature reports and
//! Win32 serial ports.
//!
//! Enumeration talks to SetupAPI directly instead of spawning PowerShell on
//! every hot-plug poll. HID devices are opened with `GENERIC_READ` and
//! `FILE_FLAG_OVERLAPPED` (the legacy transport contract), and Core feature
//! reports are aligned to the device's report descriptor before IO.

mod hid;
mod serial;
mod usb;

use std::mem::size_of;

use ::windows::core::{GUID, PCWSTR};
use ::windows::Win32::Devices::DeviceAndDriverInstallation::{
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInterfaceDetailW, SetupDiGetDeviceInterfacePropertyW,
    SetupDiGetDeviceRegistryPropertyW, DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO,
    SETUP_DI_REGISTRY_PROPERTY, SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
    SP_DEVINFO_DATA,
};
use ::windows::Win32::Devices::Properties::DEVPROPTYPE;
use ::windows::Win32::Foundation::DEVPROPKEY;

pub use hid::{enumerate_hid_devices, enumerate_hid_interfaces, WindowsHidBackend};
pub use serial::{
    default_serial_port, enumerate_serial_ports, normalize_serial_path, pulse_serial_dtr,
    WindowsSerialBackend,
};
pub use usb::enumerate_usb_devices;

pub const BACKEND_NAME: &str = "win32";

/// `GUID_DEVINTERFACE_USB_DEVICE` (whole USB device nodes).
pub(crate) const GUID_DEVINTERFACE_USB_DEVICE: GUID =
    GUID::from_u128(0xa5dcbf10_6530_11d2_901f_00c04fb951ed);
/// `GUID_DEVINTERFACE_COMPORT` (serial ports).
pub(crate) const GUID_DEVINTERFACE_COMPORT: GUID =
    GUID::from_u128(0x86e0d1e0_8089_11d0_9ce4_08003e301f73);

/// Register the Windows HID and serial backends with Core.
pub fn register() -> openterface_kvm_essential_core::CoreResult<&'static str> {
    let _registration: openterface_kvm_essential_core::BackendRegistration =
        openterface_kvm_essential_core::register_backends(WindowsHidBackend, WindowsSerialBackend)?;
    Ok(BACKEND_NAME)
}

/// Parsed USB VID/PID and instance segment from a Windows device path like
/// `\\?\usb#vid_345f&pid_2132#8&2386f4fb&0&0000#{guid}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedUsbPath {
    pub vendor_id: u16,
    pub product_id: u16,
    pub instance: String,
}

pub(crate) fn parse_usb_path(path: &str) -> Option<ParsedUsbPath> {
    let lower = path.to_ascii_lowercase();
    let vid = hex_after(&lower, "vid_")?;
    let pid = hex_after(&lower, "pid_")?;
    let instance = lower
        .split('#')
        .collect::<Vec<_>>()
        .windows(2)
        .find_map(|pair| {
            if pair[0].contains("vid_") && pair[0].contains("pid_") {
                let candidate = pair[1].trim_matches(|c| c == '{' || c == '}');
                if candidate.is_empty() || candidate.starts_with('{') {
                    None
                } else {
                    Some(candidate.to_string())
                }
            } else {
                None
            }
        })
        .unwrap_or_default();
    Some(ParsedUsbPath {
        vendor_id: vid,
        product_id: pid,
        instance,
    })
}

/// Parse the 4 hex digits following `marker` in an already-lowercased string.
pub(crate) fn hex_after(lower: &str, marker: &str) -> Option<u16> {
    let start = lower.find(marker)? + marker.len();
    let hex = lower.get(start..start + 4)?;
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u16::from_str_radix(hex, 16).ok()
}

/// Convert a UTF-16 NUL-terminated buffer (or byte buffer from a device
/// property) into a Rust string.
pub(crate) fn wide_bytes_to_string(bytes: &[u8]) -> String {
    let mut units = Vec::with_capacity(bytes.len() / 2);
    for chunk in bytes.chunks_exact(2) {
        let unit = u16::from_le_bytes([chunk[0], chunk[1]]);
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    String::from_utf16_lossy(&units)
}

pub(crate) fn wide_ptr_to_string(ptr: *const u16, max_units: usize) -> String {
    if ptr.is_null() || max_units == 0 {
        return String::new();
    }
    let mut units = Vec::new();
    for index in 0..max_units {
        let unit = unsafe { *ptr.add(index) };
        if unit == 0 {
            break;
        }
        units.push(unit);
    }
    String::from_utf16_lossy(&units)
}

pub(crate) fn to_wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

pub(crate) fn pcwstr(wide: &[u16]) -> PCWSTR {
    PCWSTR(wide.as_ptr())
}

/// One interface enumerated from SetupAPI, with its owning device info.
pub(crate) struct EnumeratedInterface {
    pub path: String,
    pub interface_data: SP_DEVICE_INTERFACE_DATA,
    pub device_info: SP_DEVINFO_DATA,
}

/// Enumerate present device interfaces for `class_guid`.
///
/// The callback receives the still-open device information set so it can
/// query registry/interface properties before the set is destroyed.
pub(crate) fn for_each_device_interface(
    class_guid: GUID,
    mut visit: impl FnMut(&HDEVINFO, &EnumeratedInterface),
) {
    unsafe {
        let set = match SetupDiGetClassDevsW(
            Some(&class_guid),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        ) {
            Ok(set) => set,
            Err(_) => return,
        };
        let mut index = 0u32;
        loop {
            let mut interface_data = SP_DEVICE_INTERFACE_DATA {
                cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInterfaces(set, None, &class_guid, index, &mut interface_data)
                .is_err()
            {
                break;
            }
            index += 1;
            let mut required = 0u32;
            let _ = SetupDiGetDeviceInterfaceDetailW(
                set,
                &interface_data,
                None,
                0,
                Some(&mut required),
                None,
            );
            if required < size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32 {
                continue;
            }
            let words = (required as usize).div_ceil(size_of::<u64>());
            let mut storage = vec![0u64; words];
            let detail = storage.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            let mut device_info = SP_DEVINFO_DATA {
                cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiGetDeviceInterfaceDetailW(
                set,
                &interface_data,
                Some(detail),
                required,
                Some(&mut required),
                Some(&mut device_info),
            )
            .is_err()
            {
                continue;
            }
            let path_ptr = std::ptr::addr_of!((*detail).DevicePath) as *const u16;
            let max_units = (required as usize).saturating_sub(4) / 2;
            let path = wide_ptr_to_string(path_ptr, max_units);
            if path.is_empty() {
                continue;
            }
            let entry = EnumeratedInterface {
                path,
                interface_data,
                device_info,
            };
            visit(&set, &entry);
        }
        let _ = SetupDiDestroyDeviceInfoList(set);
    }
}

/// Read a registry property as a UTF-16 string from an enumerated device.
pub(crate) fn registry_property_string(
    set: &HDEVINFO,
    device_info: &SP_DEVINFO_DATA,
    property: SETUP_DI_REGISTRY_PROPERTY,
) -> Option<String> {
    unsafe {
        let mut buffer = vec![0u8; 512];
        let mut required = 0u32;
        let mut reg_type = 0u32;
        let result = SetupDiGetDeviceRegistryPropertyW(
            *set,
            device_info,
            property,
            Some(&mut reg_type),
            Some(&mut buffer),
            Some(&mut required),
        );
        if result.is_err() {
            if required == 0 || required as usize <= buffer.len() {
                return None;
            }
            buffer.resize(required as usize, 0);
            SetupDiGetDeviceRegistryPropertyW(
                *set,
                device_info,
                property,
                Some(&mut reg_type),
                Some(&mut buffer),
                Some(&mut required),
            )
            .ok()?;
        }
        let text = wide_bytes_to_string(&buffer);
        (!text.is_empty()).then_some(text)
    }
}

/// Read a device interface property as raw bytes.
pub(crate) fn interface_property_bytes(
    set: &HDEVINFO,
    interface_data: &SP_DEVICE_INTERFACE_DATA,
    key: &DEVPROPKEY,
) -> Option<Vec<u8>> {
    unsafe {
        let mut buffer = vec![0u8; 512];
        let mut required = 0u32;
        let mut property_type = DEVPROPTYPE::default();
        let result = SetupDiGetDeviceInterfacePropertyW(
            *set,
            interface_data,
            key,
            &mut property_type,
            Some(&mut buffer),
            Some(&mut required),
            0,
        );
        if result.is_err() {
            if required == 0 || required as usize <= buffer.len() {
                return None;
            }
            buffer.resize(required as usize, 0);
            SetupDiGetDeviceInterfacePropertyW(
                *set,
                interface_data,
                key,
                &mut property_type,
                Some(&mut buffer),
                Some(&mut required),
                0,
            )
            .ok()?;
        }
        buffer.truncate(required as usize);
        Some(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_usb_device_interface_paths() {
        let path =
            r"\\?\usb#vid_345f&pid_2132#8&2386f4fb&0&0000#{a5dcbf10-6530-11d2-901f-00c04fb951ed}";
        let parsed = parse_usb_path(path).expect("parsed");
        assert_eq!(parsed.vendor_id, 0x345F);
        assert_eq!(parsed.product_id, 0x2132);
        assert_eq!(parsed.instance, "8&2386f4fb&0&0000");

        let hid = r"\\?\hid#vid_345f&pid_2132&mi_01&col02#8&1a2b3c4d&0&0001#{4d1e55b2-f16f-11cf-88cb-001111000030}";
        let parsed = parse_usb_path(hid).expect("parsed");
        assert_eq!(parsed.vendor_id, 0x345F);
        assert_eq!(parsed.product_id, 0x2132);
        assert_eq!(parsed.instance, "8&1a2b3c4d&0&0001");

        let serial = r"\\?\usb#vid_1a86&pid_fe0c&mi_00#7&2f4c1b3a&0&0000#{86e0d1e0-8089-11d0-9ce4-08003e301f73}";
        let parsed = parse_usb_path(serial).expect("parsed");
        assert_eq!(parsed.vendor_id, 0x1A86);
        assert_eq!(parsed.product_id, 0xFE0C);
        assert_eq!(parsed.instance, "7&2f4c1b3a&0&0000");

        assert!(parse_usb_path(r"ACPI\PNP0501\1").is_none());
        assert!(parse_usb_path("").is_none());
    }

    #[test]
    fn converts_wide_buffers_without_trailing_nul() {
        let wide = to_wide("USB 串行设备 (COM15)");
        let bytes: Vec<u8> = wide.iter().flat_map(|unit| unit.to_le_bytes()).collect();
        assert_eq!(wide_bytes_to_string(&bytes), "USB 串行设备 (COM15)");
        assert_eq!(wide_bytes_to_string(&[0, 0, b'A', 0]), "");
        assert_eq!(
            wide_ptr_to_string(to_wide("Openterface").as_ptr(), 64),
            "Openterface"
        );
    }
}
