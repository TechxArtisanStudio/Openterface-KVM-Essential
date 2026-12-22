//! Integration tests for `ChipSession` and `InputStatusMonitor` against the
//! in-process mock HID backend.
//!
//! Covers chip detection/register maps, byte-level feature-report traffic
//! (read/write fallbacks, truncation, immediate stop on invalid arguments),
//! firmware decoding, startup GPIO0/SPDIFOUT synchronization, consecutive
//! failure degradation and video input status polling with chip
//! normalization.

use std::sync::Mutex;
use std::time::Duration;

use openterface_kvm_essential_core::mock::{MockHidBackend, MockSerialBackend};
use openterface_kvm_essential_core::{
    interface, register_backends, BackendRegistration, DeviceInfo, Status, VideoChipKind,
    VideoInputStatus,
};
use openterface_kvm_essential_kvm::chip::{
    ChipError, ChipOptions, ChipSession, FirmwareVersion, StartupState,
};
use openterface_kvm_essential_kvm::video_status::{InputStatusMonitor, VideoStatusEvent};

static REGISTRY_LOCK: Mutex<()> = Mutex::new(());

fn lock_registry() -> std::sync::MutexGuard<'static, ()> {
    REGISTRY_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

const MODERN_FIRMWARE: [u8; 4] = [25, 5, 22, 10];

fn register_hid(hid: &MockHidBackend) -> BackendRegistration {
    register_backends(hid.clone(), MockSerialBackend::new()).expect("register backends")
}

fn chip_device(chip: VideoChipKind) -> DeviceInfo {
    let (vendor_id, product_id) = match chip {
        VideoChipKind::Ms2109 => (0x534D, 0x2109),
        VideoChipKind::Ms2109s => (0x345F, 0x2109),
        VideoChipKind::Ms2130s => (0x345F, 0x2132),
        VideoChipKind::Unknown => (0x0, 0x0),
    };
    let path = format!("mock://hid/{vendor_id:04x}/{product_id:04x}");
    let mut device = DeviceInfo::new();
    device
        .set_vendor_product(vendor_id, product_id)
        .set_chip_hint(chip)
        .set_interface_flags(interface::HID)
        .set_hid_path(&path)
        .set_profile_id("mock");
    device
}

fn firmware_addresses(chip: VideoChipKind) -> [u16; 4] {
    match chip {
        VideoChipKind::Ms2130s => [0x1FDC, 0x1FDD, 0x1FDE, 0x1FDF],
        _ => [0xCBDC, 0xCBDD, 0xCBDE, 0xCBDF],
    }
}

