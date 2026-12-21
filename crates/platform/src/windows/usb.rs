//! Native USB device enumeration through SetupAPI.

use std::collections::BTreeMap;

use super::{
    for_each_device_interface, parse_usb_path, registry_property_string, EnumeratedInterface,
    GUID_DEVINTERFACE_USB_DEVICE,
};
use crate::enumerate::UsbDevice;
use ::windows::Win32::Devices::DeviceAndDriverInstallation::{
    SPDRP_DEVICEDESC, SPDRP_FRIENDLYNAME, SPDRP_MFG,
};

/// Build a [`UsbDevice`] from one SetupAPI interface path and its properties.
fn usb_device_from_interface(path: &str, name: String, manufacturer: String) -> Option<UsbDevice> {
    let parsed = parse_usb_path(path)?;
    Some(UsbDevice {
        vendor_id: parsed.vendor_id,
        product_id: parsed.product_id,
        name,
        manufacturer,
        serial_number: String::new(),
        location: parsed.instance,
        backend: "setupapi".to_string(),
    })
}

/// Enumerate whole USB device nodes (`GUID_DEVINTERFACE_USB_DEVICE`).
///
/// Composite devices expose one node per physical device with the USB device
/// VID/PID, matching the IOKit `IOUSBHostDevice` view used on macOS.
pub fn enumerate_usb_devices() -> Vec<UsbDevice> {
    let mut devices: BTreeMap<(u16, u16, String), UsbDevice> = BTreeMap::new();
    for_each_device_interface(GUID_DEVINTERFACE_USB_DEVICE, |set, entry| {
        let EnumeratedInterface {
            path, device_info, ..
        } = entry;
        let name = registry_property_string(set, device_info, SPDRP_FRIENDLYNAME)
            .or_else(|| registry_property_string(set, device_info, SPDRP_DEVICEDESC))
            .unwrap_or_default();
        let manufacturer =
            registry_property_string(set, device_info, SPDRP_MFG).unwrap_or_default();
        let Some(device) = usb_device_from_interface(path, name, manufacturer) else {
            return;
        };
        let key = (device.vendor_id, device.product_id, device.location.clone());
        devices.entry(key).or_insert(device);
    });
    devices.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_usb_devices_from_interface_fixtures() {
        let video_path =
            r"\\?\usb#vid_345f&pid_2132#8&2386f4fb&0&0000#{a5dcbf10-6530-11d2-901f-00c04fb951ed}";
        let video = usb_device_from_interface(video_path, "Openterface".into(), "Microsoft".into())
            .expect("video fixture");
        assert_eq!(video.vendor_id, 0x345F);
        assert_eq!(video.product_id, 0x2132);
        assert_eq!(video.name, "Openterface");
        assert_eq!(video.manufacturer, "Microsoft");
        assert_eq!(video.location, "8&2386f4fb&0&0000");
        assert_eq!(video.backend, "setupapi");

        let serial_path =
            r"\\?\usb#vid_1a86&pid_fe0c#02615c0d1101#{a5dcbf10-6530-11d2-901f-00c04fb951ed}";
        let serial = usb_device_from_interface(
            serial_path,
            "USB 串行设备 (COM15)".into(),
            "Microsoft".into(),
        )
        .expect("serial fixture");
        assert_eq!(serial.vendor_id, 0x1A86);
        assert_eq!(serial.product_id, 0xFE0C);
        assert_eq!(serial.location, "02615c0d1101");
        assert_eq!(serial.name, "USB 串行设备 (COM15)");

        assert!(
            usb_device_from_interface(r"ACPI\PNP0501\1", String::new(), String::new()).is_none()
        );
    }
}
