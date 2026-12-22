//! Integration tests: host input events → Core CH9329 packets → mock serial
//! backend written bytes, plus pointer capture mode switching driving the
//! router mode.

use std::sync::{Arc, Mutex, MutexGuard};

use openterface_kvm_essential_core::input::{
    build_keyboard, build_mouse_abs, build_mouse_rel, keyboard_flags, modifiers, mouse_buttons,
};
use openterface_kvm_essential_core::mock::{MockHidBackend, MockSerialBackend, MockSerialState};
use openterface_kvm_essential_core::protocol::parse_ch9329_packet;
use openterface_kvm_essential_core::{register_backends, DeviceInfo};
use openterface_kvm_essential_input::{
    GrabMode, HostPlatform, InputPacket, InputRouter, MouseButton, MouseMode, PhysicalKey,
    PointerCapture, Viewport,
};
use openterface_kvm_essential_kvm::serial::SerialSession;

static REGISTRY_LOCK: Mutex<()> = Mutex::new(());

fn lock_registry() -> MutexGuard<'static, ()> {
    REGISTRY_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn ch32v208_device() -> DeviceInfo {
    let mut device = DeviceInfo::new();
    device
        .set_vendor_product(0x1A86, 0xFE0C)
        .set_serial_path("mock://serial")
        .set_profile_id("mock")
        .set_interface_flags(openterface_kvm_essential_core::interface::SERIAL)
        .set_default_baudrate(115200);
    device
}

fn open_mock_session() -> (SerialSession, Arc<Mutex<MockSerialState>>, usize) {
    let serial = MockSerialBackend::new();
    let state = serial.state();
    state.lock().unwrap().device_baudrate = Some(115200);
    let _registration =
        register_backends(MockHidBackend::new(), serial).expect("register backends");
    let mut session = SerialSession::open(&ch32v208_device()).expect("open mock serial session");
    let start = state.lock().unwrap().written.len();
    // The session open handshake (GET_INFO) must not leak into input writes.
    assert!(start > 0);
    let _ = &mut session;
    (session, state, start)
}

fn push_packets(session: &mut SerialSession, packets: Vec<InputPacket>, sent: &mut Vec<Vec<u8>>) {
    for packet in packets {
        session
            .send_packet(packet.as_bytes())
            .unwrap_or_else(|e| panic!("send {}: {e}", packet.kind()));
        sent.push(packet.as_bytes().to_vec());
    }
}

fn split_frames(bytes: &[u8]) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    let mut index = 0;
    while index + 6 <= bytes.len() {
        assert_eq!(bytes[index], 0x57, "frame header at {index}");
        assert_eq!(bytes[index + 1], 0xAB, "frame header at {index}");
        let data_len = usize::from(bytes[index + 4]);
        let frame_len = 5 + data_len + 1;
        assert!(
            index + frame_len <= bytes.len(),
            "truncated frame at {index}"
        );
        frames.push(bytes[index..index + frame_len].to_vec());
        index += frame_len;
    }
    assert_eq!(index, bytes.len(), "trailing bytes after last frame");
    frames
}

