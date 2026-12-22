//! Integration tests for the mock serial backend and Core serial transport:
//! stream delivery, CH9329 command auto-replies, baudrate simulation,
//! error propagation and write recording.

use std::sync::Mutex;

use openterface_kvm_essential_core::input::{build_keyboard, build_mouse_abs};
use openterface_kvm_essential_core::mock::{MockHidBackend, MockSerialBackend};
use openterface_kvm_essential_core::protocol::{
    build_usb_switch_packet, parse_ch9329_packet, parse_usb_switch_response, usb_switch_request,
};
use openterface_kvm_essential_core::stream::StreamParser;
use openterface_kvm_essential_core::{
    register_backends, CoreError, DeviceInfo, SerialTransport, Status, UsbMode,
};

static REGISTRY_LOCK: Mutex<()> = Mutex::new(());

fn lock_registry() -> std::sync::MutexGuard<'static, ()> {
    REGISTRY_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn ch9329_frame(cmd: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0x57, 0xAB, 0x00, cmd, payload.len() as u8];
    frame.extend_from_slice(payload);
    let sum = frame.iter().fold(0u8, |acc, &byte| acc.wrapping_add(byte));
    frame.push(sum);
    frame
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

#[test]
fn mock_serial_auto_replies_get_info_and_param_config() {
    let _guard = lock_registry();

    let serial = MockSerialBackend::new();
    let state = serial.state();
    {
        let mut state = state.lock().unwrap();
        state.device_baudrate = Some(9600);
        state.target_connected = true;
        state.indicators = 0x05;
    }
    let _registration =
        register_backends(MockHidBackend::new(), serial).expect("register backends");

    let device = serial_device(0x1A86, 0x7523, 9600); // CH9329
    let mut transport = SerialTransport::init_serial(&device).expect("init transport");
    transport.open().expect("open");

    // GET_INFO -> 0x81 reply: version, targetConnected, indicators.
    let get_info = ch9329_frame(0x01, &[]);
    assert_eq!(get_info, vec![0x57, 0xAB, 0x00, 0x01, 0x00, 0x03]);
    transport.write(&get_info).expect("write get info");
    let reply = read_all(&mut transport);
    assert_eq!(reply.len(), 14);
    let packet = parse_ch9329_packet(&reply).expect("parse get info reply");
    assert_eq!(packet.header[3], 0x81);
    assert_eq!(packet.data.len(), 8);
    assert_eq!(packet.data[0], 0x01); // version
    assert_eq!(packet.data[1], 0x01); // target connected
    assert_eq!(packet.data[2], 0x05); // lock indicators

    // GET_PARA_CFG -> 0x88 reply with 0x32-byte config and 9600 baudrate.
    let get_cfg = ch9329_frame(0x08, &[]);
    transport.write(&get_cfg).expect("write get config");
    let reply = read_all(&mut transport);
    assert_eq!(reply.len(), 56);
    let packet = parse_ch9329_packet(&reply).expect("parse config reply");
    assert_eq!(packet.header[3], 0x88);
    assert_eq!(packet.header[4], 0x32);
    assert_eq!(packet.data.len(), 50);
    assert_eq!(packet.data[0], 0x02);
    assert_eq!(&packet.data[3..7], &[0x00, 0x00, 0x25, 0x80]);

    // SET_PARA_CFG: stage 115200, then reset applies the new baudrate.
    let mut payload = vec![0u8; 50];
    payload[0] = 0x02;
    payload[1] = 0x80;
    payload[3..7].copy_from_slice(&115200u32.to_be_bytes());
    let set_cfg = ch9329_frame(0x09, &payload);
    assert_eq!(set_cfg.len(), 56);
    transport.write(&set_cfg).expect("write set config");
    let reply = read_all(&mut transport);
    let packet = parse_ch9329_packet(&reply).expect("parse set config reply");
    assert_eq!(packet.header[3], 0x89);
    assert_eq!(packet.data, vec![0x00]);
    assert_eq!(state.lock().unwrap().configured_baudrate, Some(115200));

    let reset = ch9329_frame(0x0F, &[]);
    transport.write(&reset).expect("write reset");
    let reply = read_all(&mut transport);
    let packet = parse_ch9329_packet(&reply).expect("parse reset reply");
    assert_eq!(packet.header[3], 0x8F);
    assert_eq!(packet.data, vec![0x00]);
    assert_eq!(state.lock().unwrap().device_baudrate, Some(115200));

    // The old 9600 line rate no longer reaches the device.
    transport.write(&get_info).expect("write stale baud");
    let mut buffer = [0u8; 32];
    assert_eq!(
        transport.read(&mut buffer),
        Err(CoreError::Status(Status::Timeout))
    );

    transport.close().expect("close");
    drop(transport);

    // Re-opening at 115200 talks to the device again.
    let fast_device = serial_device(0x1A86, 0x7523, 115200);
    let mut transport = SerialTransport::init_serial(&fast_device).expect("re-init transport");
    transport.open().expect("open at 115200");
    transport.write(&get_info).expect("write get info");
    let reply = read_all(&mut transport);
    let packet = parse_ch9329_packet(&reply).expect("parse reply at 115200");
    assert_eq!(packet.header[3], 0x81);
    transport.close().expect("close at 115200");
}

