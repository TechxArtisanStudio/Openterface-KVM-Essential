//! Integration tests for `UsbModeController` against the in-process mock HID
//! and serial backends: CH32V208 serial `0x17` routing, MS21xx SPDIFOUT
//! register switching (with firmware-dependent bit layout), legacy CH9329
//! DTR pulse handling and Core capability validation.

use std::sync::{Arc, Mutex};

use openterface_kvm_essential_core::mock::{MockHidBackend, MockSerialBackend};
use openterface_kvm_essential_core::{
    capability, interface, protocol_flags, register_backends, BackendRegistration, DeviceInfo,
    Status, UsbMode, VideoChipKind,
};
use openterface_kvm_essential_kvm::chip::ChipSession;
use openterface_kvm_essential_kvm::serial::SerialSession;
use openterface_kvm_essential_kvm::usb_mode::{
    DtrPulse, UsbModeChange, UsbModeController, UsbModeError, UsbModeRoute, LEGACY_DTR_PULSE_MS,
};

static REGISTRY_LOCK: Mutex<()> = Mutex::new(());

fn lock_registry() -> std::sync::MutexGuard<'static, ()> {
    REGISTRY_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn register(hid: &MockHidBackend, serial: &MockSerialBackend) -> BackendRegistration {
    register_backends(hid.clone(), serial.clone()).expect("register backends")
}

fn seed_registers(hid: &MockHidBackend, entries: &[(u16, u8)]) {
    let state = hid.state();
    let mut state = state.lock().unwrap();
    for &(address, value) in entries {
        state.registers.insert(address, value);
    }
}

fn drain_reports(hid: &MockHidBackend) -> Vec<Vec<u8>> {
    let state = hid.state();
    let mut state = state.lock().unwrap();
    std::mem::take(&mut state.sent_reports)
}

fn kvm_go_serial_device() -> DeviceInfo {
    let mut device = DeviceInfo::new();
    device
        .set_vendor_product(0x1A86, 0xFE0C)
        .set_interface_flags(interface::SERIAL)
        .set_protocol_flags(protocol_flags::CH32V208 | protocol_flags::MS21XX_REGISTER)
        .set_capabilities(u64::from(capability::USB_ROLE_SWITCH))
        .set_serial_path("mock://serial")
        .set_profile_id("kvm-go")
        .set_default_baudrate(9600);
    device
}

fn kvm_go_gen3_device() -> DeviceInfo {
    let mut device = DeviceInfo::new();
    device
        .set_vendor_product(0x1A86, 0xFE0C)
        .set_chip_hint(VideoChipKind::Ms2130s)
        .set_interface_flags(interface::HID | interface::SERIAL)
        .set_protocol_flags(protocol_flags::CH32V208 | protocol_flags::MS21XX_REGISTER)
        .set_capabilities(
            u64::from(capability::USB_ROLE_SWITCH) | u64::from(capability::INPUT_KEYBOARD),
        )
        .set_hid_path("mock://hid/345f/2132")
        .set_profile_id("kvm-go-gen3")
        .set_default_baudrate(9600);
    device
}

fn ms2109_device(protocol: u32, serial_path: Option<&str>) -> DeviceInfo {
    let mut device = DeviceInfo::new();
    device
        .set_vendor_product(0x1A86, 0x7523)
        .set_chip_hint(VideoChipKind::Ms2109)
        .set_interface_flags(interface::HID | interface::SERIAL)
        .set_protocol_flags(protocol)
        .set_capabilities(u64::from(capability::USB_ROLE_SWITCH))
        .set_hid_path("mock://hid/mini-kvm")
        .set_profile_id("mini-kvm");
    if let Some(path) = serial_path {
        device.set_serial_path(path);
    }
    device
}

