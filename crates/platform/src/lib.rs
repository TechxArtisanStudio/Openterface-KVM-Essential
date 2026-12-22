//! Device enumeration, camera/serial discovery and pure matching rules.
//!
//! - macOS: `system_profiler` / IOKit / POSIX backends
//! - Linux: sysfs `/sys/bus/usb/devices` + hidraw/termios backends
//! - Windows: SetupAPI + Win32 HID/serial backends
//!
//! The VID/PID classification ([`identify`]) and device matching
//! ([`match_rules`]) are pure and covered by host-independent unit tests.

pub mod camera;
pub mod enumerate;
pub mod hid_report;
pub mod identify;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod match_rules;
pub mod usb_parse;
#[cfg(target_os = "windows")]
pub mod windows;

pub use camera::{
    enumerate_cameras, parse_macos_camera_model_id, parse_macos_camera_unique_id,
    parse_macos_cameras, CameraDescriptor, MacCameraUniqueId,
};
pub use enumerate::{backend_name, enumerate_usb, UsbDevice};
pub use identify::{identify, DeviceIdentity, DeviceRole, Generation};
pub use match_rules::{
    match_devices, select_camera, select_hid_interface, select_serial_port, HidInterface,
    MatchedDevice, SerialPortDescriptor,
};

/// Enumerate HID interfaces as matching-rule inputs.
///
/// macOS converts IOKit HID devices (with their `"<vid>:<pid>@<location>"`
/// locator as `path`); Windows uses the SetupAPI device interface path;
/// Linux uses the `/dev/hidrawN` device node.
pub fn enumerate_hid_interfaces() -> Vec<HidInterface> {
    #[cfg(target_os = "macos")]
    {
        macos::enumerate_hid_devices()
            .iter()
            .map(|device| HidInterface {
                vendor_id: device.vendor_id,
                product_id: device.product_id,
                location: device.location_id,
                usage_page: device.usage_page,
                usage: device.usage,
                product: device.product.clone(),
                manufacturer: device.manufacturer.clone(),
                serial_number: device.serial_number.clone(),
                transport: device.transport.clone(),
                path: device.locator(),
            })
            .collect()
    }
    #[cfg(target_os = "linux")]
    {
        linux::enumerate_hid_interfaces()
    }
    #[cfg(target_os = "windows")]
    {
        windows::enumerate_hid_interfaces()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Vec::new()
    }
}

/// Locate the HID interface described by a `DeviceInfo`/match result.
///
/// `hid_path` may be an exact platform path (Windows interface path), a
/// macOS-style `"<vid>:<pid>@<location>"` locator, or empty (fall back to
/// VID/PID). Vendor-defined usage page `0xFF00` interfaces win.
pub fn find_hid_interface<'a>(
    devices: &'a [HidInterface],
    vendor_id: u16,
    product_id: u16,
    hid_path: &str,
) -> Option<&'a HidInterface> {
    let trimmed = hid_path.trim();
    if !trimmed.is_empty() {
        if let Some(exact) = devices.iter().find(|device| device.path == trimmed) {
            return Some(exact);
        }
    }
    let locator = parse_hid_locator(trimmed);
    let (vid, pid) = if let Some((vid, pid, _)) = locator {
        (vid, pid)
    } else if vendor_id != 0 || product_id != 0 {
        (vendor_id, product_id)
    } else {
        return None;
    };
    let mut candidates: Vec<&HidInterface> = devices
        .iter()
        .filter(|device| device.vendor_id == vid && device.product_id == pid)
        .collect();
    candidates.sort_by_key(|device| {
        (
            u8::from(device.usage_page != match_rules::VENDOR_DEFINED_USAGE_PAGE),
            device.location,
            device.path.clone(),
        )
    });
    if let Some((_, _, Some(location))) = locator {
        if let Some(device) = candidates.iter().find(|device| device.location == location) {
            return Some(device);
        }
    }
    candidates.first().copied()
}

