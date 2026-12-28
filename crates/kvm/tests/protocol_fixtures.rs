//! Golden protocol-frame fixtures: request builders, mock device replies,
//! stream reassembly and `SerialSession` command traffic.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use openterface_kvm_essential_core::mock::{MockHidBackend, MockSerialBackend};
use openterface_kvm_essential_core::protocol::{
    build_usb_switch_packet, parse_ch9329_packet, usb_switch_request,
};
use openterface_kvm_essential_core::stream::StreamParser;
use openterface_kvm_essential_core::{
    register_backends, CoreError, DeviceInfo, SerialTransport, Status, UsbMode,
};
use openterface_kvm_essential_kvm::serial::{
    build_set_para_cfg, ChipInfo, SerialError, SerialSession,
};
use openterface_kvm_essential_kvm::serial::{CMD_GET_INFO, CMD_GET_PARA_CFG, CMD_RESET};
use serde_json::Value;

static REGISTRY_LOCK: Mutex<()> = Mutex::new(());

fn lock_registry() -> std::sync::MutexGuard<'static, ()> {
    REGISTRY_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn fixture() -> Value {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/protocol_golden.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).expect("valid fixture JSON")
}

fn hex_bytes(value: &Value) -> Vec<u8> {
    value
        .as_array()
        .expect("byte array")
        .iter()
        .map(|v| u8::try_from(v.as_u64().expect("byte")).expect("byte in 0..=255"))
        .collect()
}

fn section_map(root: &Value, section: &str) -> HashMap<String, Vec<u8>> {
    let mut map = HashMap::new();
    for entry in root[section]
        .as_array()
        .unwrap_or_else(|| panic!("{section}"))
    {
        let name = entry["name"].as_str().expect("name").to_string();
        map.insert(name, hex_bytes(&entry["packet"]));
    }
    map
}

fn serial_device(vid: u16, pid: u16, baudrate: u32) -> DeviceInfo {
    let mut device = DeviceInfo::new();
    device
        .set_vendor_product(vid, pid)
        .set_serial_path("mock://serial")
        .set_profile_id("mock")
        .set_interface_flags(openterface_kvm_essential_core::interface::SERIAL)
        .set_default_baudrate(baudrate);
    device
}

fn read_all(transport: &mut SerialTransport) -> Vec<u8> {
    let mut buffer = [0u8; 256];
    let mut collected = Vec::new();
    loop {
        match transport.read(&mut buffer) {
            Ok(count) => collected.extend_from_slice(&buffer[..count]),
            Err(CoreError::Status(Status::Timeout)) => break,
            Err(error) => panic!("unexpected read error: {error}"),
        }
    }
    collected
}

fn exchange(transport: &mut SerialTransport, request: &[u8], expected: &[u8], label: &str) {
    transport
        .write(request)
        .unwrap_or_else(|e| panic!("write {label}: {e}"));
    let actual = read_all(transport);
    assert_eq!(actual, expected, "{label} reply");
}

#[test]
fn protocol_request_builders_match_fixture() {
    let root = fixture();
    let requests = section_map(&root, "requests");

    let mut built = HashMap::new();
    built.insert("get_info".to_string(), CMD_GET_INFO.to_vec());
    built.insert("get_para_cfg".to_string(), CMD_GET_PARA_CFG.to_vec());
    built.insert("reset".to_string(), CMD_RESET.to_vec());
    built.insert(
        "usb_switch_host".to_string(),
        build_usb_switch_packet(usb_switch_request::HOST)
            .unwrap()
            .to_vec(),
    );
    built.insert(
        "usb_switch_target".to_string(),
        build_usb_switch_packet(usb_switch_request::TARGET)
            .unwrap()
            .to_vec(),
    );
    built.insert(
        "usb_switch_query".to_string(),
        build_usb_switch_packet(usb_switch_request::QUERY)
            .unwrap()
            .to_vec(),
    );
    built.insert(
        "set_para_cfg_9600_mode_02".to_string(),
        build_set_para_cfg(9600, 0x02).unwrap(),
    );
    built.insert(
        "set_para_cfg_115200_mode_02".to_string(),
        build_set_para_cfg(115200, 0x02).unwrap(),
    );

    assert_eq!(built.len(), requests.len());
    for (name, expected) in &requests {
        let packet = built
            .get(name)
            .unwrap_or_else(|| panic!("no builder for fixture request {name}"));
        assert_eq!(packet, expected, "{name}");
        assert_eq!(packet[0], 0x57);
        assert_eq!(packet[1], 0xAB);
        assert!(parse_ch9329_packet(packet).is_ok(), "{name}");
        let sum = packet[..packet.len() - 1]
            .iter()
            .fold(0u8, |acc, &byte| acc.wrapping_add(byte));
        assert_eq!(packet[packet.len() - 1], sum, "{name} checksum once");
    }
}