#[test]
fn ch32v208_serial_route_switches_via_serial_0x17() {
    let _guard = lock_registry();
    let hid = MockHidBackend::new();
    let serial = MockSerialBackend::new();
    serial.state().lock().unwrap().device_baudrate = Some(115200);
    let _registration = register(&hid, &serial);

    let device = kvm_go_serial_device();
    let mut serial_session = SerialSession::open(&device).expect("open serial session");
    assert_eq!(serial_session.baudrate(), 115200);

    {
        let mut controller = UsbModeController::bind(
            &device,
            None,
            serial_session.transport(),
            Some("mock://serial"),
            None,
        )
        .expect("bind usb mode controller");
        assert_eq!(controller.route(), UsbModeRoute::SerialCommand);
        assert_eq!(controller.dtr_hold_ms(), LEGACY_DTR_PULSE_MS);

        assert_eq!(controller.get().expect("query host"), UsbMode::Host);
        let change = controller.set(UsbMode::Target).expect("switch target");
        assert_eq!(
            change,
            UsbModeChange {
                mode: UsbMode::Target,
                route: UsbModeRoute::SerialCommand,
                dtr_pulsed: None,
            }
        );
        assert_eq!(controller.get().expect("query target"), UsbMode::Target);
        assert_eq!(controller.last_mode(), UsbMode::Target);
        assert_eq!(serial.state().lock().unwrap().usb_mode, UsbMode::Target);

        let switch_requests: Vec<u8> = serial
            .state()
            .lock()
            .unwrap()
            .writes
            .iter()
            .filter(|write| {
                write.len() == 11 && write[0] == 0x57 && write[1] == 0xAB && write[3] == 0x17
            })
            .map(|write| write[9])
            .collect();
        assert_eq!(switch_requests, vec![0x03, 0x01, 0x03]);

        // Invalid modes are rejected before touching the transport.
        let writes_before = serial.state().lock().unwrap().writes.len();
        assert_eq!(
            controller.set(UsbMode::Unknown),
            Err(UsbModeError::InvalidMode("unknown".to_string()))
        );
        assert_eq!(serial.state().lock().unwrap().writes.len(), writes_before);

        // Transport failures map to Core status errors; `get` falls back to
        // the endpoint cache while `set` propagates the failure.
        serial.state().lock().unwrap().disconnected = true;
        assert_eq!(
            controller.set(UsbMode::Host),
            Err(UsbModeError::Status(Status::Io))
        );
        assert_eq!(
            controller.get().expect("cached mode fallback"),
            UsbMode::Target
        );
        serial.state().lock().unwrap().disconnected = false;
    }

    serial_session.close().expect("close serial session");
}

#[test]
fn kvm_go_gen3_switches_spdifout_register_bit() {
    let _guard = lock_registry();
    let hid = MockHidBackend::new();
    seed_registers(
        &hid,
        &[
            (0x1FDC, 25),
            (0x1FDD, 5),
            (0x1FDE, 22),
            (0x1FDF, 10),
            (0xDF01, 0x22),
        ],
    );
    let _registration = register(&hid, &MockSerialBackend::new());

    let device = kvm_go_gen3_device();
    let chip = ChipSession::open(&device).expect("open chip session");
    assert_eq!(chip.chip(), VideoChipKind::Ms2130s);
    assert_eq!(chip.usb_switch_bit(), 0x01);
    drain_reports(&hid);

    let mut controller =
        UsbModeController::bind(&device, Some(&chip), None, None, None).expect("bind controller");
    assert_eq!(controller.route(), UsbModeRoute::ChipRegister);
    assert_eq!(controller.get().expect("query host"), UsbMode::Host);

    let change = controller.set(UsbMode::Target).expect("switch target");
    assert_eq!(
        change,
        UsbModeChange {
            mode: UsbMode::Target,
            route: UsbModeRoute::ChipRegister,
            dtr_pulsed: None,
        }
    );
    assert_eq!(
        hid.state().lock().unwrap().registers.get(&0xDF01),
        Some(&0x23)
    );
    let reports = drain_reports(&hid);
    assert!(reports
        .iter()
        .any(|report| { report.as_slice() == [0x01, 0xB6, 0xDF, 0x01, 0x23, 0, 0, 0, 0, 0, 0] }));
    assert_eq!(controller.get().expect("query target"), UsbMode::Target);

    controller.set(UsbMode::Host).expect("switch host");
    assert_eq!(
        hid.state().lock().unwrap().registers.get(&0xDF01),
        Some(&0x22)
    );
    assert_eq!(controller.get().expect("query host"), UsbMode::Host);
}

