//! Golden fixture tests for [`openterface_kvm_essential_input::InputRouter`]: physical key +
//! modifier events and mouse events must reproduce the Core reference packets
//! byte for byte.

use std::fs;
use std::path::PathBuf;

use openterface_kvm_essential_core::input::keyboard_flags;
use openterface_kvm_essential_input::{
    InputPacket, InputRouter, MouseButton, MouseMode, PhysicalKey, Viewport, MODIFIER_KEYS,
};
use serde_json::Value;

fn fixture(name: &str) -> Value {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures")
        .join(name);
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).expect("fixture must be valid JSON")
}

fn hex_bytes(value: &Value) -> Vec<u8> {
    value
        .as_array()
        .expect("byte array")
        .iter()
        .map(|v| u8::try_from(v.as_u64().expect("unsigned byte")).expect("byte in 0..=255"))
        .collect()
}

fn entry<'a>(section: &'a Value, name: &str) -> &'a Value {
    section
        .as_array()
        .expect("array section")
        .iter()
        .find(|entry| entry["name"].as_str() == Some(name))
        .unwrap_or_else(|| panic!("fixture entry {name}"))
}

fn keyboard_bytes(packet: &InputPacket) -> &[u8] {
    match packet {
        InputPacket::Keyboard(bytes) => bytes.as_slice(),
        other => panic!("expected keyboard packet, got {}", other.kind()),
    }
}

fn mouse_bytes(packet: &InputPacket) -> &[u8] {
    match packet {
        InputPacket::MouseAbsolute(bytes) => bytes.as_slice(),
        InputPacket::MouseRelative(bytes) => bytes.as_slice(),
        other => panic!("expected mouse packet, got {}", other.kind()),
    }
}

#[test]
fn physical_keys_and_synthetic_modifiers_reproduce_keyboard_golden() {
    let input = fixture("input_golden.json");
    let section = &input["keyboard"];

    // Plain 'a'.
    let mut router = InputRouter::new();
    let packet = router
        .handle_key(PhysicalKey::KeyA, true, false)
        .unwrap()
        .expect("KeyA");
    assert_eq!(
        keyboard_bytes(&packet),
        hex_bytes(&entry(section, "a")["packet"]).as_slice()
    );

    // Shift+A via physical left Shift.
    let mut router = InputRouter::new();
    router
        .handle_key(PhysicalKey::ShiftLeft, true, false)
        .unwrap();
    let packet = router
        .handle_key(PhysicalKey::KeyA, true, false)
        .unwrap()
        .expect("Shift+A");
    assert_eq!(
        keyboard_bytes(&packet),
        hex_bytes(&entry(section, "shifted_a_standard")["packet"]).as_slice()
    );

    // Ctrl+Shift+A+B.
    let mut router = InputRouter::new();
    let mut packet = None;
    for key in [
        PhysicalKey::ControlLeft,
        PhysicalKey::ShiftLeft,
        PhysicalKey::KeyA,
        PhysicalKey::KeyB,
    ] {
        packet = router.handle_key(key, true, false).unwrap();
    }
    let packet = packet.expect("Ctrl+Shift+B");
    assert_eq!(
        keyboard_bytes(&packet),
        hex_bytes(&entry(section, "ctrl_shift_ab")["packet"]).as_slice()
    );

    // Six keys held; the seventh is clamped.
    let mut router = InputRouter::new();
    for key in [
        PhysicalKey::KeyA,
        PhysicalKey::KeyB,
        PhysicalKey::KeyC,
        PhysicalKey::KeyD,
        PhysicalKey::KeyE,
        PhysicalKey::KeyF,
    ] {
        router.handle_key(key, true, false).unwrap();
    }
    assert!(router
        .handle_key(PhysicalKey::KeyG, true, false)
        .unwrap()
        .is_none());
    let packet = router
        .handle_key(PhysicalKey::KeyF, false, false)
        .unwrap()
        .unwrap();
    assert_eq!(packet.as_bytes().len(), 14);
}

#[test]
fn workaround_flag_packets_match_fixture_for_full_modifier_combinations() {
    let input = fixture("input_golden.json");
    let section = &input["keyboard"];

    let cases: [(&str, &[PhysicalKey]); 5] = [
        (
            "workaround_lctrl_lalt_a",
            &[
                PhysicalKey::ControlLeft,
                PhysicalKey::AltLeft,
                PhysicalKey::KeyA,
            ],
        ),
        (
            "workaround_rctrl_rshift_a",
            &[
                PhysicalKey::ControlRight,
                PhysicalKey::ShiftRight,
                PhysicalKey::KeyA,
            ],
        ),
        (
            "workaround_lalt_lgui_a",
            &[
                PhysicalKey::AltLeft,
                PhysicalKey::MetaLeft,
                PhysicalKey::KeyA,
            ],
        ),
        (
            "workaround_lctrl_rshift_lalt_a",
            &[
                PhysicalKey::ControlLeft,
                PhysicalKey::ShiftRight,
                PhysicalKey::AltLeft,
                PhysicalKey::KeyA,
            ],
        ),
        (
            "workaround_shifted_a",
            &[PhysicalKey::ShiftLeft, PhysicalKey::KeyA],
        ),
    ];
    for (name, keys) in cases {
        let mut router = InputRouter::with_keyboard_flags(keyboard_flags::CH9329_WORKAROUND);
        let mut last = None;
        for key in keys {
            last = router.handle_key(*key, true, false).unwrap();
        }
        let packet = last.expect("final press packet");
        assert_eq!(
            keyboard_bytes(&packet),
            hex_bytes(&entry(section, name)["packet"]).as_slice(),
            "{name}"
        );
    }

    // All eight modifiers via physical left/right keys.
    let mut router = InputRouter::with_keyboard_flags(keyboard_flags::CH9329_WORKAROUND);
    for key in MODIFIER_KEYS {
        router.handle_key(key, true, false).unwrap();
    }
    let packet = router
        .handle_key(PhysicalKey::KeyA, true, false)
        .unwrap()
        .expect("all modifiers + A");
    assert_eq!(
        keyboard_bytes(&packet),
        hex_bytes(&entry(section, "workaround_all_modifiers_a")["packet"]).as_slice()
    );
}

