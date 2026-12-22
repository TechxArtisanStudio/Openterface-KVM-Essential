//! Pure device matching rules (host-independent, unit tested).
//!
//! Turns raw host enumeration snapshots (USB nodes, HID interfaces, cameras
//! and serial ports) into [`MatchedDevice`] groups:
//!
//! - composite video nodes (`534D:2109`, `345F:2132`, `345F:2109`) are paired
//!   with their serial companion (`1A86:7523` for Mini-KVM, `1A86:FE0C` for
//!   KVM-GO Gen3 / V3);
//! - the HID interface for the video node is chosen from vendor-defined
//!   usage-page `0xFF00` interfaces (preferring the same USB location);
//! - the camera is matched by USB VID/PID and, when available, USB location;
//! - the serial callout device is matched by USB VID/PID and location.
//!
//! Core profile ids, flags and capabilities are resolved through the Core
//! profile registry so Rust rules and C profiles cannot drift apart.

use openterface_kvm_essential_core::device::{
    apply_profile, find_profile_by_id, match_profile_with_hint, ProfileInfo,
};
use openterface_kvm_essential_core::{
    capability, interface, protocol_flags, DeviceInfo, SerialChipKind, VideoChipKind,
};
use serde::Serialize;

use crate::camera::CameraDescriptor;
use crate::enumerate::UsbDevice;
use crate::identify::{identify, DeviceRole, Generation};

/// HID usage page used by the Openterface chip register interface.
pub const VENDOR_DEFINED_USAGE_PAGE: u16 = 0xFF00;

/// One HID interface discovered on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HidInterface {
    pub vendor_id: u16,
    pub product_id: u16,
    /// USB location id (IOKit `LocationID`), 0 when unknown.
    pub location: u32,
    pub usage_page: u16,
    pub usage: u16,
    pub product: String,
    pub manufacturer: String,
    pub serial_number: String,
    pub transport: String,
    /// OS locator passed through `DeviceInfo::hid_path`
    /// (macOS: `"<vid>:<pid>@<location>"`).
    pub path: String,
}

/// One serial callout device discovered on the host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SerialPortDescriptor {
    /// Callout path such as `/dev/cu.usbmodem02615C0D11011`.
    pub path: String,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    /// USB location id when the OS exposes it.
    pub location: Option<u32>,
}

/// A logical Openterface KVM device: composite video node + serial companion
/// + resolved host paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchedDevice {
    pub generation: Generation,
    /// Whole-device Core profile id (`mini-kvm`, `kvm-go-gen3`,
    /// `kvm-go-v3`, ...). For a video-only match this is the video
    /// companion profile id.
    pub profile: String,
    /// Video companion profile id (`ms2109-video`, `ms2130s-video`, ...).
    pub video_profile: Option<String>,
    /// Serial/whole-device profile id resolved from the serial node.
    pub serial_profile: Option<String>,
    /// Stable identifier for reports (`"<vid>:<pid>@<location>"`).
    pub device_id: String,
    pub video_node: Option<UsbDevice>,
    pub serial_node: Option<UsbDevice>,
    pub hid_path: Option<String>,
    pub serial_path: Option<String>,
    pub camera_path: Option<String>,
    pub serial_chip: Option<SerialChipKind>,
    pub video_chip: VideoChipKind,
    pub protocol_flags: u32,
    pub interface_flags: u32,
    pub default_baudrate: u32,
    pub capabilities: u64,
}

impl MatchedDevice {
    pub fn video_id(&self) -> Option<String> {
        self.video_node.as_ref().map(UsbDevice::id_string)
    }

    pub fn serial_id(&self) -> Option<String> {
        self.serial_node.as_ref().map(UsbDevice::id_string)
    }

    /// Build the `DeviceInfo` used to open the video/chip HID session.
    pub fn video_device_info(&self) -> Option<DeviceInfo> {
        let node = self.video_node.as_ref()?;
        let mut info = DeviceInfo::new();
        let profile_id = self
            .video_profile
            .as_deref()
            .unwrap_or(self.profile.as_str());
        if let Some(profile) = find_profile_by_id(profile_id) {
            let _ = apply_profile(&profile, &mut info);
        }
        info.set_vendor_product(node.vendor_id, node.product_id);
        info.set_device_id(&self.device_id);
        if let Some(path) = self.hid_path.as_deref() {
            info.set_hid_path(path);
        }
        if let Some(path) = self.camera_path.as_deref() {
            info.set_camera_path(path);
        }
        if self.video_chip != VideoChipKind::Unknown {
            info.set_chip_hint(self.video_chip);
        }
        Some(info)
    }

