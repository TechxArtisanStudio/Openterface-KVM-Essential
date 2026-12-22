//! `--probe` report construction and rendering (text + JSON).

use openterface_kvm_essential_core::{core_native_version, core_version, core_version_string};
use openterface_kvm_essential_platform::{
    backend_name, match_devices, CameraDescriptor, HidInterface, MatchedDevice,
    SerialPortDescriptor, UsbDevice,
};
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
    /// Whole-device Core profile resolved by the matching rules.
    pub profile: Option<String>,
    /// Logical matched device id (`"<vid>:<pid>@<location>"`).
    pub device_id: Option<String>,
    pub hid_path: Option<String>,
    pub serial_path: Option<String>,
    pub camera_path: Option<String>,
    pub protocol_flags: Option<String>,
    pub capabilities: Option<String>,
    pub default_baudrate: Option<u32>,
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
            profile: None,
            device_id: None,
            hid_path: None,
            serial_path: None,
            camera_path: None,
            protocol_flags: None,
            capabilities: None,
            default_baudrate: None,
        }
    }

    fn apply_match(&mut self, matched: &MatchedDevice) {
        self.profile = Some(matched.profile.clone());
        self.device_id = Some(matched.device_id.clone());
        self.hid_path = matched.hid_path.clone();
        self.serial_path = matched.serial_path.clone();
        self.camera_path = matched.camera_path.clone();
        self.protocol_flags = Some(format!("0x{:08x}", matched.protocol_flags));
        self.capabilities = Some(format!("0x{:016x}", matched.capabilities));
        self.default_baudrate = Some(matched.default_baudrate);
    }
}

/// One logical matched device (video node + serial companion) as resolved by
/// [`openterface_kvm_essential_platform::match_devices`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MatchedDeviceView {
    pub device_id: String,
    pub generation: String,
    pub profile: String,
    pub video_profile: Option<String>,
    pub serial_profile: Option<String>,
    pub video_id: Option<String>,
    pub serial_id: Option<String>,
    pub video_chip: String,
    pub serial_chip: Option<String>,
    pub hid_path: Option<String>,
    pub serial_path: Option<String>,
    pub camera_path: Option<String>,
    pub protocol_flags: String,
    pub capabilities: String,
    pub default_baudrate: u32,
    pub supports_chip_registers: bool,
    pub supports_serial_usb_switch: bool,
    pub supports_usb_role_switch: bool,
}