fn seed_firmware(hid: &MockHidBackend, chip: VideoChipKind, parts: [u8; 4]) {
    let state = hid.state();
    let mut state = state.lock().unwrap();
    for (address, value) in firmware_addresses(chip).into_iter().zip(parts) {
        state.registers.insert(address, value);
    }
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

fn read_request(report_id: u8, len: usize, address: u16) -> Vec<u8> {
    let mut expected = vec![0u8; len];
    expected[0] = report_id;
    expected[1] = 0xB5;
    expected[2] = (address >> 8) as u8;
    expected[3] = address as u8;
    expected
}

fn write_request(report_id: u8, len: usize, address: u16, value: u8) -> Vec<u8> {
    let mut expected = read_request(report_id, len, address);
    expected[1] = 0xB6;
    expected[4] = value;
    expected
}

fn assert_register_map(chip: VideoChipKind, session: &ChipSession) {
    let registers = session.registers();
    let raw = registers.raw();
    match chip {
        VideoChipKind::Ms2109 => {
            assert_eq!(raw.hdmi_status, 0xFA8C);
            assert_eq!(raw.gpio0, 0xDF00);
            assert_eq!(raw.spdifout, 0xDF01);
            assert_eq!(raw.firmware_version, [0xCBDC, 0xCBDD, 0xCBDE, 0xCBDF]);
            assert_eq!(raw.width_h, 0xC6AF);
            assert_eq!(raw.width_l, 0xC6B0);
            assert_eq!(raw.height_h, 0xC6B1);
            assert_eq!(raw.height_l, 0xC6B2);
            assert_eq!(raw.fps_h, 0xC6B5);
            assert_eq!(raw.fps_l, 0xC6B6);
            assert_eq!(raw.pixel_clock_h, 0xC73C);
            assert_eq!(raw.pixel_clock_l, 0xC73D);
        }
        VideoChipKind::Ms2109s => {
            assert_eq!(raw.hdmi_status, 0xFD9C);
            assert_eq!(raw.gpio0, 0);
            assert_eq!(raw.spdifout, 0);
            assert_eq!(raw.firmware_version, [0xCBDC, 0xCBDD, 0xCBDE, 0xCBDF]);
            assert_eq!(raw.width_h, 0xC703);
            assert_eq!(raw.width_l, 0xC704);
            assert_eq!(raw.height_h, 0xC705);
            assert_eq!(raw.height_l, 0xC706);
            assert_eq!(raw.fps_h, 0xC617);
            assert_eq!(raw.fps_l, 0xC618);
            assert_eq!(raw.pixel_clock_h, 0xC8C5);
            assert_eq!(raw.pixel_clock_l, 0xC8C6);
        }
        VideoChipKind::Ms2130s => {
            assert_eq!(raw.hdmi_status, 0xFA8D);
            assert_eq!(raw.gpio0, 0xDF00);
            assert_eq!(raw.spdifout, 0xDF01);
            assert_eq!(raw.firmware_version, [0x1FDC, 0x1FDD, 0x1FDE, 0x1FDF]);
            assert_eq!(raw.width_h, 0x1CFC);
            assert_eq!(raw.width_l, 0x1CFD);
            assert_eq!(raw.height_h, 0x1CFE);
            assert_eq!(raw.height_l, 0x1CFF);
            assert_eq!(raw.fps_h, 0x1D02);
            assert_eq!(raw.fps_l, 0x1D03);
            assert_eq!(raw.pixel_clock_h, 0x1D00);
            assert_eq!(raw.pixel_clock_l, 0x1D01);
        }
        VideoChipKind::Unknown => panic!("unknown chip has no register map"),
    }
}

#[test]
fn opens_each_chip_with_register_map_and_firmware() {
    let _guard = lock_registry();
    let hid = MockHidBackend::new();
    let _registration = register_hid(&hid);

    for chip in [
        VideoChipKind::Ms2109,
        VideoChipKind::Ms2109s,
        VideoChipKind::Ms2130s,
    ] {
        seed_firmware(&hid, chip, MODERN_FIRMWARE);
        drain_reports(&hid);
        let calls_before = hid.state().lock().unwrap().get_report_calls;
        let device = chip_device(chip);
        let session = ChipSession::open(&device).expect("open chip session");
        assert_eq!(session.chip(), chip);
        assert!(session.is_open());
        assert!(!session.is_degraded());
        assert_eq!(session.consecutive_failures(), 0);
        assert_eq!(
            session.firmware(),
            Some(FirmwareVersion::from_parts(MODERN_FIRMWARE))
        );
        assert_eq!(session.usb_switch_bit(), 0x01);
        assert_register_map(chip, &session);

        // Opening reads the four firmware bytes with the chip's first read
        // attempt (report id / length).
        let reports = drain_reports(&hid);
        let (report_id, len) = match chip {
            VideoChipKind::Ms2130s => (0x01, 11),
            VideoChipKind::Ms2109s => (0x00, 11),
            _ => (0x00, 9),
        };
        assert_eq!(reports.len(), 4);
        for (report, address) in reports.iter().zip(firmware_addresses(chip)) {
            assert_eq!(report, &read_request(report_id, len, address));
        }
        let get_calls = hid.state().lock().unwrap().get_report_calls - calls_before;
        assert_eq!(get_calls, 4);

        session.close().expect("close");
    }
}

#[test]
fn read_register_falls_back_and_stops_on_invalid_argument() {
    let _guard = lock_registry();
    let hid = MockHidBackend::new();
    seed_firmware(&hid, VideoChipKind::Ms2130s, MODERN_FIRMWARE);
    let _registration = register_hid(&hid);
    let device = chip_device(VideoChipKind::Ms2130s);
    let mut session = ChipSession::open(&device).expect("open chip session");
    seed_registers(&hid, &[(0x1D00, 0x3A)]);
    drain_reports(&hid);

    // First attempt (0x01, 11) fails with IO -> falls back to (0x00, 11).
    hid.state().lock().unwrap().fail_reports = vec![(0x01, 11)];
    assert_eq!(session.read_register(0x1D00), Ok(0x3A));
    assert_eq!(
        drain_reports(&hid),
        vec![
            read_request(0x01, 11, 0x1D00),
            read_request(0x00, 11, 0x1D00),
        ]
    );
    assert_eq!(session.consecutive_failures(), 0);

    // Truncated first response (length < 5) -> IO_ERROR -> next attempt.
    {
        let state = hid.state();
        let mut state = state.lock().unwrap();
        state.fail_reports.clear();
        state.truncated_responses.insert((0x01, 11), 4);
    }
    assert_eq!(session.read_register(0x1D00), Ok(0x3A));
    assert_eq!(
        drain_reports(&hid),
        vec![
            read_request(0x01, 11, 0x1D00),
            read_request(0x00, 11, 0x1D00),
        ]
    );
    hid.state().lock().unwrap().truncated_responses.clear();

    // First two attempts fail -> third attempt (0x00, 65) succeeds.
    hid.state().lock().unwrap().fail_reports = vec![(0x01, 11), (0x00, 11)];
    assert_eq!(session.read_register(0x1D00), Ok(0x3A));
    assert_eq!(
        drain_reports(&hid),
        vec![
            read_request(0x01, 11, 0x1D00),
            read_request(0x00, 11, 0x1D00),
            read_request(0x00, 65, 0x1D00),
        ]
    );
    hid.state().lock().unwrap().fail_reports.clear();

    // INVALID_ARGUMENT stops retrying immediately and counts as a failure.
    hid.state().lock().unwrap().invalid_report_ids = vec![0x01];
    assert_eq!(
        session.read_register(0x1D00),
        Err(ChipError::Status(Status::InvalidArgument))
    );
    assert_eq!(drain_reports(&hid), vec![read_request(0x01, 11, 0x1D00)]);
    assert_eq!(session.consecutive_failures(), 1);
    assert!(!session.is_degraded());

    // A successful read clears the failure counter.
    hid.state().lock().unwrap().invalid_report_ids.clear();
    assert_eq!(session.read_register(0x1D00), Ok(0x3A));
    assert_eq!(session.consecutive_failures(), 0);

    session.close().expect("close");
}

#[test]
fn write_register_uses_per_chip_attempt_sequences() {
    let _guard = lock_registry();

    type WriteAttempt = (u8, usize);
    type WriteCase = (VideoChipKind, Vec<WriteAttempt>, Vec<WriteAttempt>);
    let cases: [WriteCase; 3] = [
        (VideoChipKind::Ms2109, vec![(0x00, 9)], vec![]),
        (
            VideoChipKind::Ms2109s,
            vec![(0x00, 9), (0x00, 11)],
            vec![(0x00, 9)],
        ),
        (
            VideoChipKind::Ms2130s,
            vec![(0x01, 11), (0x00, 11), (0x00, 65)],
            vec![(0x01, 11), (0x00, 11)],
        ),
    ];

    for (chip, attempts, fail) in cases {
        let hid = MockHidBackend::new();
        seed_firmware(&hid, chip, MODERN_FIRMWARE);
        let _registration = register_hid(&hid);
        let device = chip_device(chip);
        let mut session = ChipSession::open(&device).expect("open chip session");
        drain_reports(&hid);

        hid.state().lock().unwrap().fail_reports = fail;
        session
            .write_register(0xDF01, 0x01)
            .expect("write register");
        assert_eq!(session.consecutive_failures(), 0);

        let reports = drain_reports(&hid);
        let expected: Vec<Vec<u8>> = attempts
            .iter()
            .map(|&(report_id, len)| write_request(report_id, len, 0xDF01, 0x01))
            .collect();
        assert_eq!(reports, expected);
        assert_eq!(
            hid.state().lock().unwrap().registers.get(&0xDF01),
            Some(&0x01)
        );
        session.close().expect("close");
    }
}

#[test]
fn open_succeeds_without_firmware_when_reads_fail() {
    let _guard = lock_registry();
    let hid = MockHidBackend::new();
    seed_firmware(&hid, VideoChipKind::Ms2130s, MODERN_FIRMWARE);
    let _registration = register_hid(&hid);
    hid.state().lock().unwrap().fail_all = true;

    let device = chip_device(VideoChipKind::Ms2130s);
    let mut session = ChipSession::open(&device).expect("open despite firmware failure");
    assert_eq!(session.firmware(), None);
    // Falls back to the modern bit layout when firmware is unavailable.
    assert_eq!(session.usb_switch_bit(), 0x01);
    // Firmware reads at open are not counted toward degradation.
    assert_eq!(session.consecutive_failures(), 0);
    assert!(!session.is_degraded());

    hid.state().lock().unwrap().fail_all = false;
    assert_eq!(session.read_register(0x1FDC), Ok(25));
    assert_eq!(session.consecutive_failures(), 0);
    session.close().expect("close");
}

#[test]
fn initialize_syncs_spdifout_register_without_forcing_role() {
    let _guard = lock_registry();
    let hid = MockHidBackend::new();
    seed_firmware(&hid, VideoChipKind::Ms2109, MODERN_FIRMWARE);
    seed_registers(&hid, &[(0xDF00, 0x01), (0xDF01, 0x01)]);
    let _registration = register_hid(&hid);
    let device = chip_device(VideoChipKind::Ms2109);
    let mut session = ChipSession::open(&device).expect("open chip session");
    drain_reports(&hid);

    let state = session.initialize();
    assert_eq!(
        state,
        StartupState {
            gpio0_target: Some(true),
            spdifout_target: Some(true),
            spdifout_value: Some(0x01),
            spdifout_synced: true,
        }
    );
    assert_eq!(session.startup_state(), state);
    assert_eq!(session.consecutive_failures(), 0);

    // Read GPIO0, read SPDIFOUT, then write the same value back.
    assert_eq!(
        drain_reports(&hid),
        vec![
            read_request(0x00, 9, 0xDF00),
            read_request(0x00, 9, 0xDF01),
            write_request(0x00, 9, 0xDF01, 0x01),
        ]
    );
    assert_eq!(
        hid.state().lock().unwrap().registers.get(&0xDF01),
        Some(&0x01)
    );

    // A host-side SPDIFOUT value is written back unchanged (never forced to
    // target).
    seed_registers(&hid, &[(0xDF00, 0x00), (0xDF01, 0x00)]);
    drain_reports(&hid);
    let state = session.initialize();
    assert_eq!(
        state,
        StartupState {
            gpio0_target: Some(false),
            spdifout_target: Some(false),
            spdifout_value: Some(0x00),
            spdifout_synced: true,
        }
    );
    assert_eq!(
        drain_reports(&hid),
        vec![
            read_request(0x00, 9, 0xDF00),
            read_request(0x00, 9, 0xDF01),
            write_request(0x00, 9, 0xDF01, 0x00),
        ]
    );
    assert_eq!(
        hid.state().lock().unwrap().registers.get(&0xDF01),
        Some(&0x00)
    );

    session.close().expect("close");
}

#[test]
fn initialize_failure_preserves_observed_state_and_counts_failures() {
    let _guard = lock_registry();
    let hid = MockHidBackend::new();
    seed_firmware(&hid, VideoChipKind::Ms2109, MODERN_FIRMWARE);
    // Bit 0 (modern switch bit) set => target, with another bit preserved.
    seed_registers(&hid, &[(0xDF00, 0x01), (0xDF01, 0x21)]);
    let _registration = register_hid(&hid);
    let device = chip_device(VideoChipKind::Ms2109);
    let mut session = ChipSession::open(&device).expect("open chip session");
    drain_reports(&hid);

    // Reads succeed, the write-back fails.
    hid.state().lock().unwrap().fail_writes = true;
    let state = session.initialize();
    assert_eq!(
        state,
        StartupState {
            gpio0_target: Some(true),
            spdifout_target: Some(true),
            spdifout_value: Some(0x21),
            spdifout_synced: false,
        }
    );
    assert_eq!(
        hid.state().lock().unwrap().registers.get(&0xDF01),
        Some(&0x21)
    );
    assert_eq!(session.consecutive_failures(), 1);
    assert!(!session.is_degraded());
    let reports = drain_reports(&hid);
    let write_attempts: Vec<&Vec<u8>> = reports.iter().filter(|r| r[1] == 0xB6).collect();
    assert_eq!(
        write_attempts,
        vec![
            &write_request(0x00, 9, 0xDF01, 0x21),
            &write_request(0x01, 9, 0xDF01, 0x21),
        ]
    );

    // Now all reads fail: GPIO0 read (failure 2) then SPDIFOUT read
    // (failure 3) degrades the session; no write is attempted.
    {
        let state = hid.state();
        let mut state = state.lock().unwrap();
        state.fail_writes = false;
        state.fail_all = true;
    }
    drain_reports(&hid);
    let state = session.initialize();
    assert_eq!(state, StartupState::default());
    assert!(session.is_degraded());
    assert_eq!(session.consecutive_failures(), 3);
    let reports = drain_reports(&hid);
    assert!(!reports.is_empty());
    assert!(reports.iter().all(|report| report[1] == 0xB5));

    // Degraded sessions stop issuing HID requests.
    let state = session.initialize();
    assert_eq!(state, StartupState::default());
    assert!(drain_reports(&hid).is_empty());

    session.close().expect("close");
}

#[test]
fn consecutive_failures_degrade_until_reset() {
    let _guard = lock_registry();
    let hid = MockHidBackend::new();
    seed_firmware(&hid, VideoChipKind::Ms2109, MODERN_FIRMWARE);
    seed_registers(&hid, &[(0xDF00, 0x01)]);
    let _registration = register_hid(&hid);
    let device = chip_device(VideoChipKind::Ms2109);
    let mut session = ChipSession::open_with_options(
        &device,
        ChipOptions {
            max_consecutive_failures: 2,
        },
    )
    .expect("open chip session");
    drain_reports(&hid);
    hid.state().lock().unwrap().fail_all = true;

    assert_eq!(
        session.read_register(0xDF00),
        Err(ChipError::Status(Status::Io))
    );
    assert_eq!(session.consecutive_failures(), 1);
    assert!(!session.is_degraded());

    assert_eq!(
        session.write_register(0xDF01, 0x01),
        Err(ChipError::Status(Status::Io))
    );
    assert_eq!(session.consecutive_failures(), 2);
    assert!(session.is_degraded());

    drain_reports(&hid);
    assert_eq!(session.read_register(0xDF00), Err(ChipError::Degraded(2)));
    assert_eq!(
        session.write_register(0xDF01, 0x01),
        Err(ChipError::Degraded(2))
    );
    assert_eq!(session.poll_input_status(), Err(ChipError::Degraded(2)));
    assert_eq!(session.initialize(), StartupState::default());
    assert!(drain_reports(&hid).is_empty());

    session.reset_degradation();
    assert_eq!(session.consecutive_failures(), 0);
    assert!(!session.is_degraded());

    hid.state().lock().unwrap().fail_all = false;
    assert_eq!(session.read_register(0xDF00), Ok(0x01));
    assert_eq!(session.consecutive_failures(), 0);

    session.close().expect("close");
}

#[test]
fn zero_failure_threshold_disables_degradation() {
    let _guard = lock_registry();
    let hid = MockHidBackend::new();
    seed_firmware(&hid, VideoChipKind::Ms2109, MODERN_FIRMWARE);
    let _registration = register_hid(&hid);
    let device = chip_device(VideoChipKind::Ms2109);
    let mut session = ChipSession::open_with_options(
        &device,
        ChipOptions {
            max_consecutive_failures: 0,
        },
    )
    .expect("open chip session");
    hid.state().lock().unwrap().fail_all = true;

    for _ in 0..5 {
        assert_eq!(
            session.read_register(0xDF00),
            Err(ChipError::Status(Status::Io))
        );
    }
    assert_eq!(session.consecutive_failures(), 5);
    assert!(!session.is_degraded());

    session.close().expect("close");
}

#[test]
fn poll_input_status_normalizes_ms2130s_and_tracks_events() {
    let _guard = lock_registry();
    let hid = MockHidBackend::new();
    seed_firmware(&hid, VideoChipKind::Ms2130s, MODERN_FIRMWARE);
    seed_registers(
        &hid,
        &[
            (0xFA8D, 0x01), // HDMI connected
            (0x1CFC, 0x0F), // width high
            (0x1CFD, 0x00), // width low => 3840
            (0x1CFE, 0x04), // height high
            (0x1CFF, 0x38), // height low => 1080
            (0x1D02, 0x17), // fps high
            (0x1D03, 0x70), // fps low => 6000 (60.000 fps)
            (0x1D00, 0x3A), // pixel clock high
            (0x1D01, 0x02), // pixel clock low => 14850 (148.500 MHz)
        ],
    );
    let _registration = register_hid(&hid);
    let device = chip_device(VideoChipKind::Ms2130s);
    let mut session = ChipSession::open(&device).expect("open chip session");
    drain_reports(&hid);

    let connected = VideoInputStatus {
        hdmi_connected: true,
        width: 3840,
        height: 2160, // 3840x1080 normalized to 3840x2160
        fps_milli: 60_000,
        pixel_clock_khz: 148_500,
    };
    assert_eq!(session.poll_input_status(), Ok(connected));
    assert_eq!(session.last_input_status(), Some(connected));
    assert_eq!(session.consecutive_failures(), 0);

    let mut monitor = InputStatusMonitor::new(Duration::from_millis(500));
    assert!(monitor.is_due(Duration::from_millis(500)));
    assert_eq!(
        monitor.update(connected),
        vec![
            VideoStatusEvent::HdmiChanged { connected: true },
            VideoStatusEvent::ResolutionChanged {
                width: 3840,
                height: 2160
            },
            VideoStatusEvent::FpsChanged { fps_milli: 60_000 },
        ]
    );
    assert_eq!(session.poll_input_status(), Ok(connected));
    assert!(monitor.update(connected).is_empty());

    // Disconnect: Core returns an all-zero status.
    seed_registers(&hid, &[(0xFA8D, 0x00)]);
    let disconnected = session.poll_input_status().expect("disconnected poll");
    assert_eq!(disconnected, VideoInputStatus::default());
    assert!(!disconnected.hdmi_connected);
    assert_eq!(
        session.last_input_status(),
        Some(VideoInputStatus::default())
    );
    assert_eq!(
        monitor.update(disconnected),
        vec![VideoStatusEvent::HdmiChanged { connected: false }]
    );
    assert!(!monitor.is_connected());

    // Reconnect reports the resolution and FPS again.
    seed_registers(&hid, &[(0xFA8D, 0x01)]);
    assert_eq!(session.poll_input_status(), Ok(connected));
    assert_eq!(
        monitor.update(connected),
        vec![
            VideoStatusEvent::HdmiChanged { connected: true },
            VideoStatusEvent::ResolutionChanged {
                width: 3840,
                height: 2160
            },
            VideoStatusEvent::FpsChanged { fps_milli: 60_000 },
        ]
    );
    assert_eq!(monitor.last_status(), Some(connected));

    // When the live HID read fails Core falls back to the cached connected
    // status; register reads remain the authoritative failure signal.
    hid.state().lock().unwrap().fail_all = true;
    assert_eq!(session.poll_input_status(), Ok(connected));
    assert_eq!(session.consecutive_failures(), 0);
    hid.state().lock().unwrap().fail_all = false;

    session.close().expect("close");
}

#[test]
fn poll_input_status_applies_ms2109_pixel_clock_doubling() {
    let _guard = lock_registry();
    let hid = MockHidBackend::new();
    seed_firmware(&hid, VideoChipKind::Ms2109, MODERN_FIRMWARE);
    seed_registers(
        &hid,
        &[
            (0xFA8C, 0x01),
            (0xC6AF, 0x07), // width 1920
            (0xC6B0, 0x80),
            (0xC6B1, 0x04), // height 1080
            (0xC6B2, 0x38),
            (0xC6B5, 0x17), // 60 fps
            (0xC6B6, 0x70),
            (0xC73C, 0x74), // pixel clock 29700 => 297000 kHz
            (0xC73D, 0x04),
        ],
    );
    let _registration = register_hid(&hid);
    let device = chip_device(VideoChipKind::Ms2109);
    let mut session = ChipSession::open(&device).expect("open chip session");

    let status = session.poll_input_status().expect("poll high clock");
    assert_eq!(
        status,
        VideoInputStatus {
            hdmi_connected: true,
            width: 3840,
            height: 2160,
            fps_milli: 60_000,
            pixel_clock_khz: 297_000,
        }
    );

    // Below the 189000 kHz threshold the raw resolution is kept.
    seed_registers(&hid, &[(0xC73C, 0x3A), (0xC73D, 0x02)]);
    let status = session.poll_input_status().expect("poll low clock");
    assert_eq!(
        status,
        VideoInputStatus {
            hdmi_connected: true,
            width: 1920,
            height: 1080,
            fps_milli: 60_000,
            pixel_clock_khz: 148_500,
        }
    );

    session.close().expect("close");
}

#[test]
fn poll_input_status_maps_missing_signal_to_default_status() {
    let _guard = lock_registry();
    let hid = MockHidBackend::new();
    seed_firmware(&hid, VideoChipKind::Ms2130s, MODERN_FIRMWARE);
    let _registration = register_hid(&hid);
    let device = chip_device(VideoChipKind::Ms2130s);
    let mut session = ChipSession::open(&device).expect("open chip session");
    // Force the live poll to fail with no cached connected status: Core
    // reports NOT_SUPPORTED, treated as "no signal" without counting a
    // failure.
    hid.state().lock().unwrap().fail_all = true;

    let status = session
        .poll_input_status()
        .expect("no signal is not an error");
    assert_eq!(status, VideoInputStatus::default());
    assert_eq!(
        session.last_input_status(),
        Some(VideoInputStatus::default())
    );
    assert_eq!(session.consecutive_failures(), 0);
    assert!(!session.is_degraded());

    session.close().expect("close");
}

#[test]
fn open_rejects_undetectable_chip_and_open_failure() {
    let _guard = lock_registry();
    let hid = MockHidBackend::new();
    let _registration = register_hid(&hid);

    let mut unknown = DeviceInfo::new();
    unknown
        .set_vendor_product(0x1234, 0x5678)
        .set_interface_flags(interface::HID)
        .set_profile_id("mock");
    assert_eq!(
        ChipSession::open(&unknown).err(),
        Some(ChipError::UnsupportedChip)
    );
    assert!(!hid.state().lock().unwrap().opened);

    hid.state().lock().unwrap().fail_open = true;
    let device = chip_device(VideoChipKind::Ms2109);
    assert_eq!(
        ChipSession::open(&device).err(),
        Some(ChipError::Status(Status::Io))
    );
}
