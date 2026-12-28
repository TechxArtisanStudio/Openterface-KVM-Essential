//! Integration tests for `SerialSession` against the in-process mock serial
//! backend: chip/baudrate probing, command reply parsing, USB role switching,
//! error mapping and packet forwarding.

use std::sync::Mutex;

use openterface_kvm_essential_core::mock::{MockHidBackend, MockSerialBackend};
use openterface_kvm_essential_core::{
    register_backends, DeviceInfo, SerialChipKind, Status, UsbMode,
};
use openterface_kvm_essential_kvm::serial::{
    build_set_para_cfg, ChipInfo, SerialError, SerialSession, CH9329_BAUDRATE_HIGH,
    CH9329_BAUDRATE_LOW, CH9329_PREFERRED_BAUDRATE,
};
use openterface_kvm_essential_kvm::serial::{CMD_GET_INFO, CMD_RESET};

static REGISTRY_LOCK: Mutex<()> = Mutex::new(());

fn lock_registry() -> std::sync::MutexGuard<'static, ()> {
    REGISTRY_LOCK.lock().unwrap_or_else(|e| e.into_inner())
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

fn ch9329_frame(cmd: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = vec![0x57, 0xAB, 0x00, cmd, payload.len() as u8];
    frame.extend_from_slice(payload);
    let sum = frame.iter().fold(0u8, |acc, &byte| acc.wrapping_add(byte));
    frame.push(sum);
    frame
}

#[test]
fn ch9329_session_probes_alternate_baudrate_and_switches() {
    let _guard = lock_registry();

    let serial = MockSerialBackend::new();
    let state = serial.state();
    {
        let mut state = state.lock().unwrap();
        // Device actually runs at 115200 while the device hint says 9600.
        state.device_baudrate = Some(115200);
        state.target_connected = true;
        state.indicators = 0x02;
    }
    let _registration =
        register_backends(MockHidBackend::new(), serial.clone()).expect("register backends");

    let device = serial_device(0x1A86, 0x7523, 9600);
    let mut session = SerialSession::open(&device).expect("open at alternate baudrate");
    assert_eq!(session.chip(), SerialChipKind::Ch9329);
    assert_eq!(session.baudrate(), 115200);
    assert_eq!(
        session.info(),
        Some(ChipInfo {
            version: 0x01,
            target_connected: true,
            indicators: 0x02,
            firmware_version: 0,
            capabilities: 0,
        })
    );

    // Legacy CH9329 does not support the CH32V208 serial `0x17` switch; the
    // call must fail without writing a frame that would desync the parser.
    assert_eq!(
        session.usb_mode(),
        Err(SerialError::Unsupported(
            "serial USB switch requires CH32V208".into()
        ))
    );

    // Command-based baudrate switch down to 9600, then back up to 115200.
    session
        .set_baudrate(CH9329_BAUDRATE_LOW)
        .expect("switch to 9600");
    assert_eq!(session.baudrate(), 9600);
    let config = session.query_para_config().expect("config after switch");
    assert_eq!(config.baudrate, 9600);
    assert_eq!(state.lock().unwrap().device_baudrate, Some(9600));
    session
        .set_baudrate(CH9329_PREFERRED_BAUDRATE)
        .expect("switch back to 115200");
    assert_eq!(session.baudrate(), CH9329_BAUDRATE_HIGH);
    assert_eq!(state.lock().unwrap().device_baudrate, Some(115200));

    // Verify the exact frames reached the backend.
    let writes = state.lock().unwrap().writes.clone();
    let set_cfg = build_set_para_cfg(9600, 0x02).expect("set config frame");
    assert!(writes.iter().any(|write| write == &set_cfg));
    assert!(writes.iter().any(|write| write == &CMD_RESET.to_vec()));
    let switch_requests: Vec<u8> = writes
        .iter()
        .filter(|write| {
            write.len() == 11 && write[0] == 0x57 && write[1] == 0xAB && write[3] == 0x17
        })
        .map(|write| write[9])
        .collect();
    assert!(switch_requests.is_empty());

    session.close().expect("close");
    assert!(!session.is_open());
}