impl From<&MatchedDevice> for MatchedDeviceView {
    fn from(matched: &MatchedDevice) -> Self {
        Self {
            device_id: matched.device_id.clone(),
            generation: matched.generation.label().to_string(),
            profile: matched.profile.clone(),
            video_profile: matched.video_profile.clone(),
            serial_profile: matched.serial_profile.clone(),
            video_id: matched.video_id(),
            serial_id: matched.serial_id(),
            video_chip: matched.video_chip.label().to_string(),
            serial_chip: matched.serial_chip.map(|chip| chip.label().to_string()),
            hid_path: matched.hid_path.clone(),
            serial_path: matched.serial_path.clone(),
            camera_path: matched.camera_path.clone(),
            protocol_flags: format!("0x{:08x}", matched.protocol_flags),
            capabilities: format!("0x{:016x}", matched.capabilities),
            default_baudrate: matched.default_baudrate,
            supports_chip_registers: matched.supports_chip_registers(),
            supports_serial_usb_switch: matched.supports_serial_usb_switch(),
            supports_usb_role_switch: matched.supports_usb_role_switch(),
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
    pub logical_devices: Vec<MatchedDeviceView>,
    pub devices: Vec<ProbeDevice>,
}

fn same_usb_node(a: &UsbDevice, b: &UsbDevice) -> bool {
    a.vendor_id == b.vendor_id
        && a.product_id == b.product_id
        && a.location == b.location
        && a.serial_number == b.serial_number
}

/// Build a report from enumeration snapshots and the matching rules.
///
/// `matched_devices` always counts supported USB nodes among *all* devices,
/// even when `include_unmatched` is false and only matched entries are
/// listed. `logical_devices` groups those nodes into paired devices with
/// resolved HID/serial/camera paths and Core profile metadata.
pub fn build_report(
    usb_devices: Vec<UsbDevice>,
    hid: &[HidInterface],
    cameras: &[CameraDescriptor],
    serial_ports: &[SerialPortDescriptor],
    include_unmatched: bool,
) -> ProbeReport {
    let matched = match_devices(&usb_devices, hid, cameras, serial_ports);
    let logical_devices: Vec<MatchedDeviceView> =
        matched.iter().map(MatchedDeviceView::from).collect();

    let total_usb_devices = usb_devices.len();
    let mut devices: Vec<ProbeDevice> = usb_devices.iter().map(ProbeDevice::from_usb).collect();
    for (probe, usb) in devices.iter_mut().zip(usb_devices.iter()) {
        if !probe.matched {
            continue;
        }
        if let Some(matched_device) = matched.iter().find(|matched_device| {
            matched_device
                .video_node
                .as_ref()
                .is_some_and(|node| same_usb_node(node, usb))
                || matched_device
                    .serial_node
                    .as_ref()
                    .is_some_and(|node| same_usb_node(node, usb))
        }) {
            probe.apply_match(matched_device);
        }
    }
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
        logical_devices,
        devices,
    }
}

/// Human-readable report for terminals.
pub fn render_text(report: &ProbeReport) -> String {
    let mut out = String::new();
    out.push_str("Openterface KVM Essential probe\n");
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
            if let Some(profile) = &device.profile {
                out.push_str(&format!(
                    "  profile={}  device_id={}",
                    profile,
                    device.device_id.as_deref().unwrap_or("-")
                ));
            }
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
        if let Some(path) = &device.hid_path {
            out.push_str(&format!("  hid_path={path}"));
        }
        if let Some(path) = &device.serial_path {
            out.push_str(&format!("  serial_path={path}"));
        }
        if let Some(path) = &device.camera_path {
            out.push_str(&format!("  camera_path={path}"));
        }
        if let Some(flags) = &device.protocol_flags {
            out.push_str(&format!("  protocol_flags={flags}"));
        }
        if let Some(capabilities) = &device.capabilities {
            out.push_str(&format!("  capabilities={capabilities}"));
        }
        if let Some(baudrate) = device.default_baudrate {
            out.push_str(&format!("  baudrate={baudrate}"));
        }
        out.push('\n');
    }

