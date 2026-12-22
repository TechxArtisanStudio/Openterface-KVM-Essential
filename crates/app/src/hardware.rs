//! `--hardware` real-device diagnostics (Phase 1 HID/serial backends).
//!
//! The flow mirrors what the future host app will do:
//! 1. enumerate USB + HID, build a KVM-GO video `DeviceInfo` (`ms2130s-video`);
//! 2. open a HID feature-report session, detect the chip, read MS2130S registers;
//! 3. poll HDMI input status and query the USB role via the MS21xx provider;
//! 4. open the CDC-ACM serial port, query USB role via CH32V208 `0x17`;
//! 5. open a `kvm::serial::SerialSession`, probe chip/baudrate, `GET_INFO`,
//!    query USB role again and write a harmless key-release report.

use std::time::Instant;

use openterface_kvm_essential_core::input::build_keyboard;
use openterface_kvm_essential_core::protocol::{
    build_usb_switch_packet, parse_usb_switch_response, usb_switch_request, USB_SWITCH_PKT_SIZE,
    USB_SWITCH_RESPONSE_SIZE,
};
use openterface_kvm_essential_core::{
    core_version, core_version_string, DeviceInfo, HidSession, SerialChipKind, SerialTransport,
    UsbMode, UsbModeEndpoint, VideoChipController, VideoChipKind, VideoStatusPoller,
};
use openterface_kvm_essential_kvm::serial::SerialSession;
use openterface_kvm_essential_platform::{
    default_serial_port, enumerate_cameras, enumerate_hid_interfaces, enumerate_serial_ports,
    enumerate_usb, find_hid_interface, identify, match_devices, Generation, HidInterface,
    MatchedDevice, UsbDevice,
};
use serde::Serialize;

#[cfg(target_os = "macos")]
const HID_LABEL: &str = "iokit";
#[cfg(target_os = "macos")]
const SERIAL_LABEL: &str = "posix";
#[cfg(target_os = "linux")]
const HID_LABEL: &str = "hidraw";
#[cfg(target_os = "linux")]
const SERIAL_LABEL: &str = "posix";
#[cfg(target_os = "windows")]
const HID_LABEL: &str = "win32";
#[cfg(target_os = "windows")]
const SERIAL_LABEL: &str = "win32";