#[test]
fn legacy_firmware_uses_bit_0x10_for_spdifout_switch() {
    let _guard = lock_registry();
    let hid = MockHidBackend::new();
    seed_registers(
        &hid,
        &[
            (0xCBDC, 23),
            (0xCBDD, 8),
            (0xCBDE, 13),
            (0xCBDF, 9),
            (0xDF01, 0x21),
        ],
    );
    let _registration = register(&hid, &MockSerialBackend::new());

    let device = ms2109_device(
        protocol_flags::MS21XX_REGISTER | protocol_flags::CH9329,
        None,
    );
    let chip = ChipSession::open(&device).expect("open chip session");
    assert_eq!(chip.chip(), VideoChipKind::Ms2109);
    assert_eq!(chip.usb_switch_bit(), 0x10);

    let mut controller =
        UsbModeController::bind(&device, Some(&chip), None, None, None).expect("bind controller");
    assert_eq!(controller.route(), UsbModeRoute::ChipRegister);
    assert_eq!(controller.get().expect("query host"), UsbMode::Host);

    controller.set(UsbMode::Target).expect("switch target");
    assert_eq!(
        hid.state().lock().unwrap().registers.get(&0xDF01),
        Some(&0x31)
    );
    assert_eq!(controller.get().expect("query target"), UsbMode::Target);

    controller.set(UsbMode::Host).expect("switch host");
    assert_eq!(
        hid.state().lock().unwrap().registers.get(&0xDF01),
        Some(&0x21)
    );
    assert_eq!(controller.get().expect("query host"), UsbMode::Host);
}

#[test]
fn ch9329_route_pulses_dtr_after_register_write() {
    let _guard = lock_registry();
    let hid = MockHidBackend::new();
    seed_registers(
        &hid,
        &[
            (0xCBDC, 25),
            (0xCBDD, 5),
            (0xCBDE, 22),
            (0xCBDF, 10),
            (0xDF01, 0x00),
        ],
    );
    let _registration = register(&hid, &MockSerialBackend::new());

    let device = ms2109_device(
        protocol_flags::CH9329 | protocol_flags::MS21XX_REGISTER,
        Some("/dev/cu.mock-ch9329"),
    );
    let chip = ChipSession::open(&device).expect("open chip session");

    let pulses: Arc<Mutex<Vec<(String, u64)>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&pulses);
    let hook: Arc<dyn DtrPulse> = Arc::new(move |path: &str, hold_ms: u64| {
        sink.lock().unwrap().push((path.to_string(), hold_ms));
        true
    });
    let mut controller = UsbModeController::bind(
        &device,
        Some(&chip),
        None,
        Some("/dev/cu.mock-ch9329"),
        Some(hook),
    )
    .expect("bind controller");
    assert_eq!(controller.route(), UsbModeRoute::ChipRegisterWithDtrPulse);
    assert_eq!(controller.dtr_hold_ms(), LEGACY_DTR_PULSE_MS);

    let change = controller.set(UsbMode::Target).expect("switch target");
    assert_eq!(
        change,
        UsbModeChange {
            mode: UsbMode::Target,
            route: UsbModeRoute::ChipRegisterWithDtrPulse,
            dtr_pulsed: Some(true),
        }
    );
    assert_eq!(
        hid.state().lock().unwrap().registers.get(&0xDF01),
        Some(&0x01)
    );
    assert_eq!(
        pulses.lock().unwrap().as_slice(),
        &[("/dev/cu.mock-ch9329".to_string(), 500)]
    );
    drop(controller);

    // Hold-time override and pulse failure are reported without hiding the
    // register switch result.
    let failing: Arc<dyn DtrPulse> = Arc::new(|_path: &str, _hold_ms: u64| false);
    let mut controller = UsbModeController::bind(
        &device,
        Some(&chip),
        None,
        Some("/dev/cu.mock-ch9329"),
        Some(failing),
    )
    .expect("bind controller")
    .with_dtr_hold_ms(42);
    assert_eq!(controller.dtr_hold_ms(), 42);
    let change = controller.set(UsbMode::Host).expect("switch host");
    assert_eq!(change.mode, UsbMode::Host);
    assert_eq!(change.dtr_pulsed, Some(false));
    assert_eq!(
        hid.state().lock().unwrap().registers.get(&0xDF01),
        Some(&0x00)
    );
}

