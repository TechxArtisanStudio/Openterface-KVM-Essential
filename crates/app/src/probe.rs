//! `--probe` report construction and rendering (text + JSON).

use openterface_core::{core_native_version, core_version, core_version_string};
use openterface_platform::{backend_name, UsbDevice};
use serde::Serialize;

/// One enumerated USB device as shown by `--probe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProbeDevice {
    pub vendor_id: u16,
    pub product_id: u16,
    /// `"534d:2109"` style identifier.
    pub id: String,
    pub name: String,
    pub manufacturer: String,
    pub serial_number: String,
    pub location: String,
    pub matched: bool,
    pub role: Option<String>,
    pub generation: Option<String>,
    pub video_chip: Option<String>,
    pub serial_chip: Option<String>,
}

impl ProbeDevice {
    pub fn from_usb(device: &UsbDevice) -> Self {
        let identity = device.identity();
        Self {
            vendor_id: device.vendor_id,
            product_id: device.product_id,
            id: device.id_string(),
            name: device.name.clone(),
            manufacturer: device.manufacturer.clone(),
            serial_number: device.serial_number.clone(),
            location: device.location.clone(),
            matched: identity.is_some(),
            role: identity.map(|id| id.role.label().to_string()),
            generation: identity.map(|id| id.generation.label().to_string()),
            video_chip: identity.map(|id| id.video_chip.label().to_string()),
            serial_chip: identity
                .and_then(|id| id.serial_chip)
                .map(|chip| chip.label().to_string()),
        }
    }
}

/// Full diagnostic report printed by `openterface --probe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProbeReport {
    pub app_version: String,
    pub core_version: String,
    pub core_native_version: String,
    pub core_version_string: String,
    pub usb_backend: String,
    pub total_usb_devices: usize,
    pub matched_devices: usize,
    pub devices: Vec<ProbeDevice>,
}

/// Build a report from an enumeration snapshot.
///
/// `matched_devices` always counts supported nodes among *all* devices, even
/// when `include_unmatched` is false and only matched entries are listed.
pub fn build_report(all_devices: Vec<UsbDevice>, include_unmatched: bool) -> ProbeReport {
    let total_usb_devices = all_devices.len();
    let mut devices: Vec<ProbeDevice> = all_devices.iter().map(ProbeDevice::from_usb).collect();
    let matched_devices = devices.iter().filter(|device| device.matched).count();
    if !include_unmatched {
        devices.retain(|device| device.matched);
    }
    ProbeReport {
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        core_version: core_version().to_string(),
        core_native_version: core_native_version().to_string(),
        core_version_string: core_version_string(),
        usb_backend: backend_name().to_string(),
        total_usb_devices,
        matched_devices,
        devices,
    }
}

/// Human-readable report for terminals.
pub fn render_text(report: &ProbeReport) -> String {
    let mut out = String::new();
    out.push_str("Openterface probe\n");
    out.push_str(&format!("  app version: {}\n", report.app_version));
    if report.core_version_string.is_empty() {
        out.push_str(&format!("  core version: {}\n", report.core_version));
    } else {
        out.push_str(&format!(
            "  core version: {} ({})\n",
            report.core_version, report.core_version_string
        ));
    }
    out.push_str(&format!(
        "  core native version: {}\n",
        report.core_native_version
    ));
    out.push_str(&format!("  usb backend: {}\n", report.usb_backend));
    out.push_str(&format!(
        "  usb devices: {} total, {} matched\n",
        report.total_usb_devices, report.matched_devices
    ));

    if report.devices.is_empty() {
        if report.matched_devices == 0 {
            out.push_str(
                "  (no supported Openterface devices found; use --all to list every USB device)\n",
            );
        }
        return out;
    }

    for device in &report.devices {
        if device.matched {
            out.push_str(&format!(
                "  [match] {}  role={}  generation={}  video_chip={}  serial_chip={}",
                device.id,
                device.role.as_deref().unwrap_or("-"),
                device.generation.as_deref().unwrap_or("-"),
                device.video_chip.as_deref().unwrap_or("-"),
                device.serial_chip.as_deref().unwrap_or("-"),
            ));
        } else {
            out.push_str(&format!("  [other] {}", device.id));
        }
        if !device.name.is_empty() {
            out.push_str(&format!("  name=\"{}\"", device.name));
        }
        if !device.manufacturer.is_empty() {
            out.push_str(&format!("  manufacturer=\"{}\"", device.manufacturer));
        }
        if !device.location.is_empty() {
            out.push_str(&format!("  location=\"{}\"", device.location));
        }
        out.push('\n');
    }
    out
}