#[test]
fn ch32v208_session_uses_fixed_baudrate_switches_usb_and_sends_packets() {
    let _guard = lock_registry();

    let serial = MockSerialBackend::new();
    let state = serial.state();
    state.lock().unwrap().device_baudrate = Some(115200);
    let _registration =
        register_backends(MockHidBackend::new(), serial.clone()).expect("register backends");

    // The profile hint (9600) is overridden by the fixed CH32V208 rate.
    let device = serial_device(0x1A86, 0xFE0C, 9600);
    let mut session = SerialSession::open(&device).expect("open ch32v208");
    assert_eq!(session.chip(), SerialChipKind::Ch32v208);
    assert_eq!(session.baudrate(), 115200);

    assert_eq!(session.usb_mode().expect("query host"), UsbMode::Host);
    assert_eq!(
        session
            .set_usb_mode(UsbMode::Target)
            .expect("switch target"),
        UsbMode::Target
    );
    assert_eq!(session.usb_mode().expect("query target"), UsbMode::Target);

    assert_eq!(
        session.set_baudrate(9600),
        Err(SerialError::Unsupported(
            "CH32V208 baudrate is fixed at 115200".into()
        ))
    );
    assert_eq!(session.set_baudrate(115200), Ok(()));

    // Keyboard packet goes out verbatim with a single checksum.
    let mut keyboard = openterface_kvm_essential_input::KeyboardState::new();
    keyboard.press_usage(0x04);
    let expected = keyboard.packet(0x01).expect("keyboard packet");
    session
        .send_keyboard_state(&keyboard, 0x01)
        .expect("send keyboard");
    {
        let state = state.lock().unwrap();
        assert_eq!(state.writes.last(), Some(&expected.to_vec()));
    }

    // A corrupted packet is rejected before anything is written.
    let writes_before = state.lock().unwrap().writes.len();
    let mut bad = expected;
    bad[13] ^= 0xFF;
    assert!(matches!(
        session.send_packet(&bad),
        Err(SerialError::Protocol(_))
    ));
    assert_eq!(state.lock().unwrap().writes.len(), writes_before);

    session.close().expect("close");
}

#[test]
fn session_maps_open_errors_and_reports_disconnect() {
    let _guard = lock_registry();

    let serial = MockSerialBackend::new();
    let state = serial.state();
    let _registration =
        register_backends(MockHidBackend::new(), serial.clone()).expect("register backends");

    let ch9329 = serial_device(0x1A86, 0x7523, 9600);
    state.lock().unwrap().open_status = Some(Status::Busy);
    assert_eq!(
        SerialSession::open(&ch9329).unwrap_err(),
        SerialError::AccessDenied
    );
    state.lock().unwrap().open_status = Some(Status::NotFound);
    assert_eq!(
        SerialSession::open(&ch9329).unwrap_err(),
        SerialError::NotFound
    );

    let ch32 = serial_device(0x1A86, 0xFE0C, 9600);
    state.lock().unwrap().open_status = Some(Status::Busy);
    assert_eq!(
        SerialSession::open(&ch32).unwrap_err(),
        SerialError::AccessDenied
    );

    state.lock().unwrap().open_status = None;
    let device = serial_device(0x1A86, 0xFE0C, 9600);
    let mut session = SerialSession::open(&device).expect("open after clearing errors");
    state.lock().unwrap().disconnected = true;
    assert!(matches!(session.usb_mode(), Err(SerialError::Io(_))));

    session.close().expect("close");
    assert!(!session.is_open());
    assert_eq!(session.usb_mode(), Err(SerialError::NotOpen));
}

#[test]
fn session_get_info_skips_garbage_and_corrupt_frames() {
    let _guard = lock_registry();

    let serial = MockSerialBackend::new();
    let state = serial.state();
    state.lock().unwrap().device_baudrate = Some(115200);
    let _registration =
        register_backends(MockHidBackend::new(), serial.clone()).expect("register backends");

    let device = serial_device(0x1A86, 0xFE0C, 9600);
    let mut session = SerialSession::open(&device).expect("open ch32v208");

    let good = ch9329_frame(0x81, &[0x30, 0x01, 0x07, 0, 0, 0, 0, 0]);
    let mut corrupt = ch9329_frame(0x81, &[0x30, 0x00, 0x00, 0, 0, 0, 0, 0]);
    let last = corrupt.len() - 1;
    corrupt[last] ^= 0xFF;
    {
        let mut state = state.lock().unwrap();
        state
            .pending_response
            .extend_from_slice(&[0x00, 0xFF, 0x57]);
        state.pending_response.extend_from_slice(&corrupt);
        state.pending_response.extend_from_slice(&good);
    }

    let info = session.get_info().expect("get info past noise");
    assert_eq!(
        info,
        ChipInfo {
            version: 0x30,
            target_connected: true,
            indicators: 0x07,
            firmware_version: 0,
            capabilities: 0,
        }
    );
    session.close().expect("close");
}