    /// Build the `DeviceInfo` used to open the serial control transport.
    pub fn serial_device_info(&self) -> Option<DeviceInfo> {
        let node = self.serial_node.as_ref()?;
        let mut info = DeviceInfo::new();
        let profile_id = self
            .serial_profile
            .as_deref()
            .unwrap_or(self.profile.as_str());
        if let Some(profile) = find_profile_by_id(profile_id) {
            let _ = apply_profile(&profile, &mut info);
        }
        info.set_vendor_product(node.vendor_id, node.product_id);
        info.set_device_id(&self.device_id);
        if let Some(path) = self.serial_path.as_deref() {
            info.set_serial_path(path);
        }
        if let Some(path) = self.camera_path.as_deref() {
            info.set_camera_path(path);
        }
        // The whole-device profile owns the chip session as well: carry the
        // video HID locator so HID lookup resolves the companion interface,
        // and the chip hint so detection does not depend on the serial VID/PID.
        if let Some(path) = self.hid_path.as_deref() {
            info.set_hid_path(path);
        }
        if self.video_chip != VideoChipKind::Unknown {
            info.set_chip_hint(self.video_chip);
        }
        Some(info)
    }

    /// `DeviceInfo` for the chip/control session: prefers the whole-device
    /// serial profile (full capability set, e.g. `USB_ROLE_SWITCH`), and falls
    /// back to the video companion profile for video-only matches.
    pub fn control_device_info(&self) -> Option<DeviceInfo> {
        self.serial_device_info()
            .or_else(|| self.video_device_info())
    }

    /// True when this device switches USB role via the CH32V208 serial
    /// command (`0x17`) rather than the MS21xx chip register.
    pub fn supports_serial_usb_switch(&self) -> bool {
        self.protocol_flags & protocol_flags::CH32V208 != 0
    }

    /// True when this device exposes the MS21xx register interface.
    pub fn supports_chip_registers(&self) -> bool {
        self.protocol_flags & protocol_flags::MS21XX_REGISTER != 0
    }

    /// True when the device profile advertises USB role switching.
    pub fn supports_usb_role_switch(&self) -> bool {
        self.capabilities & u64::from(capability::USB_ROLE_SWITCH) != 0
    }
}

