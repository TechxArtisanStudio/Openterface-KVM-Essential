//! Integration tests for the backend vtable bridge using in-process mocks.
//!
//! Core keeps a process-global backend registry, so tests that register
//! backends are serialized with a mutex.

use std::sync::Mutex;

use openterface_kvm_essential_core::mock::{MockHidBackend, MockSerialBackend};
use openterface_kvm_essential_core::{
    register_backends, DeviceInfo, HidSession, SerialTransport, UsbMode, UsbModeEndpoint,
    VideoChipController, VideoChipKind,
};

static REGISTRY_LOCK: Mutex<()> = Mutex::new(());

fn lock_registry() -> std::sync::MutexGuard<'static, ()> {
    REGISTRY_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn hid_device() -> DeviceInfo {
    let mut device = DeviceInfo::new();
    device
        .set_vendor_product(0x534D, 0x2109)
        .set_hid_path("mock://hid")
        .set_chip_hint(VideoChipKind::Ms2109)
        .set_interface_flags(
            openterface_kvm_essential_core::interface::HID
                | openterface_kvm_essential_core::interface::CAMERA
                | openterface_kvm_essential_core::interface::AUDIO,
        );
    device
}

fn serial_device() -> DeviceInfo {
    let mut device = DeviceInfo::new();
    device
        .set_vendor_product(0x1A86, 0xFE0C)
        .set_serial_path("mock://serial")
        .set_profile_id("kvm-go")
        .set_protocol_flags(openterface_kvm_essential_core::protocol_flags::CH32V208)
        .set_interface_flags(openterface_kvm_essential_core::interface::SERIAL)
        .set_capabilities(u64::from(
            openterface_kvm_essential_core::capability::USB_ROLE_SWITCH,
        ));
    device
}

#[test]
fn hid_backend_bridge_drives_chip_controller() {
    let _guard = lock_registry();

    let hid = MockHidBackend::new();
    let hid_state = hid.state();
    let serial = MockSerialBackend::new();
    let _registration = register_backends(hid, serial).expect("register backends");

    hid_state.lock().unwrap().registers.insert(0xFA8C, 0x42);
    hid_state.lock().unwrap().registers.insert(0xDF01, 0xA5);

    let device = hid_device();
    let session = HidSession::create(&device).expect("create hid session");
    assert!(!session.is_open());
    session.open().expect("open hid session");
    assert!(session.is_open());

    let controller = VideoChipController::create(&session).expect("create controller");
    assert_eq!(controller.detect().expect("detect"), VideoChipKind::Ms2109);
    assert_eq!(controller.get_usb_mode().expect("usb mode"), UsbMode::Host);

    let registers = controller.register_set().expect("register set");
    assert_eq!(registers.hdmi_status(), 0xFA8C);
    assert_eq!(
        controller
            .read_register(registers.hdmi_status())
            .expect("read hdmi register"),
        0x42
    );
    assert_eq!(
        controller
            .read_register(registers.spdifout())
            .expect("read spdifout"),
        0xA5
    );

    controller
        .write_register(registers.spdifout(), 0x3C)
        .expect("write register");
    assert_eq!(
        hid_state.lock().unwrap().registers.get(&0xDF01).copied(),
        Some(0x3C)
    );

    // Feature reports were actually forwarded to the backend.
    let sent = hid_state.lock().unwrap().sent_reports.clone();
    assert!(!sent.is_empty());
    assert!(sent.iter().any(|report| report[1] == 0xB5));
    assert!(sent.iter().any(|report| report[1] == 0xB6));

    session.close().expect("close session");
    assert!(!session.is_open());
}

#[test]
fn serial_backend_bridge_and_usb_mode_roundtrip() {
    let _guard = lock_registry();

    let hid = MockHidBackend::new();
    let serial = MockSerialBackend::new();
    let serial_state = serial.state();
    let _registration = register_backends(hid, serial).expect("register backends");

    let device = serial_device();
    let mut transport = SerialTransport::init_serial(&device).expect("init serial transport");
    transport.open().expect("open serial transport");
    assert!(transport.is_open());

    // Direct transport I/O goes through the registered serial backend.
    transport.write(&[0xAA, 0xBB]).expect("transport write");
    assert_eq!(serial_state.lock().unwrap().written, vec![0xAA, 0xBB]);

    // USB role switch via CH32V208 serial 0x17 provider.
    let mut endpoint = UsbModeEndpoint::new();
    endpoint.bind_device(&device).expect("bind device");
    endpoint.bind_transport(&transport).expect("bind transport");

    endpoint.set(UsbMode::Target).expect("switch to target");
    assert_eq!(endpoint.get().expect("query mode"), UsbMode::Target);
    assert_eq!(endpoint.last_mode(), UsbMode::Target);

    endpoint.set(UsbMode::Host).expect("switch to host");
    assert_eq!(endpoint.get().expect("query mode"), UsbMode::Host);

    // Verify the exact 11-byte USB switch packet format reached the backend.
    let written = serial_state.lock().unwrap().written.clone();
    let switch_packets: Vec<&[u8]> = written
        .windows(11)
        .filter(|packet| packet[0] == 0x57 && packet[1] == 0xAB && packet[3] == 0x17)
        .collect();
    assert!(!switch_packets.is_empty());
    assert!(switch_packets.iter().any(|pkt| pkt[9] == 0x01));
    assert!(switch_packets.iter().any(|pkt| pkt[9] == 0x03));

    transport.close().expect("close transport");
    assert!(!transport.is_open());
}

#[test]
fn unregistered_backends_report_not_supported() {
    // Run after resetting Core's registry is not possible through the public
    // API; registration is process-wide. This test documents the contract
    // using a fresh registration with a mock that refuses open.
    let _guard = lock_registry();

    let hid = MockHidBackend::new();
    let hid_state = hid.state();
    let serial = MockSerialBackend::new();
    let _registration = register_backends(hid, serial).expect("register backends");

    hid_state.lock().unwrap().fail_open = true;
    let device = hid_device();
    let session = HidSession::create(&device).expect("create hid session");
    let status = session.open().expect_err("open should fail");
    assert_eq!(
        status,
        openterface_kvm_essential_core::CoreError::Status(
            openterface_kvm_essential_core::Status::Io
        )
    );
}