/// Parse `"<vid>:<pid>@<location>"` (all hex, optional `0x` prefixes).
fn parse_hid_locator(path: &str) -> Option<(u16, u16, Option<u32>)> {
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

/// Enumerate serial callout devices with their USB metadata.
///
/// macOS walks the IOKit registry (`IOSerialBSDClient` -> parent USB device)
/// to attach VID/PID/location to each `/dev/cu.*` node; Windows enumerates
/// `GUID_DEVINTERFACE_COMPORT` through SetupAPI; Linux walks sysfs from
/// `/dev/ttyUSB*`/`/dev/ttyACM*` to their USB device ancestor.
pub fn enumerate_serial_ports() -> Vec<SerialPortDescriptor> {
    #[cfg(target_os = "macos")]
    {
        macos::enumerate_serial_ports()
    }
    #[cfg(target_os = "linux")]
    {
        linux::enumerate_serial_ports()
    }
    #[cfg(target_os = "windows")]
    {
        windows::enumerate_serial_ports()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Vec::new()
    }
}

/// Pick a default serial port when no matched device supplies one.
pub fn default_serial_port() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        macos::default_serial_port()
    }
    #[cfg(target_os = "linux")]
    {
        linux::default_serial_port()
    }
    #[cfg(target_os = "windows")]
    {
        windows::default_serial_port()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

/// Toggle DTR on a serial callout device for the legacy CH9329 USB-switch
/// pulse. Returns `true` when DTR could be both asserted and deasserted.
pub fn pulse_serial_dtr(path: &str, hold_ms: u64) -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::pulse_serial_dtr(path, std::time::Duration::from_millis(hold_ms))
    }
    #[cfg(target_os = "linux")]
    {
        linux::pulse_serial_dtr(path, std::time::Duration::from_millis(hold_ms))
    }
    #[cfg(target_os = "windows")]
    {
        windows::pulse_serial_dtr(path, std::time::Duration::from_millis(hold_ms))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = (path, hold_ms);
        false
    }
}

/// Register the host OS's real HID and serial backends with Core.
///
/// Returns the enumeration backend label on success (`"iokit+posix"` on
/// macOS, `"hidraw+posix"` on Linux, `"win32"` on Windows).
pub fn register_host_backends() -> openterface_kvm_essential_core::CoreResult<&'static str> {
    #[cfg(target_os = "macos")]
    {
        macos::register()
    }
    #[cfg(target_os = "linux")]
    {
        linux::register()
    }
    #[cfg(target_os = "windows")]
    {
        windows::register()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err(openterface_kvm_essential_core::CoreError::Status(
            openterface_kvm_essential_core::Status::NotSupported,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn interface(path: &str, usage_page: u16, location: u32) -> HidInterface {
        HidInterface {
            vendor_id: 0x345F,
            product_id: 0x2132,
            location,
            usage_page,
            usage: 0x0001,
            product: "USB2 Video".into(),
            manufacturer: "MACROSILICON".into(),
            serial_number: String::new(),
            transport: "USB".into(),
            path: path.into(),
        }
    }

    #[test]
    fn finds_hid_interface_by_exact_path_then_vendor_page() {
        let devices = vec![
            interface("path-a", 0x000C, 0),
            interface("path-b", 0xFF00, 0),
        ];
        let exact = find_hid_interface(&devices, 0x345F, 0x2132, "path-a").expect("exact");
        assert_eq!(exact.path, "path-a");
        let fallback = find_hid_interface(&devices, 0x345F, 0x2132, "").expect("fallback");
        assert_eq!(fallback.path, "path-b");

        let mac_style = vec![
            interface("345f:2132@00000001", 0x000C, 1),
            interface("345f:2132@00000002", 0xFF00, 2),
        ];
        let selected = find_hid_interface(&mac_style, 0, 0, "345f:2132@00000001").expect("locator");
        assert_eq!(selected.location, 1);
        assert!(find_hid_interface(&devices, 0x1234, 0x5678, "").is_none());
    }

    #[test]
    fn parses_hid_locators_and_rejects_bad_input() {
        assert_eq!(
            parse_hid_locator("345f:2132@01140000"),
            Some((0x345F, 0x2132, Some(0x0114_0000)))
        );
        assert_eq!(parse_hid_locator("1a86:fe0c"), Some((0x1A86, 0xFE0C, None)));
        assert_eq!(parse_hid_locator(""), None);
        assert_eq!(parse_hid_locator("not-a-locator"), None);
        assert_eq!(parse_hid_locator(r"\\?\hid#vid_345f"), None);
    }
}