#[test]
fn get_info_reports_firmware_version_and_mouse_extension_capability() {
    let _guard = lock_registry();

    let serial = MockSerialBackend::new();
    let state = serial.state();
    {
        let mut state = state.lock().unwrap();
        state.device_baudrate = Some(115200);
        state.info_version = 0x03;
        state.firmware_version = 0x06;
        state.capabilities = 0x01;
        state.target_connected = true;
        state.indicators = 0x03;
    }
    let _registration =
        register_backends(MockHidBackend::new(), serial.clone()).expect("register backends");

    let device = serial_device(0x1A86, 0xFE0C, 9600);
    let mut session = SerialSession::open(&device).expect("open ch32v208");
    let info = session.info().expect("info");
    assert_eq!(info.version, 0x03);
    assert_eq!(info.firmware_version, 0x06);
    assert_eq!(info.capabilities, 0x01);
    assert!(info.has_mouse_ext());

    // A legacy firmware entry (capability byte 0) does not enable the extension.
    let legacy = ChipInfo {
        version: 0x01,
        target_connected: true,
        indicators: 0,
        firmware_version: 0,
        capabilities: 0,
    };
    assert!(!legacy.has_mouse_ext());
    session.close().expect("close");
}

#[test]
fn session_replays_boot_info_and_get_para_cfg_frames() {
    let _guard = lock_registry();

    let serial = MockSerialBackend::new();
    let state = serial.state();
    state.lock().unwrap().device_baudrate = Some(115200);
    let _registration =
        register_backends(MockHidBackend::new(), serial.clone()).expect("register backends");

    let device = serial_device(0x1A86, 0x7523, 115200);
    let mut session = SerialSession::open(&device).expect("open ch9329");

    // Queue a boot GET_INFO frame before the next command replies.
    let boot = [
        0x57, 0xAB, 0x00, 0x81, 0x08, 0x01, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00, 0x00, 0x92,
    ];
    {
        let mut state = state.lock().unwrap();
        state.pending_response.extend_from_slice(&boot);
    }
    let config = session.query_para_config().expect("config reply");
    assert_eq!(config.baudrate, 115200);
    assert_eq!(session.get_info().expect("info").version, 0x01);

    // Verify the GET_INFO request bytes reached the backend.
    let writes = state.lock().unwrap().writes.clone();
    assert!(writes.iter().any(|write| write == &CMD_GET_INFO.to_vec()));

    session.close().expect("close");
}

#[test]
fn ch9329_open_auto_switches_9600_to_115200_and_normalizes_mode() {
    let _guard = lock_registry();

    let serial = MockSerialBackend::new();
    let state = serial.state();
    {
        let mut state = state.lock().unwrap();
        state.device_baudrate = Some(CH9329_BAUDRATE_LOW);
        state.config_mode = 0x82;
        state.target_connected = true;
    }
    let _registration =
        register_backends(MockHidBackend::new(), serial.clone()).expect("register backends");

    let device = serial_device(0x1A86, 0x7523, CH9329_BAUDRATE_LOW);
    let mut session = SerialSession::open(&device).expect("open upgraded ch9329");
    assert_eq!(session.baudrate(), CH9329_PREFERRED_BAUDRATE);
    assert_eq!(session.baudrate(), CH9329_BAUDRATE_HIGH);
    assert!(session.is_open());
    assert!(session.info().expect("info").target_connected);

    let config = session.query_para_config().expect("config after upgrade");
    assert_eq!(config.baudrate, CH9329_BAUDRATE_HIGH);
    assert_eq!(config.mode & 0x7F, 0x02);
    {
        let state = state.lock().unwrap();
        assert_eq!(state.device_baudrate, Some(CH9329_BAUDRATE_HIGH));
        assert_eq!(state.config_mode, 0x02);
        assert!(state
            .writes
            .iter()
            .any(|write| write == &build_set_para_cfg(115200, 0x02).unwrap()));
        assert!(state
            .writes
            .iter()
            .any(|write| write == &CMD_RESET.to_vec()));
    }

    session.close().expect("close");
}