/// Parse a USB location string into a numeric id.
///
/// macOS `system_profiler` reports `"0x200000"`; sysfs devpaths such as
/// `"1-2"` and Windows instance ids are not numeric and yield `None`.
pub fn parse_location(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

fn serial_kind_for_generation(generation: Generation) -> Option<SerialChipKind> {
    match generation {
        Generation::MiniKvm => Some(SerialChipKind::Ch9329),
        Generation::KvmGoGen3 | Generation::V3 => Some(SerialChipKind::Ch32v208),
        Generation::Unknown => None,
    }
}

fn generation_rank(generation: Generation) -> u8 {
    match generation {
        Generation::MiniKvm => 0,
        Generation::KvmGoGen3 => 1,
        Generation::V3 => 2,
        Generation::Unknown => 3,
    }
}

fn device_id_for(node: &UsbDevice) -> String {
    if node.location.is_empty() {
        node.id_string()
    } else {
        format!("{}@{}", node.id_string(), node.location)
    }
}

/// Pick the HID interface for the chip register protocol.
///
/// Vendor-defined interfaces (`usage_page == 0xFF00`) win; among equally
/// suitable interfaces, one sharing the USB location of the video node wins.
pub fn select_hid_interface(
    interfaces: &[HidInterface],
    vendor_id: u16,
    product_id: u16,
    location: Option<u32>,
) -> Option<&HidInterface> {
    interfaces
        .iter()
        .filter(|interface| interface.vendor_id == vendor_id && interface.product_id == product_id)
        .min_by_key(|interface| {
            let not_vendor = u8::from(interface.usage_page != VENDOR_DEFINED_USAGE_PAGE);
            let location_mismatch =
                u8::from(location.is_some_and(|expected| interface.location != expected));
            (
                not_vendor,
                location_mismatch,
                interface.usage_page,
                interface.location,
                interface.path.clone(),
            )
        })
}

/// Pick the camera belonging to a video node by USB VID/PID and location.
pub fn select_camera(
    cameras: &[CameraDescriptor],
    vendor_id: u16,
    product_id: u16,
    location: Option<u32>,
) -> Option<&CameraDescriptor> {
    let mut candidates: Vec<&CameraDescriptor> = cameras
        .iter()
        .filter(|camera| {
            camera.vendor_id == Some(vendor_id) && camera.product_id == Some(product_id)
        })
        .collect();
    candidates.sort_by_key(|camera| {
        let location_mismatch =
            u8::from(location.is_some_and(|expected| camera.usb_location != Some(expected)));
        (
            location_mismatch,
            camera.unique_id.clone(),
            camera.name.clone(),
        )
    });
    candidates.first().copied()
}

/// Pick the serial callout device for a serial node.
///
/// Descriptors carrying explicit VID/PID must match the node; descriptors
/// with neither VID nor PID are accepted only as a lower-priority fallback.
pub fn select_serial_port(
    ports: &[SerialPortDescriptor],
    vendor_id: u16,
    product_id: u16,
    location: Option<u32>,
) -> Option<&SerialPortDescriptor> {
    let mut candidates: Vec<(u8, u8, &SerialPortDescriptor)> = ports
        .iter()
        .filter_map(|port| match (port.vendor_id, port.product_id) {
            (Some(vid), Some(pid)) if vid == vendor_id && pid == product_id => Some((0u8, port)),
            (None, None) => Some((1u8, port)),
            _ => None,
        })
        .map(|(explicit_mismatch, port)| {
            let location_mismatch =
                u8::from(location.is_some_and(|expected| port.location != Some(expected)));
            (explicit_mismatch, location_mismatch, port)
        })
        .collect();
    candidates.sort_by_key(|(explicit, location_mismatch, port)| {
        (*explicit, *location_mismatch, port.path.clone())
    });
    candidates.first().map(|(_, _, port)| *port)
}

/// Resolve the whole-device profile for a matched pair.
fn whole_device_profile(
    serial_node: Option<&UsbDevice>,
    video_node: Option<&UsbDevice>,
    video_chip: VideoChipKind,
) -> Option<(String, ProfileInfo)> {
    if let Some(serial) = serial_node {
        if let Some(profile) = match_profile_with_hint(
            serial.vendor_id,
            serial.product_id,
            interface::SERIAL,
            video_chip,
        ) {
            let id = profile.id.clone();
            return Some((id, profile));
        }
    }
    if let Some(video) = video_node {
        if let Some(profile) = match_profile_with_hint(
            video.vendor_id,
            video.product_id,
            interface::HID | interface::CAMERA | interface::AUDIO,
            video_chip,
        ) {
            let id = profile.id.clone();
            return Some((id, profile));
        }
    }
    None
}

fn video_companion_profile(
    video_node: &UsbDevice,
    video_chip: VideoChipKind,
) -> Option<(String, ProfileInfo)> {
    let profile = match_profile_with_hint(
        video_node.vendor_id,
        video_node.product_id,
        interface::HID | interface::CAMERA | interface::AUDIO,
        video_chip,
    )?;
    let id = profile.id.clone();
    Some((id, profile))
}

fn build_matched_device(
    generation: Generation,
    video_node: Option<&UsbDevice>,
    serial_node: Option<&UsbDevice>,
    hid: &[HidInterface],
    cameras: &[CameraDescriptor],
    serial_ports: &[SerialPortDescriptor],
) -> Option<MatchedDevice> {
    let video_identity = video_node.and_then(|node| identify(node.vendor_id, node.product_id));
    let serial_identity = serial_node.and_then(|node| identify(node.vendor_id, node.product_id));
    let video_chip = video_identity
        .map(|identity| identity.video_chip)
        .unwrap_or(VideoChipKind::Unknown);
    let serial_chip = serial_identity.and_then(|identity| identity.serial_chip);

    let (profile_id, profile) = whole_device_profile(serial_node, video_node, video_chip)?;
    let video_profile = video_node
        .and_then(|node| video_companion_profile(node, video_chip))
        .map(|(id, _)| id);
    let serial_profile = serial_node.and_then(|node| {
        let chip = video_chip;
        match_profile_with_hint(node.vendor_id, node.product_id, interface::SERIAL, chip)
            .map(|profile| profile.id)
    });

    let video_location = video_node.and_then(|node| parse_location(&node.location));
    let hid_path = video_node.and_then(|node| {
        select_hid_interface(hid, node.vendor_id, node.product_id, video_location)
            .map(|interface| interface.path.clone())
    });
    let camera_path = video_node.and_then(|node| {
        select_camera(cameras, node.vendor_id, node.product_id, video_location)
            .map(|camera| camera.unique_id.clone())
            .filter(|path| !path.is_empty())
    });
    let serial_path = serial_node.and_then(|node| {
        let location = parse_location(&node.location);
        select_serial_port(serial_ports, node.vendor_id, node.product_id, location)
            .map(|port| port.path.clone())
    });

    let anchor = video_node.or(serial_node)?;
    let device_id = device_id_for(anchor);

    Some(MatchedDevice {
        generation,
        profile: profile_id,
        video_profile,
        serial_profile,
        device_id,
        video_node: video_node.cloned(),
        serial_node: serial_node.cloned(),
        hid_path,
        serial_path,
        camera_path,
        serial_chip,
        video_chip,
        protocol_flags: profile.protocol_flags,
        interface_flags: profile.interface_flags,
        default_baudrate: profile.default_baudrate,
        capabilities: profile.capabilities,
    })
}

/// Match enumerated host snapshots into logical Openterface devices.
///
/// Video nodes are paired with the first unused serial companion of the
/// same chip family (CH9329 for Mini-KVM, CH32V208 for KVM-GO Gen3 / V3).
/// Unpaired serial nodes still produce a serial-only [`MatchedDevice`].
/// The result is sorted by generation (Mini-KVM, KVM-GO Gen3, V3, unknown)
/// and then by device id.
pub fn match_devices(
    usb: &[UsbDevice],
    hid: &[HidInterface],
    cameras: &[CameraDescriptor],
    serial_ports: &[SerialPortDescriptor],
) -> Vec<MatchedDevice> {
    let mut video_nodes: Vec<&UsbDevice> = usb
        .iter()
        .filter(|node| {
            identify(node.vendor_id, node.product_id)
                .is_some_and(|identity| identity.role == DeviceRole::VideoComposite)
        })
        .collect();
    video_nodes.sort_by(|a, b| {
        let rank = |node: &UsbDevice| {
            identify(node.vendor_id, node.product_id)
                .map(|identity| generation_rank(identity.generation))
                .unwrap_or(u8::MAX)
        };
        (
            rank(a),
            a.vendor_id,
            a.product_id,
            parse_location(&a.location),
            a.location.clone(),
            a.serial_number.clone(),
        )
            .cmp(&(
                rank(b),
                b.vendor_id,
                b.product_id,
                parse_location(&b.location),
                b.location.clone(),
                b.serial_number.clone(),
            ))
    });

    let mut serial_nodes: Vec<&UsbDevice> = usb
        .iter()
        .filter(|node| {
            identify(node.vendor_id, node.product_id)
                .is_some_and(|identity| identity.role == DeviceRole::Serial)
        })
        .collect();
    serial_nodes.sort_by(|a, b| {
        (
            a.vendor_id,
            a.product_id,
            parse_location(&a.location),
            a.location.clone(),
            a.serial_number.clone(),
        )
            .cmp(&(
                b.vendor_id,
                b.product_id,
                parse_location(&b.location),
                b.location.clone(),
                b.serial_number.clone(),
            ))
    });

    let mut used_serial = vec![false; serial_nodes.len()];
    let mut matched = Vec::new();

    for video in &video_nodes {
        let Some(identity) = identify(video.vendor_id, video.product_id) else {
            continue;
        };
        let want_serial = serial_kind_for_generation(identity.generation);
        let serial_index = want_serial.and_then(|chip| {
            serial_nodes.iter().enumerate().position(|(index, node)| {
                !used_serial[index]
                    && identify(node.vendor_id, node.product_id).and_then(|id| id.serial_chip)
                        == Some(chip)
            })
        });
        let serial = serial_index.map(|index| {
            used_serial[index] = true;
            serial_nodes[index]
        });
        if let Some(device) = build_matched_device(
            identity.generation,
            Some(video),
            serial,
            hid,
            cameras,
            serial_ports,
        ) {
            matched.push(device);
        }
    }

    for (index, serial) in serial_nodes.iter().enumerate() {
        if used_serial[index] {
            continue;
        }
        // A standalone serial node cannot tell KVM-GO Gen3 from V3.
        if let Some(device) = build_matched_device(
            Generation::Unknown,
            None,
            Some(serial),
            hid,
            cameras,
            serial_ports,
        ) {
            matched.push(device);
        }
    }

    matched.sort_by(|a, b| {
        (generation_rank(a.generation), a.device_id.clone())
            .cmp(&(generation_rank(b.generation), b.device_id.clone()))
    });
    matched
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usb(vid: u16, pid: u16, name: &str, location: &str, serial: &str) -> UsbDevice {
        UsbDevice {
            vendor_id: vid,
            product_id: pid,
            name: name.to_string(),
            manufacturer: "Test".to_string(),
            serial_number: serial.to_string(),
            location: location.to_string(),
            backend: "test".to_string(),
        }
    }

    fn hid(vid: u16, pid: u16, location: u32, usage_page: u16, path: &str) -> HidInterface {
        HidInterface {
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
        }
    }

    fn camera(
        vid: Option<u16>,
        pid: Option<u16>,
        name: &str,
        unique_id: &str,
        loc: Option<u32>,
    ) -> CameraDescriptor {
        CameraDescriptor {
            name: name.to_string(),
            vendor_id: vid,
            product_id: pid,
            unique_id: unique_id.to_string(),
            usb_location: loc,
        }
    }

    fn port(
        path: &str,
        vid: Option<u16>,
        pid: Option<u16>,
        location: Option<u32>,
    ) -> SerialPortDescriptor {
        SerialPortDescriptor {
            path: path.to_string(),
            vendor_id: vid,
            product_id: pid,
            location,
        }
    }

    /// Snapshot with all three supported devices plus unrelated USB nodes,
    /// HID interfaces, cameras and serial ports.
    fn snapshot() -> (
        Vec<UsbDevice>,
        Vec<HidInterface>,
        Vec<CameraDescriptor>,
        Vec<SerialPortDescriptor>,
    ) {
        let usb = vec![
            usb(0x534D, 0x2109, "Openterface Mini-KVM", "0x110000", ""),
            usb(0x1A86, 0x7523, "USB Serial", "0x120000", ""),
            usb(0x345F, 0x2132, "USB3 Video", "0x200000", "20210623"),
            usb(
                0x1A86,
                0xFE0C,
                "Openterface Host",
                "0x00120000",
                "02615C0D1101",
            ),
            usb(0x345F, 0x2109, "USB3 Video", "0x210000", "20210624"),
            usb(
                0x1A86,
                0xFE0C,
                "Openterface Host",
                "0x00130000",
                "02615C0D1102",
            ),
            // Distractors.
            usb(0x1A40, 0x0101, "USB2.0 HUB", "0x00110000", ""),
            usb(0x05AC, 0x110B, "EarPods", "0x00210000", "FCC63476YV"),
            usb(0x10C4, 0x0005, "USB OPTICAL MOUSE", "0x00310000", ""),
            usb(0x05E3, 0x0608, "USB2.0 Hub", "0x00140000", ""),
        ];
        let hid = vec![
            // Non-vendor interface listed first to prove selection is not
            // positional.
            hid(0x345F, 0x2132, 0x200000, 0x0001, "345f:2132@00200000"),
            hid(0x345F, 0x2132, 0x200000, 0xFF00, "345f:2132@00200000:ff00"),
            hid(0x534D, 0x2109, 0x110000, 0xFF00, "534d:2109@00110000"),
            hid(0x345F, 0x2109, 0x210000, 0xFF00, "345f:2109@00210000"),
            hid(0x05AC, 0x110B, 0x210000, 0x000C, "05ac:110b@00210000"),
        ];
        let cameras = vec![
            camera(
                Some(0x345F),
                Some(0x2132),
                "USB3 Video",
                "0x200000345f2132",
                Some(0x200000),
            ),
            camera(
                Some(0x534D),
                Some(0x2109),
                "USB2 Video",
                "0x110000534d2109",
                Some(0x110000),
            ),
            camera(
                Some(0x345F),
                Some(0x2109),
                "USB2 Video",
                "0x210000345f2109",
                Some(0x210000),
            ),
            camera(
                None,
                None,
                "Ian Camera",
                "9ACBED3F-37D0-4E9A-AB60-4C8E00000001",
                None,
            ),
            camera(
                Some(0x046D),
                Some(0x085C),
                "Other Webcam",
                "0x00300000046d085c",
                Some(0x300000),
            ),
        ];
        let ports = vec![
            port(
                "/dev/cu.usbmodem02615C0D11011",
                Some(0x1A86),
                Some(0xFE0C),
                Some(0x120000),
            ),
            port(
                "/dev/cu.usbmodem02615C0D11021",
                Some(0x1A86),
                Some(0xFE0C),
                Some(0x130000),
            ),
            port(
                "/dev/cu.usbserial-110",
                Some(0x1A86),
                Some(0x7523),
                Some(0x120000),
            ),
            port("/dev/cu.Bluetooth-Incoming-Port", None, None, None),
        ];
        (usb, hid, cameras, ports)
    }

    #[test]
    fn matches_three_devices_with_paths_and_profiles() {
        let (usb, hid, cameras, ports) = snapshot();
        let matched = match_devices(&usb, &hid, &cameras, &ports);
        assert_eq!(matched.len(), 3);

        let mini = &matched[0];
        assert_eq!(mini.generation, Generation::MiniKvm);
        assert_eq!(mini.profile, "mini-kvm");
        assert_eq!(mini.video_profile.as_deref(), Some("ms2109-video"));
        assert_eq!(mini.serial_profile.as_deref(), Some("mini-kvm"));
        assert_eq!(mini.video_chip, VideoChipKind::Ms2109);
        assert_eq!(mini.serial_chip, Some(SerialChipKind::Ch9329));
        assert_eq!(mini.hid_path.as_deref(), Some("534d:2109@00110000"));
        assert_eq!(mini.camera_path.as_deref(), Some("0x110000534d2109"));
        assert_eq!(mini.serial_path.as_deref(), Some("/dev/cu.usbserial-110"));
        assert_eq!(
            mini.protocol_flags & protocol_flags::CH9329,
            protocol_flags::CH9329
        );
        assert_eq!(
            mini.protocol_flags & protocol_flags::MS21XX_REGISTER,
            protocol_flags::MS21XX_REGISTER
        );
        assert_eq!(mini.default_baudrate, 115200);
        assert!(mini.supports_usb_role_switch());
        assert_eq!(
            mini.capabilities & u64::from(capability::CHIP_REGISTER_ACCESS),
            0
        );

        let gen3 = &matched[1];
        assert_eq!(gen3.generation, Generation::KvmGoGen3);
        assert_eq!(gen3.profile, "kvm-go-gen3");
        assert_eq!(gen3.video_profile.as_deref(), Some("ms2130s-video"));
        assert_eq!(gen3.serial_profile.as_deref(), Some("kvm-go-gen3"));
        assert_eq!(gen3.video_chip, VideoChipKind::Ms2130s);
        assert_eq!(gen3.serial_chip, Some(SerialChipKind::Ch32v208));
        // Vendor-defined usage page wins over the non-vendor interface.
        assert_eq!(gen3.hid_path.as_deref(), Some("345f:2132@00200000:ff00"));
        assert_eq!(gen3.camera_path.as_deref(), Some("0x200000345f2132"));
        assert_eq!(
            gen3.serial_path.as_deref(),
            Some("/dev/cu.usbmodem02615C0D11011")
        );
        assert_eq!(
            gen3.protocol_flags & protocol_flags::CH32V208,
            protocol_flags::CH32V208
        );
        assert!(gen3.supports_chip_registers());
        assert!(gen3.supports_serial_usb_switch());
        assert_eq!(
            gen3.capabilities & u64::from(capability::VIDEO_INPUT_STATUS),
            u64::from(capability::VIDEO_INPUT_STATUS)
        );
        assert_eq!(
            gen3.capabilities & u64::from(capability::FIRMWARE_INFO),
            u64::from(capability::FIRMWARE_INFO)
        );

        let v3 = &matched[2];
        assert_eq!(v3.generation, Generation::V3);
        assert_eq!(v3.profile, "kvm-go-v3");
        assert_eq!(v3.video_profile.as_deref(), Some("ms2109s-video"));
        assert_eq!(v3.video_chip, VideoChipKind::Ms2109s);
        assert_eq!(v3.serial_chip, Some(SerialChipKind::Ch32v208));
        assert_eq!(v3.camera_path.as_deref(), Some("0x210000345f2109"));
        assert_eq!(
            v3.serial_path.as_deref(),
            Some("/dev/cu.usbmodem02615C0D11021")
        );
    }

    #[test]
    fn selects_hid_preferring_vendor_page_and_location() {
        let interfaces = vec![
            hid(0x345F, 0x2132, 0x999999, 0xFF00, "wrong-location"),
            hid(0x345F, 0x2132, 0x200000, 0x0001, "keyboard-location"),
            hid(0x345F, 0x2132, 0x200000, 0xFF00, "vendor-location"),
            hid(0x046D, 0xC52B, 0x200000, 0xFF00, "unrelated"),
        ];
        let selected = select_hid_interface(&interfaces, 0x345F, 0x2132, Some(0x200000))
            .expect("hid interface");
        assert_eq!(selected.path, "vendor-location");
        // Without a location hint the vendor page still wins.
        let selected =
            select_hid_interface(&interfaces, 0x345F, 0x2132, None).expect("hid interface");
        assert_eq!(selected.path, "vendor-location");
        assert!(select_hid_interface(&interfaces, 0xAAAA, 0xBBBB, None).is_none());
    }

    #[test]
    fn selects_camera_and_serial_by_vid_pid_then_location() {
        let cameras = vec![
            camera(
                Some(0x345F),
                Some(0x2132),
                "far",
                "0x200001345f2132",
                Some(0x200001),
            ),
            camera(
                Some(0x345F),
                Some(0x2132),
                "near",
                "0x200000345f2132",
                Some(0x200000),
            ),
            camera(None, None, "phone", "UUID", None),
        ];
        let selected = select_camera(&cameras, 0x345F, 0x2132, Some(0x200000)).expect("camera");
        assert_eq!(selected.unique_id, "0x200000345f2132");
        let selected = select_camera(&cameras, 0x345F, 0x2132, None).expect("camera");
        // Without a location hint the choice is deterministic (unique id order).
        assert_eq!(selected.unique_id, "0x200000345f2132");

        let ports = vec![
            port("/dev/cu.other", Some(0x1A86), Some(0xFE0C), Some(0x1)),
            port(
                "/dev/cu.usbmodem1",
                Some(0x1A86),
                Some(0xFE0C),
                Some(0x120000),
            ),
            port("/dev/cu.debug-console", None, None, None),
        ];
        let selected = select_serial_port(&ports, 0x1A86, 0xFE0C, Some(0x120000)).expect("port");
        assert_eq!(selected.path, "/dev/cu.usbmodem1");
        // Wildcard descriptor is a fallback only when no explicit match exists.
        let wildcard_only = vec![port("/dev/cu.debug-console", None, None, None)];
        let selected = select_serial_port(&wildcard_only, 0x1A86, 0xFE0C, None).expect("port");
        assert_eq!(selected.path, "/dev/cu.debug-console");
        assert!(select_serial_port(&wildcard_only, 0x1A86, 0xFE0C, Some(1)).is_some());
        assert!(select_serial_port(&[], 0x1A86, 0xFE0C, None).is_none());
    }

    #[test]
    fn unpaired_serial_node_becomes_standalone_match() {
        let usb = vec![
            usb(0x345F, 0x2132, "USB3 Video", "0x200000", ""),
            usb(0x1A86, 0xFE0C, "Openterface Host", "0x120000", "S1"),
            usb(0x1A86, 0xFE0C, "Openterface Host", "0x130000", "S2"),
        ];
        let (_, hid, cameras, ports) = snapshot();
        let matched = match_devices(&usb, &hid, &cameras, &ports);
        assert_eq!(matched.len(), 2);
        assert_eq!(matched[0].generation, Generation::KvmGoGen3);
        assert!(matched[0].serial_node.is_some());
        assert_eq!(matched[1].generation, Generation::Unknown);
        assert_eq!(matched[1].profile, "kvm-go");
        assert!(matched[1].video_node.is_none());
        assert_eq!(matched[1].serial_chip, Some(SerialChipKind::Ch32v208));
        assert_eq!(matched[1].video_chip, VideoChipKind::Unknown);
        assert_eq!(
            matched[1].serial_path.as_deref(),
            Some("/dev/cu.usbmodem02615C0D11021")
        );
    }

    #[test]
    fn video_only_match_uses_video_companion_profile() {
        let usb = vec![usb(0x345F, 0x2132, "USB3 Video", "0x200000", "")];
        let (_, hid, cameras, ports) = snapshot();
        let matched = match_devices(&usb, &hid, &cameras, &ports);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].generation, Generation::KvmGoGen3);
        assert_eq!(matched[0].profile, "ms2130s-video");
        assert_eq!(matched[0].video_profile.as_deref(), Some("ms2130s-video"));
        assert!(matched[0].serial_profile.is_none());
        assert_eq!(
            matched[0].hid_path.as_deref(),
            Some("345f:2132@00200000:ff00")
        );
        // ms2130s-video profile still carries USB role switch capability.
        assert!(matched[0].supports_usb_role_switch());
        assert_eq!(
            matched[0].capabilities & u64::from(capability::CHIP_REGISTER_ACCESS),
            u64::from(capability::CHIP_REGISTER_ACCESS)
        );
    }

    #[test]
    fn builds_device_info_from_matched_device() {
        let (usb, hid, cameras, ports) = snapshot();
        let matched = match_devices(&usb, &hid, &cameras, &ports);

        let gen3 = &matched[1];
        let video_info = gen3.video_device_info().expect("video info");
        assert_eq!(video_info.vendor_id(), 0x345F);
        assert_eq!(video_info.product_id(), 0x2132);
        assert_eq!(video_info.profile_id(), "ms2130s-video");
        assert_eq!(video_info.hid_path(), "345f:2132@00200000:ff00");
        assert_eq!(video_info.camera_path(), "0x200000345f2132");
        assert_eq!(video_info.chip_hint(), VideoChipKind::Ms2130s);
        assert_eq!(
            VideoChipKind::detect_from_device(&video_info),
            VideoChipKind::Ms2130s
        );
        assert!(video_info.has_capability(capability::USB_ROLE_SWITCH));

        let serial_info = gen3.serial_device_info().expect("serial info");
        assert_eq!(serial_info.vendor_id(), 0x1A86);
        assert_eq!(serial_info.product_id(), 0xFE0C);
        assert_eq!(serial_info.profile_id(), "kvm-go-gen3");
        assert_eq!(serial_info.serial_path(), "/dev/cu.usbmodem02615C0D11011");
        assert!(serial_info.has_protocol(protocol_flags::CH32V208));
        assert!(serial_info.has_capability(capability::USB_ROLE_SWITCH));

        // Mini-KVM: chip detected from VID/PID, flags from mini-kvm profile.
        let mini = &matched[0];
        let video_info = mini.video_device_info().expect("mini video info");
        assert_eq!(video_info.profile_id(), "ms2109-video");
        assert_eq!(
            VideoChipKind::detect_from_device(&video_info),
            VideoChipKind::Ms2109
        );
        // MS2109 exposes USB role switching through the SPDIFOUT register.
        assert!(video_info.has_capability(capability::USB_ROLE_SWITCH));
        let serial_info = mini.serial_device_info().expect("mini serial info");
        assert_eq!(serial_info.profile_id(), "mini-kvm");
        assert_eq!(serial_info.default_baudrate(), 115200);
        assert!(serial_info.has_protocol(protocol_flags::CH9329));

        // V3 uses the MS2109S register map.
        let v3 = &matched[2];
        let video_info = v3.video_device_info().expect("v3 video info");
        assert_eq!(video_info.profile_id(), "ms2109s-video");
        assert_eq!(
            VideoChipKind::detect_from_device(&video_info),
            VideoChipKind::Ms2109s
        );
        let serial_info = v3.serial_device_info().expect("v3 serial info");
        assert_eq!(serial_info.profile_id(), "kvm-go-v3");
    }

    #[test]
    fn empty_and_distractor_only_snapshots_match_nothing() {
        assert!(match_devices(&[], &[], &[], &[]).is_empty());
        let usb = vec![
            usb(0x1A40, 0x0101, "USB2.0 HUB", "0x00110000", ""),
            usb(0x05AC, 0x110B, "EarPods", "0x00210000", ""),
        ];
        let (_, hid, cameras, ports) = snapshot();
        assert!(match_devices(&usb, &hid, &cameras, &ports).is_empty());
    }

    #[test]
    fn parses_location_formats() {
        assert_eq!(parse_location("0x200000"), Some(0x200000));
        assert_eq!(parse_location("0200000"), Some(0x200000));
        assert_eq!(parse_location("1-2"), None);
        assert_eq!(parse_location(""), None);
        assert_eq!(parse_location("0xZZ"), None);
    }
}
