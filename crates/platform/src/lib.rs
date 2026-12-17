//! Device enumeration, camera/serial discovery and pure matching rules.
//!
//! - macOS: `system_profiler` / IOKit / POSIX backends
//! - Linux: sysfs `/sys/bus/usb/devices`
//! - Windows: PowerShell `Win32_PnPEntity` CIM query
//!
//! The VID/PID classification ([`identify`]) and device matching
//! ([`match_rules`]) are pure and covered by host-independent unit tests.

pub mod camera;
pub mod enumerate;
pub mod identify;
#[cfg(target_os = "macos")]
pub mod macos;
pub mod match_rules;
pub mod usb_parse;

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
/// locator as `path`); other hosts return an empty list until their
/// enumerators are implemented.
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
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

/// Enumerate serial callout devices with their USB metadata.
///
/// macOS walks the IOKit registry (`IOSerialBSDClient` -> parent USB device)
/// to attach VID/PID/location to each `/dev/cu.*` node. Other hosts return an
/// empty list until their enumerators are implemented.
pub fn enumerate_serial_ports() -> Vec<SerialPortDescriptor> {
    #[cfg(target_os = "macos")]
    {
        macos::enumerate_serial_ports()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

/// Toggle DTR on a serial callout device for the legacy CH9329 USB-switch
/// pulse. Returns `true` when DTR could be both asserted and deasserted.
pub fn pulse_serial_dtr(path: &str, hold_ms: u64) -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::pulse_serial_dtr(path, std::time::Duration::from_millis(hold_ms))
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (path, hold_ms);
        false
    }
}

/// Register the host OS's real HID and serial backends with Core.
///
/// Returns the enumeration backend label on success (e.g. `"iokit+posix"`).
/// Non-macOS hosts currently have no real backend implementation in Phase 0.
pub fn register_host_backends() -> openterface_core::CoreResult<&'static str> {
    #[cfg(target_os = "macos")]
    {
        macos::register()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(openterface_core::CoreError::Status(
            openterface_core::Status::NotSupported,
        ))
    }
}