#[test]
fn protocol_response_fixtures_parse_with_core() {
    let root = fixture();
    let responses = section_map(&root, "responses");

    for (name, packet) in &responses {
        if name.starts_with("bad_checksum") {
            assert!(
                packet[packet.len() - 1]
                    != packet[..packet.len() - 1]
                        .iter()
                        .fold(0u8, |acc, &byte| acc.wrapping_add(byte)),
                "{name} must have a broken checksum"
            );
            let error =
                parse_ch9329_packet(packet).expect_err("strict parser rejects bad checksum");
            assert_eq!(error, CoreError::Status(Status::Io));
            let (parsed, status) =
                openterface_kvm_essential_core::protocol::parse_ch9329_packet_lenient(packet);
            assert!(!parsed.valid);
            assert_eq!(status, Status::Io);
            assert_eq!(parsed.data[2], 0x04);
            continue;
        }
        let parsed = parse_ch9329_packet(packet).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(parsed.valid, "{name}");
        assert_eq!(
            packet[packet.len() - 1],
            packet[..packet.len() - 1]
                .iter()
                .fold(0u8, |acc, &byte| acc.wrapping_add(byte)),
            "{name} checksum once"
        );
    }

    // Spot-check the payloads decoded by SerialSession.
    let info = parse_ch9329_packet(&responses["get_info_v01_target_indicators07"]).unwrap();
    assert_eq!(info.data, vec![0x01, 0x01, 0x07, 0, 0, 0, 0, 0]);
    let para = parse_ch9329_packet(&responses["get_para_cfg_115200"]).unwrap();
    assert_eq!(para.data.len(), 50);
    assert_eq!(&para.data[..7], &[0x02, 0x80, 0x00, 0x00, 0x01, 0xC2, 0x00]);
    let switch = parse_ch9329_packet(&responses["usb_switch_target"]).unwrap();
    assert_eq!(switch.data, vec![0x01]);
    assert_eq!(switch.header[3], 0x97);
}