#[test]
fn input_events_are_written_to_the_serial_link_byte_for_byte() {
    let _guard = lock_registry();
    let (mut session, state, start) = open_mock_session();
    let mut router = InputRouter::new();
    let mut sent: Vec<Vec<u8>> = Vec::new();

    // Keyboard: Shift down, A down, auto-repeat ignored, A up, Shift up.
    let shift_down = router
        .handle_key(PhysicalKey::ShiftLeft, true, false)
        .unwrap()
        .expect("shift down");
    assert_eq!(
        shift_down.as_bytes(),
        build_keyboard(modifiers::LSHIFT, &[], keyboard_flags::NONE)
            .unwrap()
            .as_slice()
    );
    push_packets(&mut session, vec![shift_down], &mut sent);

    let a_down = router
        .handle_key(PhysicalKey::KeyA, true, false)
        .unwrap()
        .expect("A down");
    assert_eq!(
        a_down.as_bytes(),
        build_keyboard(modifiers::LSHIFT, &[0x04], keyboard_flags::NONE)
            .unwrap()
            .as_slice()
    );
    push_packets(&mut session, vec![a_down], &mut sent);

    assert!(router
        .handle_key(PhysicalKey::KeyA, true, true)
        .unwrap()
        .is_none());

    let a_up = router
        .handle_key(PhysicalKey::KeyA, false, false)
        .unwrap()
        .expect("A up");
    push_packets(&mut session, vec![a_up], &mut sent);
    let shift_up = router
        .handle_key(PhysicalKey::ShiftLeft, false, false)
        .unwrap()
        .expect("shift up");
    assert_eq!(
        shift_up.as_bytes(),
        build_keyboard(modifiers::NONE, &[], keyboard_flags::NONE)
            .unwrap()
            .as_slice()
    );
    push_packets(&mut session, vec![shift_up], &mut sent);

    // Absolute mouse: press at center, drag to corner, release, scroll.
    let center = Viewport::new(960.0, 540.0, 1920.0, 1080.0, 1920.0, 1080.0);
    let corner = Viewport::new(1920.0, 1080.0, 1920.0, 1080.0, 1920.0, 1080.0);
    let press = router
        .pointer_button(Some(&center), MouseButton::Left, true)
        .unwrap()
        .expect("left press");
    assert_eq!(
        press.as_bytes(),
        build_mouse_abs(mouse_buttons::LEFT, 2048, 2048, 0)
            .unwrap()
            .as_slice()
    );
    push_packets(&mut session, vec![press], &mut sent);

    let drag = router
        .pointer_move(Some(&corner))
        .unwrap()
        .expect("drag to corner");
    assert_eq!(
        drag.as_bytes(),
        build_mouse_abs(mouse_buttons::LEFT, 4096, 4096, 0)
            .unwrap()
            .as_slice()
    );
    push_packets(&mut session, vec![drag], &mut sent);

    let release = router
        .pointer_button(Some(&corner), MouseButton::Left, false)
        .unwrap()
        .expect("left release");
    push_packets(&mut session, vec![release], &mut sent);

    let wheel = router.wheel(-1).unwrap();
    assert_eq!(
        wheel[0].as_bytes(),
        build_mouse_abs(mouse_buttons::NONE, 4096, 4096, -1)
            .unwrap()
            .as_slice()
    );
    push_packets(&mut session, wheel, &mut sent);

    // Focus loss: full keyboard + mouse release packets.
    let focus_release = router.release_all().unwrap();
    assert_eq!(focus_release.len(), 2);
    assert_eq!(
        focus_release[0].as_bytes(),
        build_keyboard(modifiers::NONE, &[], keyboard_flags::NONE)
            .unwrap()
            .as_slice()
    );
    assert_eq!(
        focus_release[1].as_bytes(),
        build_mouse_abs(mouse_buttons::NONE, 4096, 4096, 0)
            .unwrap()
            .as_slice()
    );
    push_packets(&mut session, focus_release, &mut sent);

    // Switch to relative mode: releases old state first.
    let switch = router.switch_mode(MouseMode::Relative).unwrap();
    assert_eq!(switch.len(), 2);
    // Released in the old (absolute) mode before switching.
    assert!(matches!(switch[1], InputPacket::MouseAbsolute(_)));
    push_packets(&mut session, switch, &mut sent);

    // Relative motion 300,-10 -> 3 packets; wheel 2 -> 1 packet; right click.
    router.motion_relative(300.0, -10.0);
    let motion = router.flush_relative().unwrap();
    assert_eq!(motion.len(), 3);
    assert_eq!(
        motion[0].as_bytes(),
        build_mouse_rel(0, 127, -10, 0).unwrap().as_slice()
    );
    assert_eq!(
        motion[2].as_bytes(),
        build_mouse_rel(0, 46, 0, 0).unwrap().as_slice()
    );
    push_packets(&mut session, motion, &mut sent);

    let wheel = router.wheel(2).unwrap();
    assert_eq!(wheel.len(), 1);
    assert_eq!(
        wheel[0].as_bytes(),
        build_mouse_rel(0, 0, 0, 2).unwrap().as_slice()
    );
    push_packets(&mut session, wheel, &mut sent);

    let right_down = router
        .pointer_button(None, MouseButton::Right, true)
        .unwrap()
        .expect("right down");
    assert_eq!(
        right_down.as_bytes(),
        build_mouse_rel(mouse_buttons::RIGHT, 0, 0, 0)
            .unwrap()
            .as_slice()
    );
    push_packets(&mut session, vec![right_down], &mut sent);
    let right_up = router
        .pointer_button(None, MouseButton::Right, false)
        .unwrap()
        .expect("right up");
    push_packets(&mut session, vec![right_up], &mut sent);

    let final_release = router.release_all().unwrap();
    assert!(matches!(final_release[1], InputPacket::MouseRelative(_)));
    push_packets(&mut session, final_release, &mut sent);

    // Mock serial received the exact concatenation of every packet, and every
    // frame parses strictly (header, length, single checksum).
    let written = state.lock().unwrap().written[start..].to_vec();
    let expected: Vec<u8> = sent.iter().flatten().copied().collect();
    assert_eq!(
        written, expected,
        "serial bytes must match packets verbatim"
    );

    let frames = split_frames(&written);
    assert_eq!(frames.len(), sent.len());
    for (frame, packet) in frames.iter().zip(sent.iter()) {
        assert_eq!(frame, packet);
        let parsed = parse_ch9329_packet(frame)
            .unwrap_or_else(|e| panic!("strict parse failed for {}: {e}", hex(frame)));
        assert_eq!(parsed.data.len() + 6, frame.len());
        assert!(parsed.valid);
    }

    // Keyboard frames are 14 bytes, absolute 13, relative 11.
    assert_eq!(frames[0].len(), 14);
    assert_eq!(frames[4].len(), 13);
    assert_eq!(frames[frames.len() - 1].len(), 11);
    assert!(router.stats().keyboard_packets >= 3);
}

