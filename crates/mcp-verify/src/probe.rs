//! Read-only hardware probe for the firmware verification service.
//!
//! Uses the platform device matcher and `kvm::ChipSession` to report the
//! attached Openterface video chip and its MS21xx firmware version, plus any
//! WCH control chip exposed in USB ISP bootloader mode (VID 0x4348 /
//! PID 0x55E0). Nothing is written to the device.

use openterface_kvm_essential_kvm::ChipSession;
use openterface_kvm_essential_platform::{
    enumerate_cameras, enumerate_hid_interfaces, enumerate_serial_ports, enumerate_usb,
    match_devices,
};
use serde::Serialize;

/// WCH USB ISP bootloader identifiers (same values as `firmware::wch`).
pub const WCH_VID: u16 = 0x4348;
pub const WCH_PID: u16 = 0x55E0;

/// One matched Openterface device and the firmware probe result.
#[derive(Debug, Clone, Serialize)]
pub struct ProbeDevice {
    pub device_id: String,
    pub profile: String,
    pub generation: String,
    pub video_chip: String,
    pub serial_chip: Option<String>,
    pub hid_path: Option<String>,
    pub serial_path: Option<String>,
    pub camera_path: Option<String>,
    /// Chip reported by the opened HID session when it differs from the matcher.
    pub detected_chip: Option<String>,
    pub firmware_version: Option<String>,
    pub firmware_numeric: Option<String>,
    pub firmware_code: Option<u32>,
    pub probe_error: Option<String>,
}

/// A WCH control chip currently in USB ISP bootloader mode.
#[derive(Debug, Clone, Serialize)]
pub struct WchIspDevice {
    pub id: String,
    pub name: String,
    pub manufacturer: String,
    pub serial_number: String,
    pub location: String,
}

/// Outcome of [`probe_firmware_device`].
#[derive(Debug, Clone, Serialize)]
pub struct ProbeReport {
    /// True when every matched device answered with a readable firmware
    /// version, or when only a WCH ISP bootloader device is present.
    pub ok: bool,
    pub usb_device_count: usize,
    pub matched_device_count: usize,
    pub devices: Vec<ProbeDevice>,
    pub wch_isp_devices: Vec<WchIspDevice>,
    pub summary: String,
}

/// Probe attached hardware without modifying it.
pub fn probe_firmware_device() -> ProbeReport {
    // The MCP verification service is a standalone process: register the real
    // host HID/serial backends with Core before opening any HID session.
    let _ = openterface_kvm_essential_platform::register_host_backends();
    let usb = enumerate_usb();
    let hid = enumerate_hid_interfaces();
    let cameras = enumerate_cameras();
    let serial_ports = enumerate_serial_ports();
    let matched = match_devices(&usb, &hid, &cameras, &serial_ports);

    let mut devices = Vec::with_capacity(matched.len());
    for device in &matched {
        let mut probe = ProbeDevice {
            device_id: device.device_id.clone(),
            profile: device.profile.clone(),
            generation: device.generation.label().to_string(),
            video_chip: device.video_chip.label().to_string(),
            serial_chip: device.serial_chip.map(|chip| chip.label().to_string()),
            hid_path: device.hid_path.clone(),
            serial_path: device.serial_path.clone(),
            camera_path: device.camera_path.clone(),
            detected_chip: None,
            firmware_version: None,
            firmware_numeric: None,
            firmware_code: None,
            probe_error: None,
        };
        // Match the preview session: prefer the whole-device control profile
        // (full capability set) and fall back to the video profile when the
        // HID session cannot be opened through it.
        let mut candidates = Vec::new();
        if let Some(info) = device.control_device_info() {
            candidates.push(info);
        }
        if let Some(info) = device.video_device_info() {
            let duplicate = candidates
                .iter()
                .any(|existing| existing.profile_id() == info.profile_id());
            if !duplicate {
                candidates.push(info);
            }
        }
        if candidates.is_empty() {
            probe.probe_error =
                Some("device has no control DeviceInfo (no HID or serial path)".to_string());
        } else {
            let mut last_error = None;
            for info in candidates {
                match ChipSession::open(&info) {
                    Ok(session) => {
                        probe.detected_chip = Some(session.chip().label().to_string());
                        match session.firmware() {
                            Some(firmware) => {
                                probe.firmware_version = Some(firmware.label());
                                probe.firmware_numeric = Some(firmware.numeric_label());
                                probe.firmware_code = Some(firmware.code);
                            }
                            None => {
                                probe.probe_error = Some(
                                    "chip session opened but firmware version is unreadable"
                                        .to_string(),
                                );
                            }
                        }
                        let _ = session.close();
                        last_error = None;
                        break;
                    }
                    Err(error) => {
                        last_error = Some(error.to_string());
                    }
                }
            }
            if probe.detected_chip.is_none() {
                probe.probe_error = last_error.or(probe.probe_error);
            }
        }
        devices.push(probe);
    }

    let wch_isp_devices: Vec<WchIspDevice> = usb
        .iter()
        .filter(|node| node.vendor_id == WCH_VID && node.product_id == WCH_PID)
        .map(|node| WchIspDevice {
            id: node.id_string(),
            name: node.name.clone(),
            manufacturer: node.manufacturer.clone(),
            serial_number: node.serial_number.clone(),
            location: node.location.clone(),
        })
        .collect();

    let ok = if devices.is_empty() {
        !wch_isp_devices.is_empty()
    } else {
        devices.iter().all(|device| device.probe_error.is_none())
    };

    let summary = if devices.is_empty() && wch_isp_devices.is_empty() {
        format!(
            "no Openterface device found ({} USB device(s) enumerated)",
            usb.len()
        )
    } else if devices.is_empty() {
        format!(
            "{} WCH USB ISP bootloader device(s) found, no video device matched",
            wch_isp_devices.len()
        )
    } else {
        let parts: Vec<String> = devices
            .iter()
            .map(|device| {
                let firmware = device
                    .firmware_version
                    .as_deref()
                    .unwrap_or("firmware unreadable");
                let chip = device
                    .detected_chip
                    .as_deref()
                    .unwrap_or(&device.video_chip);
                format!("{} ({chip}, firmware {firmware})", device.device_id)
            })
            .collect();
        parts.join("; ")
    };

    ProbeReport {
        ok,
        usb_device_count: usb.len(),
        matched_device_count: matched.len(),
        devices,
        wch_isp_devices,
        summary,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_is_self_consistent_and_serializable() {
        let report = probe_firmware_device();
        assert_eq!(report.matched_device_count, report.devices.len());
        let expected_ok = if report.devices.is_empty() {
            !report.wch_isp_devices.is_empty()
        } else {
            report
                .devices
                .iter()
                .all(|device| device.probe_error.is_none())
        };
        assert_eq!(report.ok, expected_ok, "{}", report.summary);
        for device in &report.devices {
            if let Some(code) = device.firmware_code {
                assert!(device.firmware_version.is_some());
                assert!(device.firmware_numeric.is_some());
                assert!(code > 0);
            }
        }
        let value = serde_json::to_value(&report).expect("serialize probe report");
        assert!(value["devices"].is_array());
        assert!(value["wch_isp_devices"].is_array());
        assert!(value["summary"].is_string());
    }
}