#[test]
fn ch9329_open_respects_explicit_9600_preference_and_normalizes_mode() {
    let _guard = lock_registry();

    let serial = MockSerialBackend::new();
    let state = serial.state();
    {
        let mut state = state.lock().unwrap();
        state.device_baudrate = Some(115200);
        state.config_mode = 0x82;
        state.target_connected = true;
    }
    let _registration =
        register_backends(MockHidBackend::new(), serial.clone()).expect("register backends");

    let device = serial_device(0x1A86, 0x7523, 115200);
    let mut session = SerialSession::open_with_ch9329_preference(&device, CH9329_BAUDRATE_LOW)
        .expect("open ch9329 at requested 9600");
    assert_eq!(session.baudrate(), CH9329_BAUDRATE_LOW);
    assert!(session.is_open());
    let config = session
        .query_para_config()
        .expect("config after preference");
    assert_eq!(config.baudrate, CH9329_BAUDRATE_LOW);
    assert_eq!(config.mode & 0x7F, 0x02);
    {
        let state = state.lock().unwrap();
        assert_eq!(state.device_baudrate, Some(CH9329_BAUDRATE_LOW));
        assert_eq!(state.config_mode, 0x02);
        assert!(state
            .writes
            .iter()
            .any(|write| write == &build_set_para_cfg(9600, 0x02).unwrap()));
    }

    session.close().expect("close");
}

#[test]
fn ch9329_open_keeps_working_rate_when_reconfiguration_is_rejected() {
    let _guard = lock_registry();

    let serial = MockSerialBackend::new();
    let state = serial.state();
    {
        let mut state = state.lock().unwrap();
        state.device_baudrate = Some(CH9329_BAUDRATE_LOW);
        state.set_para_status = 0xE6; // execution error
    }
    let _registration =
        register_backends(MockHidBackend::new(), serial.clone()).expect("register backends");

    let device = serial_device(0x1A86, 0x7523, CH9329_BAUDRATE_LOW);
    let session = SerialSession::open(&device).expect("fallback open at 9600");
    assert_eq!(session.baudrate(), CH9329_BAUDRATE_LOW);
    assert!(session.is_open());
    assert_eq!(
        state.lock().unwrap().device_baudrate,
        Some(CH9329_BAUDRATE_LOW)
    );
}

#[test]
fn ch32v208_usb_switch_skips_input_ack_frames() {
    let _guard = lock_registry();

    let serial = MockSerialBackend::new();
    let state = serial.state();
    state.lock().unwrap().device_baudrate = Some(115200);
    let _registration =
        register_backends(MockHidBackend::new(), serial.clone()).expect("register backends");

    let device = serial_device(0x1A86, 0xFE0C, 9600);
    let mut session = SerialSession::open(&device).expect("open ch32v208");

    // Keyboard/mouse reports are acknowledged by the device; those ACK frames
    // sit in front of the 0x97 USB-switch reply and must be skipped.
    let keyboard = openterface_kvm_essential_core::input::build_keyboard(0, &[], 0).unwrap();
    let mouse = openterface_kvm_essential_core::input::build_mouse_abs(0, 2048, 2048, 0).unwrap();
    session.send_packet(&keyboard).unwrap();
    session.send_packet(&mouse).unwrap();
    assert_eq!(session.usb_mode().expect("query after ACKs"), UsbMode::Host);

    session.send_packet(&keyboard).unwrap();
    assert_eq!(
        session
            .set_usb_mode(UsbMode::Target)
            .expect("switch after ACK"),
        UsbMode::Target
    );
    session.send_packet(&mouse).unwrap();
    assert_eq!(
        session.usb_mode().expect("query target after ACK"),
        UsbMode::Target
    );
    session.close().expect("close");
}