    if !report.logical_devices.is_empty() {
        out.push_str("  matched logical devices:\n");
        for device in &report.logical_devices {
            out.push_str(&format!(
                "    device_id={}  generation={}  profile={}  video_profile={}  serial_profile={}  video={}  serial={}  video_chip={}  serial_chip={}\n",
                device.device_id,
                device.generation,
                device.profile,
                device.video_profile.as_deref().unwrap_or("-"),
                device.serial_profile.as_deref().unwrap_or("-"),
                device.video_id.as_deref().unwrap_or("-"),
                device.serial_id.as_deref().unwrap_or("-"),
                device.video_chip,
                device.serial_chip.as_deref().unwrap_or("-"),
            ));
            out.push_str(&format!(
                "      hid_path={}  serial_path={}  camera_path={}  protocol_flags={}  capabilities={}  baudrate={}  chip_registers={}  serial_usb_switch={}  usb_role_switch={}\n",
                device.hid_path.as_deref().unwrap_or("-"),
                device.serial_path.as_deref().unwrap_or("-"),
                device.camera_path.as_deref().unwrap_or("-"),
                device.protocol_flags,
                device.capabilities,
                device.default_baudrate,
                device.supports_chip_registers,
                device.supports_serial_usb_switch,
                device.supports_usb_role_switch,
            ));
        }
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
    use openterface_kvm_essential_platform::{identify, CameraDescriptor, SerialPortDescriptor};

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

    fn hid_snapshot() -> Vec<HidInterface> {
        let hid = |vid: u16, pid: u16, location: u32, usage_page: u16, path: &str| HidInterface {
            vendor_id: vid,
            product_id: pid,
            location,
            usage_page,
            usage: 0x0001,
            product: "HID".to_string(),
            manufacturer: "Test".to_string(),
            serial_number: String::new(),
            transport: "USB".to_string(),
            path: path.to_string(),
        };
        vec![
            hid(0x534D, 0x2109, 0x100000, 0xFF00, "534d:2109@00100000"),
            hid(0x345F, 0x2132, 0x200000, 0xFF00, "345f:2132@00200000"),
            hid(0x345F, 0x2109, 0x210000, 0xFF00, "345f:2109@00210000"),
        ]
    }

    fn camera_snapshot() -> Vec<CameraDescriptor> {
        let camera = |vid: u16, pid: u16, unique_id: &str, loc: u32| CameraDescriptor {
            name: "USB Video".to_string(),
            vendor_id: Some(vid),
            product_id: Some(pid),
            unique_id: unique_id.to_string(),
            usb_location: Some(loc),
        };
        vec![
            camera(0x534D, 0x2109, "0x100000534d2109", 0x100000),
            camera(0x345F, 0x2132, "0x200000345f2132", 0x200000),
            camera(0x345F, 0x2109, "0x210000345f2109", 0x210000),
        ]
    }

    fn serial_port_snapshot() -> Vec<SerialPortDescriptor> {
        let port = |path: &str, vid: u16, pid: u16, loc: u32| SerialPortDescriptor {
            path: path.to_string(),
            vendor_id: Some(vid),
            product_id: Some(pid),
            location: Some(loc),
        };
        vec![
            port("/dev/cu.usbserial-110", 0x1A86, 0x7523, 0x101000),
            port("/dev/cu.usbmodemKVMGO", 0x1A86, 0xFE0C, 0x220000),
        ]
    }

    fn build(usb: Vec<UsbDevice>, include_unmatched: bool) -> ProbeReport {
        build_report(
            usb,
            &hid_snapshot(),
            &camera_snapshot(),
            &serial_port_snapshot(),
            include_unmatched,
        )
    }

    #[test]
    fn identifies_all_supported_nodes_in_snapshot() {
        let report = build(snapshot(), false);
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
    fn matched_nodes_carry_profiles_and_host_paths() {
        let report = build(snapshot(), false);

        let gen3 = report
            .devices
            .iter()
            .find(|device| device.id == "345f:2132")
            .expect("kvm-go composite");
        assert_eq!(gen3.profile.as_deref(), Some("kvm-go-gen3"));
        assert_eq!(gen3.device_id.as_deref(), Some("345f:2132@2-1"));
        assert_eq!(gen3.hid_path.as_deref(), Some("345f:2132@00200000"));
        assert_eq!(gen3.serial_path.as_deref(), Some("/dev/cu.usbmodemKVMGO"));
        assert_eq!(gen3.camera_path.as_deref(), Some("0x200000345f2132"));
        // kvm-go-gen3 profile keeps the legacy 9600 hint; the CH32V208 serial
        // session still opens at its fixed 115200 chip rate.
        assert_eq!(gen3.default_baudrate, Some(9600));
        assert!(gen3.capabilities.is_some());

        let ch32 = report
            .devices
            .iter()
            .find(|device| device.id == "1a86:fe0c")
            .expect("ch32v208 serial");
        assert_eq!(ch32.profile.as_deref(), Some("kvm-go-gen3"));
        assert_eq!(ch32.serial_path.as_deref(), Some("/dev/cu.usbmodemKVMGO"));

        // Logical devices pair each video node with its serial companion.
        assert_eq!(report.logical_devices.len(), 3);
        let mini = report
            .logical_devices
            .iter()
            .find(|device| device.device_id == "534d:2109@1-2")
            .expect("mini logical");
        assert_eq!(mini.generation, "mini-kvm");
        assert_eq!(mini.profile, "mini-kvm");
        assert_eq!(mini.video_profile.as_deref(), Some("ms2109-video"));
        assert_eq!(mini.serial_id.as_deref(), Some("1a86:7523"));
        assert_eq!(mini.serial_path.as_deref(), Some("/dev/cu.usbserial-110"));
        assert_eq!(mini.hid_path.as_deref(), Some("534d:2109@00100000"));
        assert_eq!(mini.camera_path.as_deref(), Some("0x100000534d2109"));
        assert!(mini.supports_chip_registers);
        assert!(mini.supports_usb_role_switch);

        let gen3_logical = report
            .logical_devices
            .iter()
            .find(|device| device.device_id == "345f:2132@2-1")
            .expect("gen3 logical");
        assert_eq!(gen3_logical.generation, "kvm-go-gen3");
        assert_eq!(gen3_logical.video_chip, "MS2130S");
        assert_eq!(gen3_logical.serial_chip.as_deref(), Some("CH32V208"));
        assert_eq!(gen3_logical.serial_id.as_deref(), Some("1a86:fe0c"));
        assert!(gen3_logical.supports_serial_usb_switch);
    }

    #[test]
    fn include_unmatched_flag_lists_other_devices() {
        let filtered = build(snapshot(), false);
        let full = build(snapshot(), true);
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
        assert_eq!(other.profile, None);

        let text = render_text(&full);
        assert!(text.contains("[other] 046d:c52b"));
        let filtered_text = render_text(&filtered);
        assert!(!filtered_text.contains("046d:c52b"));
    }

    #[test]
    fn text_report_contains_versions_and_generations() {
        let report = build(snapshot(), false);
        let text = render_text(&report);
        assert!(text.contains("Openterface KVM Essential probe"));
        assert!(text.contains(&format!("app version: {}", env!("CARGO_PKG_VERSION"))));
        assert!(text.contains(&report.core_version));
        assert!(text.contains(&report.core_native_version));
        assert!(text.contains("usb devices: 6 total, 5 matched"));
        assert!(text.contains("[match] 534d:2109"));
        assert!(text.contains("generation=mini-kvm"));
        assert!(text.contains("video_chip=MS2130S"));
        assert!(text.contains("serial_chip=CH32V208"));
        assert!(text.contains("name=\"Openterface Mini-KVM\""));
        assert!(text.contains("profile=kvm-go-gen3"));
        assert!(text.contains("hid_path=345f:2132@00200000"));
        assert!(text.contains("serial_path=/dev/cu.usbmodemKVMGO"));
        assert!(text.contains("matched logical devices:"));
        assert!(text.contains("device_id=345f:2132@2-1"));
    }

    #[test]
    fn empty_snapshot_reports_no_devices() {
        let report = build(Vec::new(), false);
        assert_eq!(report.total_usb_devices, 0);
        assert_eq!(report.matched_devices, 0);
        assert!(report.logical_devices.is_empty());
        let text = render_text(&report);
        assert!(text.contains("usb devices: 0 total, 0 matched"));
        assert!(text.contains("no supported Openterface devices found"));
    }

    #[test]
    fn json_report_is_valid_and_matches_fields() {
        let report = build(snapshot(), true);
        let json = render_json(&report);
        let value: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(value["app_version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(value["total_usb_devices"], 6);
        assert_eq!(value["matched_devices"], 5);
        assert_eq!(value["devices"].as_array().unwrap().len(), 6);
        assert_eq!(value["logical_devices"].as_array().unwrap().len(), 3);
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
        assert_eq!(mini["profile"], "mini-kvm");
        assert_eq!(mini["hid_path"], "534d:2109@00100000");
        assert_eq!(mini["serial_path"], "/dev/cu.usbserial-110");
        assert_eq!(mini["camera_path"], "0x100000534d2109");
        assert_eq!(mini["default_baudrate"], 115200);

        let gen3 = value["logical_devices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|device| device["device_id"] == "345f:2132@2-1")
            .expect("gen3 logical entry");
        assert_eq!(gen3["profile"], "kvm-go-gen3");
        assert_eq!(gen3["video_profile"], "ms2130s-video");
        assert_eq!(gen3["supports_chip_registers"], true);
        assert_eq!(gen3["supports_serial_usb_switch"], true);
        assert_eq!(gen3["supports_usb_role_switch"], true);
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