#[test]
fn mock_serial_stream_partial_reads_recover_boot_and_reply_frames() {
    let _guard = lock_registry();

    let serial = MockSerialBackend::new();
    let state = serial.state();
    {
        let mut state = state.lock().unwrap();
        // Boot GET_INFO frame followed by the 0x17 reply.
        state.pending_response.extend_from_slice(&[
            0x57, 0xAB, 0x00, 0x81, 0x08, 0x01, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x92,
        ]);
        state
            .pending_response
            .extend_from_slice(&[0x57, 0xAB, 0x00, 0x97, 0x01, 0x01, 0x9B]);
    }
    let _registration =
        register_backends(MockHidBackend::new(), serial).expect("register backends");

    let device = serial_device(0x1A86, 0xFE0C, 9600);
    let mut transport = SerialTransport::init_serial(&device).expect("init transport");
    transport.open().expect("open");

    let mut parser = StreamParser::new();
    let mut frames = Vec::new();
    // Small reads split the queued bytes across multiple transport calls.
    let mut buffer = [0u8; 4];
    loop {
        match transport.read(&mut buffer) {
            Ok(count) => {
                parser.push(&buffer[..count]);
                while let Some(frame) = parser.next_frame() {
                    frames.push(frame);
                }
            }
            Err(CoreError::Status(Status::Timeout)) => break,
            Err(error) => panic!("unexpected read error: {error}"),
        }
    }
    assert!(parser.buffered() == 0);
    assert_eq!(parser.dropped_bytes(), 0);
    assert_eq!(frames.len(), 2);
    assert!(frames[0].is_valid());
    assert_eq!(frames[0].packet.header[3], 0x81);
    assert_eq!(frames[1].packet.header[3], 0x97);
    assert_eq!(frames[1].packet.data, vec![0x01]);
    transport.close().expect("close");
}

#[test]
fn mock_serial_keyboard_mouse_and_media_commands_are_acknowledged() {
    let _guard = lock_registry();

    let serial = MockSerialBackend::new();
    let _registration =
        register_backends(MockHidBackend::new(), serial.clone()).expect("register backends");

    let device = serial_device(0x1A86, 0x7523, 9600);
    let mut transport = SerialTransport::init_serial(&device).expect("init transport");
    transport.open().expect("open");

    let keyboard = build_keyboard(0x02, &[0x04], 0x01).expect("keyboard packet");
    transport.write(&keyboard).expect("write keyboard");
    let reply = read_all(&mut transport);
    let packet = parse_ch9329_packet(&reply).expect("parse keyboard ack");
    assert_eq!(packet.header[3], 0x82);
    assert_eq!(packet.data, vec![0x00]);

    let mouse = build_mouse_abs(0x01, 1024, 2048, 0).expect("mouse packet");
    transport.write(&mouse).expect("write mouse");
    let reply = read_all(&mut transport);
    let packet = parse_ch9329_packet(&reply).expect("parse mouse ack");
    assert_eq!(packet.header[3], 0x84);
    assert_eq!(packet.data, vec![0x00]);

    // Every write call is preserved for byte-for-byte assertions.
    {
        let state = serial.state();
        let state = state.lock().unwrap();
        assert_eq!(state.writes.len(), 2);
        assert_eq!(state.writes[0], keyboard);
        assert_eq!(state.writes[1], mouse);
        let flattened: Vec<u8> = state.writes.iter().flatten().copied().collect();
        assert_eq!(state.written, flattened);
    }

    transport.close().expect("close");
}

#[test]
fn mock_serial_maps_open_errors_disconnect_and_usb_mode() {
    let _guard = lock_registry();

    let serial = MockSerialBackend::new();
    let state = serial.state();
    state.lock().unwrap().open_status = Some(Status::Busy);
    let _registration =
        register_backends(MockHidBackend::new(), serial.clone()).expect("register backends");

    let device = serial_device(0x1A86, 0xFE0C, 9600);
    let mut transport = SerialTransport::init_serial(&device).expect("init transport");
    assert_eq!(transport.open(), Err(CoreError::Status(Status::Busy)));
    assert!(!transport.is_open());

    {
        let mut state = state.lock().unwrap();
        state.open_status = None;
        state.fail_open = false;
    }
    transport.open().expect("open after clearing error");
    assert!(transport.is_open());

    // 0x17 query through the mock still reports the simulated role.
    {
        let mut state = state.lock().unwrap();
        state.usb_mode = UsbMode::Target;
    }
    let switch = build_usb_switch_packet(usb_switch_request::QUERY).expect("switch query");
    transport.write(&switch).expect("write query");
    let reply = read_all(&mut transport);
    assert_eq!(
        parse_usb_switch_response(&reply[..7]).expect("parse switch reply"),
        0x01
    );

    // Simulated unplug: both directions surface Status::Io.
    state.lock().unwrap().disconnected = true;
    let mut buffer = [0u8; 16];
    assert_eq!(
        transport.read(&mut buffer),
        Err(CoreError::Status(Status::Io))
    );
    assert_eq!(transport.write(&switch), Err(CoreError::Status(Status::Io)));
    transport.close().expect("close");
}