#[test]
fn ch9329_reset_recovers_unresponsive_chip() {
    let _guard = lock_registry();

    let serial = MockSerialBackend::new();
    let state = serial.state();
    {
        let mut state = state.lock().unwrap();
        state.device_baudrate = Some(CH9329_BAUDRATE_HIGH);
        state.target_connected = true;
    }
    let _registration =
        register_backends(MockHidBackend::new(), serial.clone()).expect("register backends");

    let device = serial_device(0x1A86, 0x7523, CH9329_BAUDRATE_HIGH);
    let mut session = SerialSession::open(&device).expect("open ch9329");
    assert_eq!(session.chip(), SerialChipKind::Ch9329);

    // Simulate a wedged CH9329: commands except CMD_RESET are ignored.
    {
        let mut state = state.lock().unwrap();
        state.pending_response.clear();
        state.unresponsive = true;
    }
    assert!(matches!(session.get_info(), Err(SerialError::Timeout)));
    let writes_before = state.lock().unwrap().writes.len();

    session.reset().expect("CMD_RESET recovers the chip");
    {
        let state = state.lock().unwrap();
        assert!(!state.unresponsive);
        assert!(state.writes[writes_before..]
            .iter()
            .any(|write| write == &CMD_RESET.to_vec()));
    }
    assert!(session.is_open());
    assert!(session.info().is_some(), "reset refreshes GET_INFO state");
    let info = session.get_info().expect("chip answers after reset");
    assert!(info.target_connected);

    session.close().expect("close");
    assert_eq!(session.reset(), Err(SerialError::NotOpen));
}

#[test]
fn ch9329_reset_restarts_port_when_chip_ignores_commands() {
    let _guard = lock_registry();

    let serial = MockSerialBackend::new();
    let state = serial.state();
    state.lock().unwrap().device_baudrate = Some(CH9329_BAUDRATE_HIGH);
    let _registration =
        register_backends(MockHidBackend::new(), serial.clone()).expect("register backends");

    let device = serial_device(0x1A86, 0x7523, CH9329_BAUDRATE_HIGH);
    let mut session = SerialSession::open(&device).expect("open ch9329");
    // The endpoint ignores every frame (even CMD_RESET) until it is reopened,
    // exercising Qt `restartPort` fallback in `reset()`.
    {
        let mut state = state.lock().unwrap();
        state.pending_response.clear();
        state.requires_reopen = true;
    }
    assert!(matches!(session.get_info(), Err(SerialError::Timeout)));
    let writes_before = state.lock().unwrap().writes.len();

    session.reset().expect("reopen recovers the link");
    {
        let state = state.lock().unwrap();
        assert!(!state.requires_reopen);
        assert!(state.opened);
        let writes = &state.writes[writes_before..];
        assert!(writes.iter().any(|write| write == &CMD_RESET.to_vec()));
        assert!(writes.iter().any(|write| write == &CMD_GET_INFO.to_vec()));
    }
    assert!(session.is_open());
    assert_eq!(session.baudrate(), CH9329_BAUDRATE_HIGH);
    assert!(session.info().is_some());
    let info = session.get_info().expect("chip answers after reopen");
    assert_eq!(info.version, 0x01);
    session.close().expect("close");
}

#[test]
fn reset_is_rejected_for_ch32v208_and_times_out_when_silent() {
    let _guard = lock_registry();

    let serial = MockSerialBackend::new();
    let state = serial.state();
    state.lock().unwrap().device_baudrate = Some(CH9329_BAUDRATE_HIGH);
    let _registration =
        register_backends(MockHidBackend::new(), serial.clone()).expect("register backends");

    let device = serial_device(0x1A86, 0x7523, CH9329_BAUDRATE_HIGH);
    let mut session = SerialSession::open(&device).expect("open ch9329");
    // Line-rate mismatch makes the mock ignore every frame, so the post-reset
    // GET_INFO verification exhausts its retries.
    state.lock().unwrap().device_baudrate = Some(CH9329_BAUDRATE_LOW);
    assert_eq!(session.reset(), Err(SerialError::Timeout));
    session.close().expect("close");
    drop(_registration);

    let ch32_serial = MockSerialBackend::new();
    ch32_serial.state().lock().unwrap().device_baudrate = Some(115200);
    let _registration =
        register_backends(MockHidBackend::new(), ch32_serial).expect("register backends");
    let ch32 = serial_device(0x1A86, 0xFE0C, 9600);
    let mut ch32_session = SerialSession::open(&ch32).expect("open ch32v208");
    assert!(matches!(
        ch32_session.reset(),
        Err(SerialError::Unsupported(_))
    ));
    ch32_session.close().expect("close");
}