#[test]
fn usb_role_switch_capability_is_validated_by_core() {
    let _guard = lock_registry();
    let hid = MockHidBackend::new();
    seed_registers(
        &hid,
        &[
            (0x1FDC, 25),
            (0x1FDD, 5),
            (0x1FDE, 22),
            (0x1FDF, 10),
            (0xDF01, 0x22),
        ],
    );
    let _registration = register(&hid, &MockSerialBackend::new());

    let mut device = kvm_go_gen3_device();
    device.set_capabilities(u64::from(capability::INPUT_KEYBOARD));
    let chip = ChipSession::open(&device).expect("open chip session");
    let mut controller =
        UsbModeController::bind(&device, Some(&chip), None, None, None).expect("bind controller");
    assert_eq!(controller.route(), UsbModeRoute::ChipRegister);
    assert_eq!(
        controller.get(),
        Err(UsbModeError::Status(Status::NotSupported))
    );
    assert_eq!(
        controller.set(UsbMode::Target),
        Err(UsbModeError::Status(Status::NotSupported))
    );
    assert_eq!(
        hid.state().lock().unwrap().registers.get(&0xDF01),
        Some(&0x22)
    );
}

#[test]
fn ms2109s_without_spdifout_reports_not_supported() {
    let _guard = lock_registry();
    let hid = MockHidBackend::new();
    seed_registers(
        &hid,
        &[(0xCBDC, 25), (0xCBDD, 5), (0xCBDE, 22), (0xCBDF, 10)],
    );
    let _registration = register(&hid, &MockSerialBackend::new());

    let mut device = DeviceInfo::new();
    device
        .set_vendor_product(0x345F, 0x2109)
        .set_chip_hint(VideoChipKind::Ms2109s)
        .set_interface_flags(interface::HID)
        .set_protocol_flags(protocol_flags::MS21XX_REGISTER)
        .set_capabilities(u64::from(capability::USB_ROLE_SWITCH))
        .set_hid_path("mock://hid/345f/2109")
        .set_profile_id("kvm-go-v3");
    let chip = ChipSession::open(&device).expect("open chip session");
    assert_eq!(chip.chip(), VideoChipKind::Ms2109s);
    assert_eq!(chip.registers().spdifout(), 0);

    let mut controller =
        UsbModeController::bind(&device, Some(&chip), None, None, None).expect("bind controller");
    assert_eq!(
        controller.get(),
        Err(UsbModeError::Status(Status::NotSupported))
    );
    assert_eq!(
        controller.set(UsbMode::Target),
        Err(UsbModeError::Status(Status::NotSupported))
    );
}

#[test]
fn bind_rejects_devices_without_a_supported_route() {
    let mut device = DeviceInfo::new();
    device.set_protocol_flags(protocol_flags::CH9329);
    assert_eq!(
        UsbModeController::bind(&device, None, None, None, None).err(),
        Some(UsbModeError::Unsupported)
    );
}