#[derive(Debug, Clone, Default)]
pub struct HardwareOptions {
    /// Override serial device; defaults to the matched serial port (`/dev/cu.*` or `COMx`).
    pub serial_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct NodeView {
    pub id: String,
    pub name: String,
    pub manufacturer: String,
    pub serial_number: String,
    pub location: String,
    pub role: String,
    pub generation: String,
    pub video_chip: String,
    pub serial_chip: String,
}

impl NodeView {
    fn from_usb(device: &UsbDevice) -> Option<Self> {
        let identity = identify(device.vendor_id, device.product_id)?;
        Some(Self {
            id: device.id_string(),
            name: device.name.clone(),
            manufacturer: device.manufacturer.clone(),
            serial_number: device.serial_number.clone(),
            location: device.location.clone(),
            role: identity.role.label().to_string(),
            generation: identity.generation.label().to_string(),
            video_chip: identity.video_chip.label().to_string(),
            serial_chip: identity
                .serial_chip
                .map(|chip| chip.label().to_string())
                .unwrap_or_else(|| "-".to_string()),
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct HidDeviceView {
    pub id: String,
    pub locator: String,
    pub location_id: String,
    pub usage_page: String,
    pub usage: String,
    pub product: String,
    pub manufacturer: String,
    pub serial_number: String,
    pub transport: String,
}

impl From<&HidInterface> for HidDeviceView {
    fn from(device: &HidInterface) -> Self {
        Self {
            id: format!("{:04x}:{:04x}", device.vendor_id, device.product_id),
            locator: device.path.clone(),
            location_id: format!("{:08x}", device.location),
            usage_page: format!("{:04x}", device.usage_page),
            usage: format!("{:04x}", device.usage),
            product: device.product.clone(),
            manufacturer: device.manufacturer.clone(),
            serial_number: device.serial_number.clone(),
            transport: device.transport.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RawAttempt {
    pub report_id: u8,
    pub report_len: usize,
    pub command: u8,
    pub address: String,
    pub send_ok: bool,
    pub get_ok: bool,
    pub response_len: usize,
    pub value: Option<u8>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RegisterValue {
    pub name: String,
    pub address: String,
    pub value: Option<u8>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VideoStatusView {
    pub hdmi_connected: bool,
    pub width: u16,
    pub height: u16,
    pub fps_milli: u32,
    pub pixel_clock_khz: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct SerialUsbSwitch {
    pub request_hex: String,
    pub response_hex: String,
    pub status_byte: Option<u8>,
    pub mode: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SerialSessionView {
    pub chip: String,
    pub baudrate: u32,
    pub version: Option<u8>,
    pub target_connected: Option<bool>,
    pub indicators: Option<u8>,
    pub usb_mode: Option<String>,
    pub input_write: bool,
    pub reset: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HardwareReport {
    pub app_version: String,
    pub core_version: String,
    pub core_version_string: String,
    pub hid_backend: String,
    pub serial_backend: String,
    pub backend_registration: String,
    pub serial_port: Option<String>,
    pub video_node: Option<NodeView>,
    pub serial_node: Option<NodeView>,
    pub hid_devices: Vec<HidDeviceView>,
    pub chip: Option<String>,
    pub register_map_ok: bool,
    pub raw_attempts: Vec<RawAttempt>,
    pub registers: Vec<RegisterValue>,
    pub firmware: Option<String>,
    pub firmware_code: Option<u32>,
    pub video_status: Option<VideoStatusView>,
    pub usb_mode_hid: Option<String>,
    pub serial_usb_switch: Option<SerialUsbSwitch>,
    pub usb_mode_serial: Option<String>,
    pub serial_session: Option<SerialSessionView>,
    pub checks: Vec<Check>,
    pub ok: bool,
}

struct Recorder {
    checks: Vec<Check>,
}

impl Recorder {
    fn new() -> Self {
        Self { checks: Vec::new() }
    }

    fn record(&mut self, name: &str, ok: bool, detail: impl Into<String>) {
        self.checks.push(Check {
            name: name.to_string(),
            ok,
            detail: detail.into(),
        });
    }

    fn pass(&mut self, name: &str, detail: impl Into<String>) {
        self.record(name, true, detail);
    }

    fn fail(&mut self, name: &str, detail: impl Into<String>) {
        self.record(name, false, detail);
    }
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Convert the four MS2130S firmware bytes into `(code, "major.minor.patch.build")`.
pub fn decode_firmware(parts: [u8; 4]) -> (u32, String) {
    let code = u32::from(parts[0]) * 1_000_000
        + u32::from(parts[1]) * 10_000
        + u32::from(parts[2]) * 100
        + u32::from(parts[3]);
    let text = format!(
        "{:02}.{:02}.{:02}.{:02}",
        parts[0], parts[1], parts[2], parts[3]
    );
    (code, text)
}

fn format_fps(fps_milli: u32) -> String {
    format!("{}.{:03}", fps_milli / 1000, fps_milli % 1000)
}

pub fn run(options: &HardwareOptions) -> HardwareReport {
    let started = Instant::now();
    let mut recorder = Recorder::new();
    let mut report = HardwareReport {
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        core_version: core_version().to_string(),
        core_version_string: core_version_string(),
        hid_backend: HID_LABEL.to_string(),
        serial_backend: SERIAL_LABEL.to_string(),
        backend_registration: String::new(),
        serial_port: None,
        video_node: None,
        serial_node: None,
        hid_devices: Vec::new(),
        chip: None,
        register_map_ok: false,
        raw_attempts: Vec::new(),
        registers: Vec::new(),
        firmware: None,
        firmware_code: None,
        video_status: None,
        usb_mode_hid: None,
        serial_usb_switch: None,
        usb_mode_serial: None,
        serial_session: None,
        checks: Vec::new(),
        ok: false,
    };

    match openterface_kvm_essential_platform::register_host_backends() {
        Ok(name) => {
            report.backend_registration = name.to_string();
            recorder.pass("backends.register", name);
        }
        Err(error) => {
            recorder.fail("backends.register", error.to_string());
            report.checks = recorder.checks;
            return report;
        }
    }

    let usb_devices = enumerate_usb();
    recorder.pass(
        "usb.enumerate",
        format!("{} USB device(s)", usb_devices.len()),
    );
    // Match host snapshots through the pure matching rules so the profile,
    // HID locator, serial callout and camera come from the resolved device
    // instead of hard-coded ids.
    let hid_interfaces: Vec<HidInterface> = enumerate_hid_interfaces();
    let cameras = enumerate_cameras();
    let serial_ports = enumerate_serial_ports();
    let matched = match_devices(&usb_devices, &hid_interfaces, &cameras, &serial_ports);
    let video_match = select_video_match(&matched);
    let serial_match = select_serial_match(&matched);
    report.video_node = video_match
        .and_then(|device| device.video_node.as_ref())
        .and_then(NodeView::from_usb);
    report.serial_node = serial_match
        .and_then(|device| device.serial_node.as_ref())
        .and_then(NodeView::from_usb);

    for (name, node) in [
        ("usb.video_node", &report.video_node),
        ("usb.serial_node", &report.serial_node),
    ] {
        match node {
            Some(node) => recorder.pass(
                name,
                format!(
                    "{} name=\"{}\" location={} generation={}",
                    node.id, node.name, node.location, node.generation
                ),
            ),
            None => recorder.fail(name, "device not found"),
        }
    }

    let hid_devices = enumerate_hid_interfaces();
    let video_ids = report
        .video_node
        .as_ref()
        .map(|node| (node.id.clone(), node.location.clone()));
    report.hid_devices = hid_devices
        .iter()
        .filter(|device| {
            matches!(device.vendor_id, 0x345F | 0x534D | 0x1A86)
                || video_ids.as_ref().is_some_and(|(id, _)| {
                    *id == format!("{:04x}:{:04x}", device.vendor_id, device.product_id)
                })
        })
        .map(HidDeviceView::from)
        .collect();
    recorder.pass(
        "hid.enumerate",
        format!(
            "{} HID device(s) total, {} relevant",
            hid_devices.len(),
            report.hid_devices.len()
        ),
    );

    // ── HID / video chip path ────────────────────────────────────────────
    let matched_hid_path = video_match.and_then(|device| device.hid_path.as_deref());
    let selected_hid = matched_hid_path
        .and_then(|path| hid_devices.iter().find(|device| device.path == path))
        .or_else(|| {
            report.video_node.as_ref().and_then(|node| {
                let vid = u16::from_str_radix(&node.id[..4], 16).ok()?;
                let pid = u16::from_str_radix(&node.id[5..9], 16).ok()?;
                find_hid_interface(&hid_devices, vid, pid, "")
            })
        });
    if let Some(hid) = selected_hid {
        recorder.pass(
            "hid.select",
            format!(
                "{:04x}:{:04x} usage_page={:04x} usage={:04x} locator={}",
                hid.vendor_id, hid.product_id, hid.usage_page, hid.usage, hid.path
            ),
        );
    } else {
        recorder.fail("hid.select", "no HID interface for video node");
    }

    match video_match.and_then(|device| {
        let hid_profile = device
            .video_profile
            .clone()
            .unwrap_or_else(|| device.profile.clone());
        device.video_device_info().map(|info| (hid_profile, info))
    }) {
        Some((hid_profile, mut hid_info)) => {
            if hid_info.profile_id() == hid_profile {
                recorder.pass("hid.profile", hid_profile);
            } else {
                recorder.fail("hid.profile", format!("profile {hid_profile} missing"));
            }
            if hid_info.hid_path().is_empty() {
                if let Some(hid) = selected_hid {
                    hid_info.set_hid_path(&hid.path);
                }
            }
            recorder.pass(
                "hid.device_info",
                format!(
                    "vid:pid={:04x}:{:04x} profile={} if=0x{:x} proto=0x{:x} caps=0x{:x} hid_path={}",
                    hid_info.vendor_id(),
                    hid_info.product_id(),
                    hid_info.profile_id(),
                    hid_info.interface_flags(),
                    hid_info.protocol_flags(),
                    hid_info.capabilities(),
                    hid_info.hid_path()
                ),
            );

            run_hid_checks(&hid_info, &mut report, &mut recorder);
        }
        None => recorder.fail("hid.device_info", "no video node VID/PID"),
    }

    // ── Serial path ──────────────────────────────────────────────────────
    let port = options
        .serial_path
        .clone()
        .or_else(|| serial_match.and_then(|device| device.serial_path.clone()))
        .or_else(default_serial_port);
    report.serial_port = port.clone();
    match &port {
        Some(path) => recorder.pass("serial.port", path),
        None => recorder.fail(
            "serial.port",
            "no serial port found (macOS /dev/cu.usbmodem* or Windows COM or Linux /dev/ttyUSB*/ttyACM*)",
        ),
    }

    match (port.as_deref(), serial_match) {
        (Some(port), Some(matched_serial)) => {
            let serial_profile = matched_serial
                .serial_profile
                .clone()
                .unwrap_or_else(|| matched_serial.profile.clone());
            match matched_serial.serial_device_info() {
                Some(mut serial_info) => {
                    if serial_info.profile_id() == serial_profile {
                        recorder.pass("serial.profile", serial_profile);
                    } else {
                        recorder.fail(
                            "serial.profile",
                            format!("profile {serial_profile} missing"),
                        );
                    }
                    serial_info.set_serial_path(port);
                    recorder.pass(
                        "serial.device_info",
                        format!(
                            "vid:pid={:04x}:{:04x} profile={} proto=0x{:x} caps=0x{:x} serial_path={}",
                            serial_info.vendor_id(),
                            serial_info.product_id(),
                            serial_info.profile_id(),
                            serial_info.protocol_flags(),
                            serial_info.capabilities(),
                            serial_info.serial_path()
                        ),
                    );
                    run_serial_checks(&serial_info, &mut report, &mut recorder);
                }
                None => recorder.fail("serial.device_info", "no serial node VID/PID"),
            }
        }
        (Some(_), None) => recorder.fail("serial.device_info", "no serial node VID/PID"),
        _ => {}
    }

    recorder.pass("elapsed", format!("{} ms", started.elapsed().as_millis()));
    report.ok = recorder.checks.iter().all(|check| check.ok);
    report.checks = recorder.checks;
    report
}

/// Prefer a matched KVM-GO Gen3 video device (chip-register capable) as the
/// active video session, mirroring the historical selection priority.
fn select_video_match(matched: &[MatchedDevice]) -> Option<&MatchedDevice> {
    let mut candidates: Vec<&MatchedDevice> = matched
        .iter()
        .filter(|device| device.video_node.is_some())
        .collect();
    candidates.sort_by_key(|device| {
        (
            u8::from(device.generation != Generation::KvmGoGen3),
            u8::from(!device.supports_chip_registers()),
            device.device_id.clone(),
        )
    });
    candidates.first().copied()
}

/// Prefer a CH32V208 serial companion (KVM-GO Gen3 / V3), then any other.
fn select_serial_match(matched: &[MatchedDevice]) -> Option<&MatchedDevice> {
    let mut candidates: Vec<&MatchedDevice> = matched
        .iter()
        .filter(|device| device.serial_node.is_some())
        .collect();
    candidates.sort_by_key(|device| {
        (
            u8::from(device.serial_chip != Some(SerialChipKind::Ch32v208)),
            u8::from(device.generation != Generation::KvmGoGen3),
            device.device_id.clone(),
        )
    });
    candidates.first().copied()
}

fn run_hid_checks(hid_info: &DeviceInfo, report: &mut HardwareReport, recorder: &mut Recorder) {
    let session = match HidSession::create(hid_info) {
        Ok(session) => {
            recorder.pass("hid.create", "session created");
            session
        }
        Err(error) => {
            recorder.fail("hid.create", error.to_string());
            return;
        }
    };
    let (probe_address, probe_attempts) =
        raw_read_probe_plan(VideoChipKind::detect_from_device(hid_info));
    match session.open() {
        Ok(()) => recorder.pass("hid.open", "HID feature-report session opened"),
        Err(error) => {
            recorder.fail("hid.open", error.to_string());
            // Still dump attempts below for diagnostics.
            report.raw_attempts = probe_raw_reads(&session, probe_address, probe_attempts);
            return;
        }
    }

    report.raw_attempts = probe_raw_reads(&session, probe_address, probe_attempts);

    let controller = match VideoChipController::create(&session) {
        Ok(controller) => {
            recorder.pass("hid.controller", "chip controller created");
            controller
        }
        Err(error) => {
            recorder.fail("hid.controller", error.to_string());
            let _ = session.close();
            return;
        }
    };

    match controller.detect() {
        Ok(kind) => {
            report.chip = Some(kind.label().to_string());
            recorder.record(
                "hid.chip_detect",
                kind != VideoChipKind::Unknown,
                kind.label(),
            );
        }
        Err(error) => recorder.fail("hid.chip_detect", error.to_string()),
    }

    let registers = match controller.register_set() {
        Ok(registers) => {
            report.register_map_ok = true;
            recorder.pass(
                "hid.register_map",
                format!(
                    "hdmi=0x{:04X} gpio0=0x{:04X} spdifout=0x{:04X} fw=0x{:04X}..0x{:04X} width=0x{:04X}/0x{:04X} height=0x{:04X}/0x{:04X} fps=0x{:04X}/0x{:04X} pclk=0x{:04X}/0x{:04X}",
                    registers.hdmi_status(),
                    registers.gpio0(),
                    registers.spdifout(),
                    registers.firmware_version()[0],
                    registers.firmware_version()[3],
                    registers.raw().width_h,
                    registers.raw().width_l,
                    registers.raw().height_h,
                    registers.raw().height_l,
                    registers.raw().fps_h,
                    registers.raw().fps_l,
                    registers.raw().pixel_clock_h,
                    registers.raw().pixel_clock_l,
                ),
            );
            Some(registers)
        }
        Err(error) => {
            recorder.fail("hid.register_map", error.to_string());
            None
        }
    };

    if let Some(registers) = registers {
        let mut read = |name: &str, address: u16| -> Option<u8> {
            match controller.read_register(address) {
                Ok(value) => {
                    report.registers.push(RegisterValue {
                        name: name.to_string(),
                        address: format!("0x{address:04X}"),
                        value: Some(value),
                        error: None,
                    });
                    Some(value)
                }
                Err(error) => {
                    report.registers.push(RegisterValue {
                        name: name.to_string(),
                        address: format!("0x{address:04X}"),
                        value: None,
                        error: Some(error.to_string()),
                    });
                    None
                }
            }
        };

        let hdmi = read("hdmi_status", registers.hdmi_status());
        match hdmi {
            Some(value) => recorder.pass(
                "hid.hdmi_status",
                format!(
                    "0x{:04X}=0x{:02X} connected={}",
                    registers.hdmi_status(),
                    value,
                    value & 0x01 != 0
                ),
            ),
            None => recorder.fail(
                "hid.hdmi_status",
                format!("read 0x{:04X} failed", registers.hdmi_status()),
            ),
        }

        let fw_addresses = registers.firmware_version();
        let mut fw_parts = [0u8; 4];
        let mut fw_ok = true;
        for (index, address) in fw_addresses.iter().enumerate() {
            match read(&format!("firmware_{index}"), *address) {
                Some(value) => fw_parts[index] = value,
                None => fw_ok = false,
            }
        }
        if fw_ok {
            let (code, text) = decode_firmware(fw_parts);
            report.firmware = Some(text.clone());
            report.firmware_code = Some(code);
            recorder.pass(
                "hid.firmware",
                format!("bytes={:02X?} version={} code={}", fw_parts, text, code),
            );
        } else {
            recorder.fail("hid.firmware", "firmware register read failed");
        }

        let width = read_pair(
            &mut read,
            "width",
            registers.raw().width_h,
            registers.raw().width_l,
        );
        let height = read_pair(
            &mut read,
            "height",
            registers.raw().height_h,
            registers.raw().height_l,
        );
        let fps = read_pair(
            &mut read,
            "fps",
            registers.raw().fps_h,
            registers.raw().fps_l,
        );
        let pclk = read_pair(
            &mut read,
            "pixel_clock",
            registers.raw().pixel_clock_h,
            registers.raw().pixel_clock_l,
        );
        match (width, height, fps, pclk) {
            (Some(width), Some(height), Some(fps), Some(pclk)) => {
                recorder.pass(
                    "hid.video_timing_registers",
                    format!(
                        "{}x{} @ {} fps, pixel clock {} kHz (raw fps={} pclk={})",
                        width,
                        height,
                        format_fps(u32::from(fps) * 10),
                        u32::from(pclk) * 10,
                        fps,
                        pclk
                    ),
                );
            }
            _ => recorder.fail(
                "hid.video_timing_registers",
                "one or more timing registers failed to read",
            ),
        }

        if registers.spdifout() != 0 {
            match read("spdifout", registers.spdifout()) {
                Some(value) => recorder.pass(
                    "hid.spdifout",
                    format!("0x{:04X}=0x{:02X}", registers.spdifout(), value),
                ),
                None => recorder.fail("hid.spdifout", "read failed"),
            }
        }
    }

    // Video input status via Core poller.
    match VideoStatusPoller::create(&controller) {
        Ok(poller) => match poller.poll() {
            Ok(status) => {
                report.video_status = Some(VideoStatusView {
                    hdmi_connected: status.hdmi_connected,
                    width: status.width,
                    height: status.height,
                    fps_milli: status.fps_milli,
                    pixel_clock_khz: status.pixel_clock_khz,
                });
                let detail = if status.hdmi_connected {
                    format!(
                        "connected=true {}x{} @ {} fps, pixel clock {} kHz",
                        status.width,
                        status.height,
                        format_fps(status.fps_milli),
                        status.pixel_clock_khz
                    )
                } else {
                    "connected=false (no HDMI source detected)".to_string()
                };
                recorder.pass("hid.video_status_poll", detail);
            }
            Err(error) => recorder.fail("hid.video_status_poll", error.to_string()),
        },
        Err(error) => recorder.fail("hid.video_status_poll", error.to_string()),
    }

    // USB role via MS21xx provider (read-only: firmware + spdifout bit).
    let mut endpoint = UsbModeEndpoint::new();
    match endpoint.bind_chip_controller(&controller) {
        Ok(()) => match endpoint.get() {
            Ok(mode) => {
                report.usb_mode_hid = Some(mode.label().to_string());
                recorder.pass("hid.usb_mode", mode.label());
            }
            Err(error) => recorder.fail("hid.usb_mode", error.to_string()),
        },
        Err(error) => recorder.fail("hid.usb_mode", error.to_string()),
    }

    match session.close() {
        Ok(()) => recorder.pass("hid.close", "session closed"),
        Err(error) => recorder.fail("hid.close", error.to_string()),
    }
}

fn read_pair(
    read: &mut impl FnMut(&str, u16) -> Option<u8>,
    name: &str,
    high: u16,
    low: u16,
) -> Option<u16> {
    let high_value = read(&format!("{name}_h"), high)?;
    let low_value = read(&format!("{name}_l"), low)?;
    Some((u16::from(high_value) << 8) | u16::from(low_value))
}

/// Per-chip raw diagnostic read plan: (HDMI status register, Core's read
/// attempts in order). Mirrors the chip implementations in
/// `Openterface_Core/src/chip/video_chip_controller.c` and the Qt reference.
fn raw_read_probe_plan(chip: VideoChipKind) -> (u16, &'static [(u8, usize)]) {
    match chip {
        VideoChipKind::Ms2109 => (0xFA8C, &[(0x00, 9), (0x01, 9)]),
        VideoChipKind::Ms2109s => (0xFD9C, &[(0x00, 11), (0x01, 11), (0x00, 65)]),
        VideoChipKind::Ms2130s | VideoChipKind::Unknown => {
            (0xFA8D, &[(0x01, 11), (0x00, 11), (0x00, 65)])
        }
    }
}

fn probe_raw_reads(
    session: &HidSession,
    address: u16,
    attempts: &[(u8, usize)],
) -> Vec<RawAttempt> {
    let mut results = Vec::new();
    for &(report_id, report_len) in attempts {
        let mut request = vec![0u8; report_len];
        request[0] = report_id;
        request[1] = 0xB5;
        request[2] = (address >> 8) as u8;
        request[3] = (address & 0xFF) as u8;
        let mut result = RawAttempt {
            report_id,
            report_len,
            command: 0xB5,
            address: format!("0x{address:04X}"),
            send_ok: false,
            get_ok: false,
            response_len: 0,
            value: None,
            error: None,
        };
        match session.send_feature_report(&request) {
            Ok(()) => {
                result.send_ok = true;
                let mut response = vec![0u8; report_len];
                response[0] = report_id;
                match session.get_feature_report(&mut response) {
                    Ok(length) => {
                        result.get_ok = true;
                        result.response_len = length;
                        if length > 4 {
                            result.value = Some(response[4]);
                        }
                    }
                    Err(error) => result.error = Some(format!("get: {error}")),
                }
            }
            Err(error) => result.error = Some(format!("send: {error}")),
        }
        results.push(result);
    }
    results
}

fn run_serial_checks(
    serial_info: &DeviceInfo,
    report: &mut HardwareReport,
    recorder: &mut Recorder,
) {
    let chip = SerialChipKind::from_vid_pid(serial_info.vendor_id(), serial_info.product_id());
    if chip != SerialChipKind::Ch32v208 {
        // Legacy CH9329 switches USB role via MS21xx register + DTR pulse; the
        // serial 0x17 command is CH32V208-only and would desync the parser.
        recorder.pass(
            "serial.usb_switch_query",
            "skipped: legacy CH9329 uses MS21xx register + DTR switch",
        );
        recorder.pass(
            "serial.usb_mode",
            "skipped: legacy CH9329 has no serial USB role command",
        );
        run_serial_session_checks(serial_info, report, recorder);
        return;
    }
    let mut transport = match SerialTransport::init_serial(serial_info) {
        Ok(transport) => {
            recorder.pass("serial.transport_init", "serial transport initialized");
            transport
        }
        Err(error) => {
            recorder.fail("serial.transport_init", error.to_string());
            return;
        }
    };
    if let Err(error) = transport.open() {
        recorder.fail("serial.open", error.to_string());
        return;
    }
    recorder.pass("serial.open", serial_info.serial_path());

    // Raw CH9329 USB switch query (query only, never switches role).
    let query = build_usb_switch_packet(usb_switch_request::QUERY);
    let mut switch_report = SerialUsbSwitch {
        request_hex: String::new(),
        response_hex: String::new(),
        status_byte: None,
        mode: None,
        error: None,
    };
    match query {
        Ok(packet) => {
            switch_report.request_hex = hex_bytes(&packet);
            let write_result = transport.write(&packet);
            if let Err(error) = write_result {
                switch_report.error = Some(format!("write: {error}"));
            } else {
                let mut buffer = [0u8; USB_SWITCH_PKT_SIZE + 16];
                match transport.read(&mut buffer) {
                    Ok(length) => {
                        let response = &buffer[..length];
                        switch_report.response_hex = hex_bytes(response);
                        if length < USB_SWITCH_RESPONSE_SIZE {
                            switch_report.error = Some(format!(
                                "short response: {length} bytes, expected {USB_SWITCH_RESPONSE_SIZE}"
                            ));
                        } else {
                            match parse_usb_switch_response(&response[..USB_SWITCH_RESPONSE_SIZE]) {
                                Ok(status) => {
                                    switch_report.status_byte = Some(status);
                                    let mode = if status == 0x01 {
                                        UsbMode::Target
                                    } else {
                                        UsbMode::Host
                                    };
                                    switch_report.mode = Some(mode.label().to_string());
                                    recorder.pass(
                                        "serial.usb_switch_query",
                                        format!(
                                            "tx=[{}] rx=[{}] status=0x{:02x} mode={}",
                                            switch_report.request_hex,
                                            switch_report.response_hex,
                                            status,
                                            mode.label()
                                        ),
                                    );
                                }
                                Err(error) => {
                                    switch_report.error = Some(format!("parse: {error}"));
                                }
                            }
                        }
                    }
                    Err(error) => switch_report.error = Some(format!("read: {error}")),
                }
            }
        }
        Err(error) => switch_report.error = Some(format!("build: {error}")),
    }
    if let Some(error) = &switch_report.error {
        recorder.fail("serial.usb_switch_query", error.clone());
    }
    report.serial_usb_switch = Some(switch_report);

    // Same query through the Core USB-mode endpoint + CH32V208 provider.
    let mut endpoint = UsbModeEndpoint::new();
    let bind = endpoint
        .bind_device(serial_info)
        .and_then(|()| endpoint.bind_transport(&transport));
    match bind {
        Ok(()) => match endpoint.get() {
            Ok(mode) => {
                report.usb_mode_serial = Some(mode.label().to_string());
                recorder.pass("serial.usb_mode", mode.label());
            }
            Err(error) => recorder.fail("serial.usb_mode", error.to_string()),
        },
        Err(error) => recorder.fail("serial.usb_mode", error.to_string()),
    }

    match transport.close() {
        Ok(()) => recorder.pass("serial.close", "port closed"),
        Err(error) => recorder.fail("serial.close", error.to_string()),
    }

    run_serial_session_checks(serial_info, report, recorder);
}

fn run_serial_session_checks(
    serial_info: &DeviceInfo,
    report: &mut HardwareReport,
    recorder: &mut Recorder,
) {
    let mut view = SerialSessionView {
        chip: "-".to_string(),
        baudrate: 0,
        version: None,
        target_connected: None,
        indicators: None,
        usb_mode: None,
        input_write: false,
        reset: false,
        error: None,
    };

    let mut session = match SerialSession::open(serial_info) {
        Ok(session) => session,
        Err(error) => {
            view.error = Some(error.to_string());
            recorder.fail("serial.session_open", error.to_string());
            report.serial_session = Some(view);
            return;
        }
    };
    view.chip = session.chip().label().to_string();
    view.baudrate = session.baudrate();
    recorder.pass(
        "serial.session_open",
        format!("chip={} baudrate={}", view.chip, view.baudrate),
    );

    match session.info() {
        Some(info) => {
            view.version = Some(info.version);
            view.target_connected = Some(info.target_connected);
            view.indicators = Some(info.indicators);
            recorder.pass(
                "serial.session_info",
                format!(
                    "version=0x{:02x} target_connected={} indicators=0x{:02x}",
                    info.version, info.target_connected, info.indicators
                ),
            );
        }
        None => recorder.fail("serial.session_info", "GET_INFO returned no info"),
    }

    if session.chip() == SerialChipKind::Ch32v208 {
        match session.usb_mode() {
            Ok(mode) => {
                view.usb_mode = Some(mode.label().to_string());
                recorder.pass("serial.session_usb_mode", mode.label());
            }
            Err(error) => recorder.fail("serial.session_usb_mode", error.to_string()),
        }
    } else {
        recorder.pass(
            "serial.session_usb_mode",
            "skipped: legacy CH9329 path uses MS21xx register + DTR pulse",
        );
    }

    // Harmless input write probe: all-zero keyboard report releases every key
    // and cannot type anything, but exercises the packet path end to end.
    match build_keyboard(0, &[], 0) {
        Ok(packet) => match session.send_packet(&packet) {
            Ok(()) => match session.get_info() {
                Ok(info) => {
                    view.input_write = true;
                    recorder.pass(
                        "serial.session_input_write",
                        format!(
                            "wrote {} byte key-release report; link alive (version=0x{:02x})",
                            packet.len(),
                            info.version
                        ),
                    );
                }
                Err(error) => recorder.fail(
                    "serial.session_input_write",
                    format!("write ok but follow-up GET_INFO failed: {error}"),
                ),
            },
            Err(error) => {
                recorder.fail("serial.session_input_write", error.to_string());
            }
        },
        Err(error) => recorder.fail("serial.session_input_write", error.to_string()),
    }

    // Software reset probe: CH9329 recovers an unresponsive chip via
    // `CMD_RESET` (0x0F). CH32V208 uses the firmware 0x31 system reset during
    // transport open instead, so the standalone command is skipped there.
    if session.chip() == SerialChipKind::Ch9329 {
        match session.reset() {
            Ok(()) => {
                view.reset = true;
                let version = session
                    .info()
                    .map(|info| format!("version=0x{:02x}", info.version))
                    .unwrap_or_else(|| "GET_INFO verified".to_string());
                recorder.pass("serial.session_reset", format!("CMD_RESET ok ({version})"));
            }
            Err(error) => recorder.fail("serial.session_reset", error.to_string()),
        }
    } else {
        recorder.pass(
            "serial.session_reset",
            "skipped: CH32V208 uses firmware 0x31 reset during open",
        );
    }

    match session.close() {
        Ok(()) => recorder.pass("serial.session_close", "session closed"),
        Err(error) => recorder.fail("serial.session_close", error.to_string()),
    }
    report.serial_session = Some(view);
}

/// Human-readable report.
pub fn render_text(report: &HardwareReport) -> String {
    let mut out = String::new();
    out.push_str("Openterface hardware test\n");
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
        "  backends: hid={} serial={} ({})\n",
        report.hid_backend, report.serial_backend, report.backend_registration
    ));

    if let Some(node) = &report.video_node {
        out.push_str(&format!(
            "  video node: {} role={} generation={} video_chip={} name=\"{}\" location={}\n",
            node.id, node.role, node.generation, node.video_chip, node.name, node.location
        ));
    } else {
        out.push_str("  video node: not found\n");
    }
    if let Some(node) = &report.serial_node {
        out.push_str(&format!(
            "  serial node: {} role={} serial_chip={} name=\"{}\" location={}\n",
            node.id, node.role, node.serial_chip, node.name, node.location
        ));
    } else {
        out.push_str("  serial node: not found\n");
    }
    out.push_str(&format!(
        "  serial port: {}\n",
        report.serial_port.as_deref().unwrap_or("-")
    ));

    if !report.hid_devices.is_empty() {
        out.push_str("  relevant HID interfaces:\n");
        for device in &report.hid_devices {
            out.push_str(&format!(
                "    {} locator={} usage={}:{} \"{}\" [{}]\n",
                device.id,
                device.locator,
                device.usage_page,
                device.usage,
                device.product,
                device.transport
            ));
        }
    }

    if let Some(chip) = &report.chip {
        out.push_str(&format!("  chip detect: {chip}\n"));
    }
    if !report.raw_attempts.is_empty() {
        out.push_str(&format!(
            "  raw read attempts at {}:\n",
            report
                .raw_attempts
                .first()
                .map(|attempt| attempt.address.as_str())
                .unwrap_or("?")
        ));
        for attempt in &report.raw_attempts {
            out.push_str(&format!(
                "    report_id=0x{:02x} len={} cmd=0x{:02x}: send={} get={} n={} value={}",
                attempt.report_id,
                attempt.report_len,
                attempt.command,
                if attempt.send_ok { "ok" } else { "fail" },
                if attempt.get_ok { "ok" } else { "fail" },
                attempt.response_len,
                attempt
                    .value
                    .map(|value| format!("0x{value:02x}"))
                    .unwrap_or_else(|| "-".to_string()),
            ));
            if let Some(error) = &attempt.error {
                out.push_str(&format!(" ({error})"));
            }
            out.push('\n');
        }
    }
    if !report.registers.is_empty() {
        out.push_str("  registers:\n");
        for register in &report.registers {
            match register.value {
                Some(value) => out.push_str(&format!(
                    "    {} {} = 0x{:02x}\n",
                    register.address, register.name, value
                )),
                None => out.push_str(&format!(
                    "    {} {} = <error: {}>\n",
                    register.address,
                    register.name,
                    register.error.as_deref().unwrap_or("unknown")
                )),
            }
        }
    }
    if let Some(firmware) = &report.firmware {
        out.push_str(&format!(
            "  firmware: {} (code {})\n",
            firmware,
            report
                .firmware_code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "?".to_string())
        ));
    }
    if let Some(status) = &report.video_status {
        if status.hdmi_connected {
            out.push_str(&format!(
                "  video status: connected=true {}x{} @ {} fps, pixel clock {} kHz\n",
                status.width,
                status.height,
                format_fps(status.fps_milli),
                status.pixel_clock_khz
            ));
        } else {
            out.push_str("  video status: connected=false (no HDMI source)\n");
        }
    }
    if let Some(mode) = &report.usb_mode_hid {
        out.push_str(&format!("  usb mode (HID/MS21xx): {mode}\n"));
    }
    if let Some(switch) = &report.serial_usb_switch {
        out.push_str(&format!(
            "  serial usb switch: tx=[{}] rx=[{}] mode={}{}\n",
            switch.request_hex,
            switch.response_hex,
            switch.mode.as_deref().unwrap_or("-"),
            switch
                .error
                .as_ref()
                .map(|error| format!(" error={error}"))
                .unwrap_or_default()
        ));
    }
    if let Some(mode) = &report.usb_mode_serial {
        out.push_str(&format!("  usb mode (serial/CH32V208): {mode}\n"));
    }
    if let Some(session) = &report.serial_session {
        out.push_str(&format!(
            "  serial session: chip={} baudrate={} version={} target_connected={} indicators={} usb_mode={} input_write={} reset={}{}\n",
            session.chip,
            session.baudrate,
            session
                .version
                .map(|version| format!("0x{version:02x}"))
                .unwrap_or_else(|| "-".to_string()),
            session
                .target_connected
                .map(|connected| connected.to_string())
                .unwrap_or_else(|| "-".to_string()),
            session
                .indicators
                .map(|indicators| format!("0x{indicators:02x}"))
                .unwrap_or_else(|| "-".to_string()),
            session.usb_mode.as_deref().unwrap_or("-"),
            session.input_write,
            session.reset,
            session
                .error
                .as_ref()
                .map(|error| format!(" error={error}"))
                .unwrap_or_default()
        ));
    }

    out.push_str("  checks:\n");
    for check in &report.checks {
        out.push_str(&format!(
            "    [{}] {}: {}\n",
            if check.ok { "ok" } else { "FAIL" },
            check.name,
            check.detail
        ));
    }
    let passed = report.checks.iter().filter(|check| check.ok).count();
    let failed = report.checks.len() - passed;
    out.push_str(&format!(
        "  result: {} passed, {} failed ({})\n",
        passed,
        failed,
        if report.ok { "PASS" } else { "FAIL" }
    ));
    out
}

pub fn render_json(report: &HardwareReport) -> String {
    serde_json::to_string_pretty(report)
        .unwrap_or_else(|error| format!("{{\"error\":\"{error}\"}}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_report() -> HardwareReport {
        let checks = vec![
            Check {
                name: "backends.register".into(),
                ok: true,
                detail: "iokit+posix".into(),
            },
            Check {
                name: "hid.chip_detect".into(),
                ok: true,
                detail: "MS2130S".into(),
            },
        ];
        HardwareReport {
            app_version: "0.1.0".into(),
            core_version: "0.1.0".into(),
            core_version_string: "0.1.0".into(),
            hid_backend: "iokit".into(),
            serial_backend: "posix".into(),
            backend_registration: "iokit+posix".into(),
            serial_port: Some("/dev/cu.usbmodem11201".into()),
            video_node: Some(NodeView {
                id: "345f:2132".into(),
                name: "USB2 Video".into(),
                manufacturer: "MACROSILICON".into(),
                serial_number: "20210621".into(),
                location: "01140000".into(),
                role: "video_composite".into(),
                generation: "kvm-go-gen3".into(),
                video_chip: "MS2130S".into(),
                serial_chip: "-".into(),
            }),
            serial_node: None,
            hid_devices: vec![HidDeviceView {
                id: "345f:2132".into(),
                locator: "345f:2132@01140000".into(),
                location_id: "01140000".into(),
                usage_page: "ff00".into(),
                usage: "0001".into(),
                product: "USB2 Video".into(),
                manufacturer: "MACROSILICON".into(),
                serial_number: "20210621".into(),
                transport: "USB".into(),
            }],
            chip: Some("MS2130S".into()),
            register_map_ok: true,
            raw_attempts: vec![RawAttempt {
                report_id: 0x01,
                report_len: 11,
                command: 0xB5,
                address: "0xFA8D".into(),
                send_ok: true,
                get_ok: true,
                response_len: 11,
                value: Some(0x01),
                error: None,
            }],
            registers: vec![RegisterValue {
                name: "hdmi_status".into(),
                address: "0xFA8D".into(),
                value: Some(0x01),
                error: None,
            }],
            firmware: Some("25.08.13.09".into()),
            firmware_code: Some(25_081_309),
            video_status: Some(VideoStatusView {
                hdmi_connected: true,
                width: 1920,
                height: 1080,
                fps_milli: 60_000,
                pixel_clock_khz: 148_500,
            }),
            usb_mode_hid: Some("host".into()),
            serial_usb_switch: Some(SerialUsbSwitch {
                request_hex: "57 ab 00 17 00 00 00 00 00 03 2a".into(),
                response_hex: "57 ab 00 97 01 00 ed".into(),
                status_byte: Some(0x00),
                mode: Some("host".into()),
                error: None,
            }),
            usb_mode_serial: Some("host".into()),
            serial_session: Some(SerialSessionView {
                chip: "CH32V208".into(),
                baudrate: 115200,
                version: Some(0x01),
                target_connected: Some(true),
                indicators: Some(0x00),
                usb_mode: Some("host".into()),
                input_write: true,
                reset: true,
                error: None,
            }),
            checks,
            ok: true,
        }
    }

    #[test]
    fn decodes_firmware_versions() {
        assert_eq!(
            decode_firmware([25, 8, 13, 9]),
            (25_081_309, "25.08.13.09".to_string())
        );
        assert_eq!(
            decode_firmware([1, 2, 3, 4]),
            (1_020_304, "01.02.03.04".to_string())
        );
    }

    #[test]
    fn raw_read_probe_plan_matches_chip_register_maps() {
        let (address, attempts) = raw_read_probe_plan(VideoChipKind::Ms2109);
        assert_eq!(address, 0xFA8C);
        assert_eq!(attempts, &[(0x00, 9), (0x01, 9)]);

        let (address, attempts) = raw_read_probe_plan(VideoChipKind::Ms2109s);
        assert_eq!(address, 0xFD9C);
        assert_eq!(attempts, &[(0x00, 11), (0x01, 11), (0x00, 65)]);

        let (address, attempts) = raw_read_probe_plan(VideoChipKind::Ms2130s);
        assert_eq!(address, 0xFA8D);
        assert_eq!(attempts, &[(0x01, 11), (0x00, 11), (0x00, 65)]);
    }

    #[test]
    fn formats_fps_milli() {
        assert_eq!(format_fps(60_000), "60.000");
        assert_eq!(format_fps(59_940), "59.940");
    }

    #[test]
    fn text_report_contains_key_sections() {
        let report = sample_report();
        let text = render_text(&report);
        assert!(text.contains("Openterface hardware test"));
        assert!(text.contains("video node: 345f:2132"));
        assert!(text.contains("chip detect: MS2130S"));
        assert!(text.contains("report_id=0x01 len=11"));
        assert!(text.contains("firmware: 25.08.13.09 (code 25081309)"));
        assert!(text.contains("1920x1080 @ 60.000 fps"));
        assert!(text.contains("serial usb switch: tx=["));
        assert!(text.contains(
            "serial session: chip=CH32V208 baudrate=115200 version=0x01 target_connected=true indicators=0x00 usb_mode=host input_write=true reset=true"
        ));
        assert!(text.contains("result: 2 passed, 0 failed (PASS)"));
    }

    #[test]
    fn json_report_serializes_all_fields() {
        let report = sample_report();
        let value: serde_json::Value =
            serde_json::from_str(&render_json(&report)).expect("valid JSON");
        assert_eq!(value["ok"], true);
        assert_eq!(value["chip"], "MS2130S");
        assert_eq!(value["raw_attempts"][0]["value"], 1);
        assert_eq!(value["serial_session"]["chip"], "CH32V208");
        assert_eq!(value["serial_session"]["baudrate"], 115200);
        assert_eq!(value["serial_session"]["input_write"], true);
        assert_eq!(value["serial_session"]["reset"], true);
        assert_eq!(value["checks"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn hex_formatting() {
        assert_eq!(hex_bytes(&[0x57, 0xab, 0x00, 0x17]), "57 ab 00 17");
        assert_eq!(hex_bytes(&[]), "");
    }
}