#[test]
fn mock_device_replies_match_protocol_fixture() {
    let _guard = lock_registry();
    let root = fixture();
    let requests = section_map(&root, "requests");
    let responses = section_map(&root, "responses");

    let serial = MockSerialBackend::new();
    let state = serial.state();
    {
        let mut state = state.lock().unwrap();
        state.device_baudrate = Some(9600);
        state.info_version = 0x01;
        state.target_connected = true;
        state.indicators = 0x07;
        state.usb_mode = UsbMode::Host;
    }
    let _registration =
        register_backends(MockHidBackend::new(), serial.clone()).expect("register backends");

    let device = serial_device(0x1A86, 0x7523, 9600);
    let mut transport = SerialTransport::init_serial(&device).expect("init transport");
    transport.open().expect("open");

    exchange(
        &mut transport,
        &requests["get_info"],
        &responses["get_info_v01_target_indicators07"],
        "get_info",
    );
    exchange(
        &mut transport,
        &requests["get_para_cfg"],
        &responses["get_para_cfg_9600"],
        "get_para_cfg",
    );
    exchange(
        &mut transport,
        &requests["usb_switch_query"],
        &responses["usb_switch_host"],
        "usb_switch_query (host)",
    );
    exchange(
        &mut transport,
        &requests["usb_switch_target"],
        &responses["usb_switch_target"],
        "usb_switch_target",
    );
    exchange(
        &mut transport,
        &requests["usb_switch_query"],
        &responses["usb_switch_target"],
        "usb_switch_query (target)",
    );

    // Keyboard, mouse absolute and media commands are acknowledged with 0x82/0x84/0x83.
    exchange(
        &mut transport,
        &[
            0x57, 0xAB, 0x00, 0x02, 0x08, 0, 0, 0x04, 0, 0, 0, 0, 0, 0x10,
        ],
        &responses["keyboard_ack"],
        "keyboard command",
    );
    exchange(
        &mut transport,
        &[0x57, 0xAB, 0x00, 0x04, 0x07, 0x02, 1, 0, 8, 0, 8, 0, 0x20],
        &responses["mouse_abs_ack"],
        "mouse absolute command",
    );
    exchange(
        &mut transport,
        &[0x57, 0xAB, 0x00, 0x03, 0x04, 0x02, 1, 0, 0, 0x0C],
        &responses["media_ack"],
        "media command",
    );

    // Baudrate switch: SET_PARA_CFG then RESET applies the new rate.
    exchange(
        &mut transport,
        &requests["set_para_cfg_115200_mode_02"],
        &responses["set_para_cfg_ok"],
        "set_para_cfg 115200",
    );
    exchange(
        &mut transport,
        &requests["reset"],
        &responses["reset_ok"],
        "reset",
    );
    transport.close().expect("close");
    drop(transport);

    assert_eq!(state.lock().unwrap().device_baudrate, Some(115200));

    let fast_device = serial_device(0x1A86, 0x7523, 115200);
    let mut fast = SerialTransport::init_serial(&fast_device).expect("init fast");
    fast.open().expect("open fast");
    fast.write(&requests["get_para_cfg"]).unwrap();
    assert_eq!(read_all(&mut fast), responses["get_para_cfg_115200"]);
    fast.close().expect("close fast");
}

#[test]
fn serial_session_drives_protocol_fixture_requests() {
    let _guard = lock_registry();
    let root = fixture();
    let requests = section_map(&root, "requests");
    let responses = section_map(&root, "responses");

    let serial = MockSerialBackend::new();
    let state = serial.state();
    {
        let mut state = state.lock().unwrap();
        state.device_baudrate = Some(9600);
        state.info_version = 0x01;
        state.target_connected = true;
        state.indicators = 0x07;
        state.usb_mode = UsbMode::Host;
    }
    let _registration =
        register_backends(MockHidBackend::new(), serial.clone()).expect("register backends");

    let device = serial_device(0x1A86, 0x7523, 9600);
    let mut session = SerialSession::open(&device).expect("open session");
    assert_eq!(session.baudrate(), 115200);
    assert_eq!(
        session.info(),
        Some(ChipInfo {
            version: 0x01,
            target_connected: true,
            indicators: 0x07,
            firmware_version: 0,
            capabilities: 0,
        })
    );
    // CH9329 does not use serial 0x17 (Core capability: only CH32V208).
    assert_eq!(
        session.usb_mode(),
        Err(SerialError::Unsupported(
            "serial USB switch requires CH32V208".into()
        ))
    );

    let writes = state.lock().unwrap().writes.clone();
    assert_eq!(writes.len(), 6);
    assert_eq!(writes[0], requests["get_para_cfg"]);
    assert_eq!(writes[1], requests["get_info"]);
    assert_eq!(writes[2], requests["set_para_cfg_115200_mode_02"]);
    assert_eq!(writes[3], requests["reset"]);
    assert_eq!(writes[4], requests["get_para_cfg"]);
    assert_eq!(writes[5], requests["get_info"]);

    // The fixture response stream also parses cleanly through StreamParser.
    let mut combined = Vec::new();
    for name in [
        "get_info_v01_target_indicators07",
        "get_para_cfg_9600",
        "usb_switch_host",
        "usb_switch_target",
    ] {
        combined.extend_from_slice(&responses[name]);
    }
    let mut parser = StreamParser::new();
    for byte in &combined {
        parser.push(&[*byte]);
    }
    let mut framed = Vec::new();
    while let Some(frame) = parser.next_frame() {
        assert!(frame.is_valid());
        framed.extend_from_slice(&frame.raw);
    }
    assert_eq!(framed, combined);
    assert_eq!(parser.dropped_bytes(), 0);
    assert_eq!(parser.buffered(), 0);

    session.close().expect("close");
}