/// Pretty-printed JSON report.
pub fn render_json(report: &ProbeReport) -> String {
    serde_json::to_string_pretty(report)
        .unwrap_or_else(|error| format!("{{\"error\":\"{error}\"}}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use openterface_platform::identify;

    fn usb(vid: u16, pid: u16, name: &str, location: &str) -> UsbDevice {
        UsbDevice {
            vendor_id: vid,
            product_id: pid,
            name: name.to_string(),
            manufacturer: "Test".to_string(),
            serial_number: String::new(),
            location: location.to_string(),
            backend: "test".to_string(),
        }
    }

    fn snapshot() -> Vec<UsbDevice> {
        vec![
            usb(0x534D, 0x2109, "Openterface Mini-KVM", "1-2"),
            usb(0x1A86, 0x7523, "USB Serial", "1-3"),
            usb(0x345F, 0x2132, "KVM-GO", "2-1"),
            usb(0x345F, 0x2109, "Openterface V3", "2-2"),
            usb(0x1A86, 0xFE0C, "USB Single Serial", "2-3"),
            usb(0x046D, 0xC52B, "USB Receiver", "3-1"),
        ]
    }

    #[test]
    fn identifies_all_supported_nodes_in_snapshot() {
        let report = build_report(snapshot(), false);
        assert_eq!(report.total_usb_devices, 6);
        assert_eq!(report.matched_devices, 5);
        assert_eq!(report.devices.len(), 5);
        assert!(report.devices.iter().all(|device| device.matched));

        let mini = report
            .devices
            .iter()
            .find(|device| device.id == "534d:2109")
            .expect("mini composite");
        assert_eq!(mini.role.as_deref(), Some("video_composite"));
        assert_eq!(mini.generation.as_deref(), Some("mini-kvm"));
        assert_eq!(mini.video_chip.as_deref(), Some("MS2109"));
        assert_eq!(mini.serial_chip, None);

        let ch9329 = report
            .devices
            .iter()
            .find(|device| device.id == "1a86:7523")
            .expect("ch9329 serial");
        assert_eq!(ch9329.role.as_deref(), Some("serial"));
        assert_eq!(ch9329.generation.as_deref(), Some("mini-kvm"));
        assert_eq!(ch9329.serial_chip.as_deref(), Some("CH9329"));

        let gen3 = report
            .devices
            .iter()
            .find(|device| device.id == "345f:2132")
            .expect("kvm-go composite");
        assert_eq!(gen3.generation.as_deref(), Some("kvm-go-gen3"));
        assert_eq!(gen3.video_chip.as_deref(), Some("MS2130S"));

        let v3 = report
            .devices
            .iter()
            .find(|device| device.id == "345f:2109")
            .expect("v3 composite");
        assert_eq!(v3.generation.as_deref(), Some("v3"));
        assert_eq!(v3.video_chip.as_deref(), Some("MS2109S"));

        let ch32 = report
            .devices
            .iter()
            .find(|device| device.id == "1a86:fe0c")
            .expect("ch32v208 serial");
        assert_eq!(ch32.serial_chip.as_deref(), Some("CH32V208"));
        assert_eq!(ch32.generation.as_deref(), Some("unknown"));
    }

    #[test]
    fn include_unmatched_flag_lists_other_devices() {
        let filtered = build_report(snapshot(), false);
        let full = build_report(snapshot(), true);
        assert_eq!(full.total_usb_devices, 6);
        assert_eq!(full.matched_devices, 5);
        assert_eq!(full.devices.len(), 6);
        let other = full
            .devices
            .iter()
            .find(|device| device.id == "046d:c52b")
            .expect("unrelated device");
        assert!(!other.matched);
        assert_eq!(other.role, None);

        let text = render_text(&full);
        assert!(text.contains("[other] 046d:c52b"));
        let filtered_text = render_text(&filtered);
        assert!(!filtered_text.contains("046d:c52b"));
    }

    #[test]
    fn text_report_contains_versions_and_generations() {
        let report = build_report(snapshot(), false);
        let text = render_text(&report);
        assert!(text.contains("Openterface probe"));
        assert!(text.contains(&format!("app version: {}", env!("CARGO_PKG_VERSION"))));
        assert!(text.contains(&report.core_version));
        assert!(text.contains(&report.core_native_version));
        assert!(text.contains("usb devices: 6 total, 5 matched"));
        assert!(text.contains("[match] 534d:2109"));
        assert!(text.contains("generation=mini-kvm"));
        assert!(text.contains("video_chip=MS2130S"));
        assert!(text.contains("serial_chip=CH32V208"));
        assert!(text.contains("name=\"Openterface Mini-KVM\""));
    }

    #[test]
    fn empty_snapshot_reports_no_devices() {
        let report = build_report(Vec::new(), false);
        assert_eq!(report.total_usb_devices, 0);
        assert_eq!(report.matched_devices, 0);
        let text = render_text(&report);
        assert!(text.contains("usb devices: 0 total, 0 matched"));
        assert!(text.contains("no supported Openterface devices found"));
    }

    #[test]
    fn json_report_is_valid_and_matches_fields() {
        let report = build_report(snapshot(), true);
        let json = render_json(&report);
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(value["app_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(value["total_usb_devices"], 6);
        assert_eq!(value["matched_devices"], 5);
        assert_eq!(value["devices"].as_array().unwrap().len(), 6);
        let mini = value["devices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|device| device["id"] == "534d:2109")
            .expect("mini entry");
        assert_eq!(mini["matched"], true);
        assert_eq!(mini["generation"], "mini-kvm");
        assert_eq!(mini["video_chip"], "MS2109");
        assert!(mini["serial_chip"].is_null());
    }

    #[test]
    fn probe_device_agrees_with_platform_identify() {
        for device in snapshot() {
            let probe = ProbeDevice::from_usb(&device);
            let identity = identify(device.vendor_id, device.product_id);
            assert_eq!(probe.matched, identity.is_some());
            if let Some(identity) = identity {
                assert_eq!(
                    probe.generation.as_deref(),
                    Some(identity.generation.label())
                );
                assert_eq!(probe.role.as_deref(), Some(identity.role.label()));
            }
        }
    }
}
