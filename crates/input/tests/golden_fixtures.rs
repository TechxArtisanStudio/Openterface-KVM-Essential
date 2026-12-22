//! Golden packet fixtures shared with the Core reference tests.

use std::fs;
use std::path::PathBuf;

use openterface_kvm_essential_core::input::{
    build_apple_fn, build_keyboard, build_media, build_mouse_abs, build_mouse_rel,
    build_press_release, checksum, keyboard_flags, modifiers, mouse_buttons, PKT_KEYBOARD_SIZE,
};
use openterface_kvm_essential_core::protocol::parse_ch9329_packet;
use openterface_kvm_essential_input::{
    apple_fn_bits, apple_fn_packet, media_packet, AppleFnState, KeyboardState, MediaState,
    MouseState, Viewport,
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

fn u8_field(entry: &Value, key: &str) -> u8 {
    u8::try_from(
        entry[key]
            .as_u64()
            .unwrap_or_else(|| panic!("missing {key}")),
    )
    .expect("u8 field")
}

fn i32_field(entry: &Value, key: &str) -> i32 {
    i32::try_from(entry[key].as_i64().expect("signed field")).expect("i32 field")
}

fn name_of(entry: &Value) -> &str {
    entry["name"].as_str().expect("fixture entry name")
}

fn assert_valid_golden_packet(packet: &[u8]) {
    assert_eq!(packet[0], 0x57);
    assert_eq!(packet[1], 0xAB);
    assert_eq!(
        *packet.last().expect("checksum byte"),
        checksum(&packet[..packet.len() - 1]),
        "checksum must be appended exactly once"
    );
}

#[test]
fn fixture_has_expected_sections_and_entries() {
    let input = fixture("input_golden.json");
    for (section, minimum) in [
        ("keyboard", 13),
        ("press_release", 2),
        ("mouse_rel", 6),
        ("mouse_abs", 3),
        ("media", 3),
        ("apple_fn", 5),
    ] {
        let entries = input[section]
            .as_array()
            .unwrap_or_else(|| panic!("section {section}"));
        assert!(
            entries.len() >= minimum,
            "section {section} has {} entries, want >= {minimum}",
            entries.len()
        );
    }
}

#[test]
fn golden_keyboard_packets_match_core_builder() {
    let input = fixture("input_golden.json");
    for entry in input["keyboard"].as_array().expect("keyboard array") {
        let modifiers = u8_field(entry, "modifiers");
        let flags = u8_field(entry, "flags");
        let keys: Vec<u8> = entry["keys"]
            .as_array()
            .expect("keys")
            .iter()
            .map(|v| v.as_u64().expect("key code") as u8)
            .collect();
        let expected = hex_bytes(&entry["packet"]);
        let built = build_keyboard(modifiers, &keys, flags).expect("keyboard packet");
        assert_eq!(built.as_slice(), expected.as_slice(), "{}", name_of(entry));
        assert_eq!(built.len(), PKT_KEYBOARD_SIZE);
        assert_valid_golden_packet(&built);
        // Strict Core parse also proves the frame length and checksum are exact.
        assert!(
            parse_ch9329_packet(&built).is_ok(),
            "{} must be accepted by Core strict parser",
            name_of(entry)
        );
    }
}

#[test]
fn golden_workaround_flag_differs_from_standard_packets() {
    let input = fixture("input_golden.json");
    let entries = input["keyboard"].as_array().expect("keyboard array");
    let find = |name: &str| {
        entries
            .iter()
            .find(|entry| name_of(entry) == name)
            .unwrap_or_else(|| panic!("keyboard case {name}"))
    };

    let standard = hex_bytes(&find("shifted_a_standard")["packet"]);
    let workaround = hex_bytes(&find("workaround_shifted_a")["packet"]);
    assert_eq!(standard[5], modifiers::LSHIFT);
    assert_eq!(&standard[7..8], &[0x04]);
    assert_eq!(workaround[5], modifiers::LSHIFT);
    assert_eq!(&workaround[7..9], &[0xE1, 0x04]);
    assert_ne!(standard, workaround);

    let mut state = KeyboardState::new();
    let standard_packet = state.press_char('A').unwrap().expect("shifted A");
    assert_eq!(standard_packet.as_slice(), standard.as_slice());
    state.release_all();

    let workaround_packet = state
        .press_char_with_flags('A', keyboard_flags::CH9329_WORKAROUND)
        .unwrap()
        .expect("shifted A workaround");
    assert_eq!(workaround_packet.as_slice(), workaround.as_slice());
}

#[test]
fn keyboard_state_covers_golden_cases() {
    let input = fixture("input_golden.json");
    let entries = input["keyboard"].as_array().expect("keyboard array");
    let find = |name: &str| {
        entries
            .iter()
            .find(|entry| name_of(entry) == name)
            .unwrap_or_else(|| panic!("keyboard case {name}"))
    };

    // Plain char and named key.
    let mut state = KeyboardState::new();
    let packet = state.press_char('a').unwrap().expect("a");
    assert_eq!(
        packet.as_slice(),
        hex_bytes(&find("a")["packet"]).as_slice()
    );
    state.release_char('a').unwrap();
    assert!(state.pressed_keys().is_empty());

    let packet = state
        .press_named_with_flags("Enter", keyboard_flags::NONE)
        .unwrap()
        .expect("Enter");
    assert_eq!(packet[7], 0x28);
    state
        .release_named_with_flags("Enter", keyboard_flags::NONE)
        .unwrap();

    // Workaround covers every modifier combination, including overflow.
    for (name, modifier_bits, expected_mod, expected_slots) in [
        (
            "workaround_lctrl_lalt_a",
            0x05u8,
            0x01u8,
            [0xE0, 0xE2, 0x04, 0, 0, 0],
        ),
        (
            "workaround_rctrl_rshift_a",
            0x30,
            0x30,
            [0xE4, 0xE5, 0x04, 0, 0, 0],
        ),
        (
            "workaround_lalt_lgui_a",
            0x0C,
            0x00,
            [0xE2, 0xE3, 0x04, 0, 0, 0],
        ),
        (
            "workaround_lctrl_rshift_lalt_a",
            0x25,
            0x21,
            [0xE0, 0xE2, 0xE5, 0x04, 0, 0],
        ),
        (
            "workaround_all_modifiers_a",
            0xFF,
            0x33,
            [0xE0, 0xE1, 0xE2, 0xE3, 0xE4, 0xE5],
        ),
    ] {
        let mut state = KeyboardState::new();
        for bit in 0..8 {
            if modifier_bits & (1 << bit) != 0 {
                state.set_modifier(1 << bit, true);
            }
        }
        state.press_usage(0x04);
        let packet = state.packet(keyboard_flags::CH9329_WORKAROUND).unwrap();
        assert_eq!(
            packet.as_slice(),
            hex_bytes(&find(name)["packet"]).as_slice(),
            "{name}"
        );
        assert_eq!(packet[5], expected_mod, "{name} modifier byte");
        assert_eq!(&packet[7..13], &expected_slots, "{name} key slots");
    }
}

#[test]
fn golden_press_release_pair_matches_core_builder() {
    let input = fixture("input_golden.json");
    for entry in input["press_release"]
        .as_array()
        .expect("press_release array")
    {
        let modifiers = u8_field(entry, "modifiers");
        let hid_code = u8_field(entry, "hid_code");
        let flags = u8_field(entry, "flags");
        let expected = hex_bytes(&entry["packet"]);
        let built = build_press_release(modifiers, hid_code, flags).expect("press release");
        assert_eq!(built.as_slice(), expected.as_slice(), "{}", name_of(entry));
        assert_eq!(built.len(), 2 * PKT_KEYBOARD_SIZE);
        assert_valid_golden_packet(&built[..PKT_KEYBOARD_SIZE]);
        assert_valid_golden_packet(&built[PKT_KEYBOARD_SIZE..]);
    }
}

#[test]
fn golden_mouse_packets_match_core_builders_and_state() {
    let input = fixture("input_golden.json");

    for entry in input["mouse_rel"].as_array().expect("mouse_rel array") {
        let buttons = u8_field(entry, "buttons");
        let dx = i32_field(entry, "dx") as i8;
        let dy = i32_field(entry, "dy") as i8;
        let wheel = i32_field(entry, "wheel") as i8;
        let expected = hex_bytes(&entry["packet"]);
        let built = build_mouse_rel(buttons, dx, dy, wheel).expect("mouse rel");
        assert_eq!(built.as_slice(), expected.as_slice(), "{}", name_of(entry));
        assert_valid_golden_packet(&built);
        assert!(parse_ch9329_packet(&built).is_ok(), "{}", name_of(entry));
    }

    for entry in input["mouse_abs"].as_array().expect("mouse_abs array") {
        let buttons = u8_field(entry, "buttons");
        let x = u16::try_from(entry["x"].as_u64().expect("x")).expect("x u16");
        let y = u16::try_from(entry["y"].as_u64().expect("y")).expect("y u16");
        let wheel = i32_field(entry, "wheel") as i8;
        let expected = hex_bytes(&entry["packet"]);
        let built = build_mouse_abs(buttons, x, y, wheel).expect("mouse abs");
        assert_eq!(built.as_slice(), expected.as_slice(), "{}", name_of(entry));
        assert_valid_golden_packet(&built);
        assert!(parse_ch9329_packet(&built).is_ok(), "{}", name_of(entry));
    }

    let entries = input["mouse_abs"].as_array().expect("mouse_abs array");
    let center = entries
        .iter()
        .find(|entry| name_of(entry) == "center_left_click")
        .expect("center_left_click fixture");
    let mut mouse = MouseState::new();
    mouse.set_button(mouse_buttons::LEFT, true);
    let viewport = Viewport::new(960.0, 540.0, 1920.0, 1080.0, 1920.0, 1080.0);
    let packet = mouse.absolute_packet(&viewport, 0).unwrap();
    assert_eq!(packet.as_slice(), hex_bytes(&center["packet"]).as_slice());

    let entries = input["mouse_rel"].as_array().expect("mouse_rel array");
    let move_case = entries
        .iter()
        .find(|entry| name_of(entry) == "move_50_-30")
        .expect("move_50_-30 fixture");
    let mut mouse = MouseState::new();
    mouse.set_button(mouse_buttons::NONE, false);
    let packets = mouse.relative_packets(50, -30, 0).unwrap();
    assert_eq!(packets.len(), 1);
    assert_eq!(
        packets[0].as_slice(),
        hex_bytes(&move_case["packet"]).as_slice()
    );
}

#[test]
fn golden_media_and_apple_fn_packets_match_fixture() {
    let input = fixture("input_golden.json");

    for entry in input["media"].as_array().expect("media array") {
        let report_id = u8_field(entry, "report_id");
        let bitmap = hex_bytes(&entry["bitmap"]);
        assert_eq!(bitmap.len(), 3);
        let expected = hex_bytes(&entry["packet"]);
        let built = build_media(report_id, [bitmap[0], bitmap[1], bitmap[2]]).expect("media");
        assert_eq!(built.as_slice(), expected.as_slice(), "{}", name_of(entry));
        assert_eq!(
            media_packet(report_id, [bitmap[0], bitmap[1], bitmap[2]])
                .unwrap()
                .as_slice(),
            expected.as_slice()
        );
        assert_valid_golden_packet(&built);
        assert!(parse_ch9329_packet(&built).is_ok(), "{}", name_of(entry));

        let mut state = MediaState::new(report_id);
        state.set_bitmap([bitmap[0], bitmap[1], bitmap[2]]);
        assert_eq!(state.packet().unwrap().as_slice(), expected.as_slice());
    }

    for entry in input["apple_fn"].as_array().expect("apple_fn array") {
        let bitmap = u8_field(entry, "bitmap");
        let expected = hex_bytes(&entry["packet"]);
        let built = build_apple_fn(bitmap).expect("apple fn");
        assert_eq!(built.as_slice(), expected.as_slice(), "{}", name_of(entry));
        assert_eq!(
            apple_fn_packet(bitmap).unwrap().as_slice(),
            expected.as_slice()
        );
        assert_valid_golden_packet(&built);
        assert!(parse_ch9329_packet(&built).is_ok(), "{}", name_of(entry));

        let mut state = AppleFnState::new();
        for bit in 0..8 {
            let bit_mask = 1u8 << bit;
            if bitmap & bit_mask != 0 {
                state.set(bit_mask, true);
            }
        }
        assert_eq!(state.bitmap(), bitmap);
        assert_eq!(state.packet().unwrap().as_slice(), expected.as_slice());
    }

    let mut apple = AppleFnState::new();
    apple.set(
        apple_fn_bits::BRIGHTNESS_DOWN | apple_fn_bits::MISSION_CONTROL,
        true,
    );
    assert_eq!(apple.bitmap(), 0x05);
    apple.release_all();
    assert_eq!(apple.bitmap(), 0);
}