fn hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn pointer_capture_state_switches_router_mode_and_grab_policy() {
    // macOS: capture -> relative + Locked, switch to absolute -> no grab.
    let mut capture = PointerCapture::new(HostPlatform::MacOs);
    let mut router = InputRouter::new();
    let state = capture.activate();
    assert!(state.active);
    assert_eq!(state.grab, GrabMode::Locked);
    let switched = router.switch_mode(state.mouse_mode).unwrap();
    assert_eq!(switched.len(), 2);
    assert_eq!(router.mode(), MouseMode::Relative);
    router.motion_relative(10.0, 0.0);
    assert_eq!(router.flush_relative().unwrap().len(), 1);

    let state = capture.set_relative(false);
    assert_eq!(state.mouse_mode, MouseMode::Absolute);
    assert_eq!(state.grab, GrabMode::None);
    let released = router.switch_mode(state.mouse_mode).unwrap();
    assert_eq!(
        released.len(),
        2,
        "switching out of relative releases state"
    );
    assert!(matches!(released[1], InputPacket::MouseRelative(_)));
    assert_eq!(router.mode(), MouseMode::Absolute);

    // Focus loss deactivates capture and drops the grab.
    let state = capture.set_relative(true);
    assert_eq!(state.grab, GrabMode::Locked);
    let state = capture.focus_lost();
    assert!(!state.active);
    assert_eq!(state.grab, GrabMode::None);

    // Wayland: capture falls back to absolute automatically.
    let mut wayland = PointerCapture::new(HostPlatform::LinuxWayland);
    let state = wayland.activate();
    assert_eq!(state.mouse_mode, MouseMode::Absolute);
    assert_eq!(state.grab, GrabMode::None);
    assert!(state.fallback_active);
    assert!(wayland.policy().reason.contains("Wayland"));
}