#[test]
fn absolute_mouse_events_reproduce_mouse_abs_golden() {
    let input = fixture("input_golden.json");
    let section = &input["mouse_abs"];

    // Center left click.
    let mut router = InputRouter::new();
    let center = Viewport::new(960.0, 540.0, 1920.0, 1080.0, 1920.0, 1080.0);
    let packet = router
        .pointer_button(Some(&center), MouseButton::Left, true)
        .unwrap()
        .expect("left click");
    assert_eq!(
        mouse_bytes(&packet),
        hex_bytes(&entry(section, "center_left_click")["packet"]).as_slice()
    );

    // Corner right button + wheel 10.
    let mut router = InputRouter::new();
    let corner = Viewport::new(1920.0, 1080.0, 1920.0, 1080.0, 1920.0, 1080.0);
    router
        .pointer_button(Some(&corner), MouseButton::Right, true)
        .unwrap();
    let wheel = router.wheel(10).unwrap();
    assert_eq!(wheel.len(), 1);
    assert_eq!(
        mouse_bytes(&wheel[0]),
        hex_bytes(&entry(section, "corner_right_wheel_10")["packet"]).as_slice()
    );

    // Arbitrary coordinates + wheel -1.
    let mut router = InputRouter::new();
    let window_w = 1920.0;
    let window_h = 1080.0;
    let px = (291.0 / 4096.0) * window_w;
    let py = (1110.0 / 4096.0) * window_h;
    let viewport = Viewport::new(px, py, window_w, window_h, 1920.0, 1080.0);
    router.pointer_move(Some(&viewport)).unwrap();
    let wheel = router.wheel(-1).unwrap();
    assert_eq!(wheel.len(), 1);
    assert_eq!(
        mouse_bytes(&wheel[0]),
        hex_bytes(&entry(section, "hex_coords_wheel_-1")["packet"]).as_slice()
    );
}

#[test]
fn relative_mouse_events_reproduce_mouse_rel_golden() {
    let input = fixture("input_golden.json");
    let section = &input["mouse_rel"];

    let mut router = InputRouter::new();
    router.set_mode(MouseMode::Relative);

    // Left click = zero delta, left button bit.
    let packet = router
        .pointer_button(None, MouseButton::Left, true)
        .unwrap()
        .expect("left click");
    assert_eq!(
        mouse_bytes(&packet),
        hex_bytes(&entry(section, "left_click")["packet"]).as_slice()
    );
    let packet = router
        .pointer_button(None, MouseButton::Left, false)
        .unwrap()
        .expect("left release");
    assert_eq!(mouse_bytes(&packet)[6], 0);

    // move 50,-30.
    router.motion_relative(50.0, -30.0);
    let packets = router.flush_relative().unwrap();
    assert_eq!(packets.len(), 1);
    assert_eq!(
        mouse_bytes(&packets[0]),
        hex_bytes(&entry(section, "move_50_-30")["packet"]).as_slice()
    );

    // Wheel +3 / -5 without motion.
    for (name, lines) in [("scroll_up_3", 3), ("scroll_down_-5", -5)] {
        let packets = router.wheel(lines).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(
            mouse_bytes(&packets[0]),
            hex_bytes(&entry(section, name)["packet"]).as_slice(),
            "{name}"
        );
    }

    // Negative move -1,-128 overflows i8 and is split into two packets whose
    // deltas sum to the fixture's single (wrapped) packet.
    router.motion_relative(-1.0, -128.0);
    let packets = router.flush_relative().unwrap();
    assert_eq!(packets.len(), 2);
    let sum_dx: i32 = packets
        .iter()
        .map(|p| i32::from(mouse_bytes(p)[7] as i8))
        .sum();
    let sum_dy: i32 = packets
        .iter()
        .map(|p| i32::from(mouse_bytes(p)[8] as i8))
        .sum();
    assert_eq!((sum_dx, sum_dy), (-1, -128));

    // All buttons bitmap: pressing left, right and middle yields 0x07.
    let mut router = InputRouter::new();
    router.set_mode(MouseMode::Relative);
    let mut last = None;
    for button in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
        last = router.pointer_button(None, button, true).unwrap();
    }
    let packet = last.expect("middle press");
    assert_eq!(mouse_bytes(&packet)[6], 0x07);
    assert_eq!(
        mouse_bytes(&packet),
        hex_bytes(&entry(section, "all_buttons")["packet"]).as_slice()
    );
}
