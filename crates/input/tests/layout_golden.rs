//! Golden fixture tests for target keyboard layout mapping:
//! logical keys / characters from host events must resolve to the exact
//! CH9329 keyboard reports for US, DE, FR, UK and JP layouts.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use openterface_kvm_essential_core::input::{build_keyboard, keyboard_flags, modifiers};
use openterface_kvm_essential_input::{
    HostModifiers, InputPacket, InputRouter, LayoutCatalog, LayoutKeyInput, ModifierSnapshot,
    PasteJob, PhysicalKey, PASTE_KEY_GAP, PASTE_KEY_HOLD,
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

fn keyboard_bytes(packet: &InputPacket) -> &[u8] {
    match packet {
        InputPacket::Keyboard(bytes) => bytes.as_slice(),
        other => panic!("expected keyboard packet, got {}", other.kind()),
    }
}

fn modifier_flags(value: &Value) -> (ModifierSnapshot, HostModifiers) {
    let mut snapshot = ModifierSnapshot::default();
    for flag in value.as_array().expect("modifier flag array") {
        match flag.as_str().expect("modifier flag string") {
            "ctrl" => snapshot.ctrl = true,
            "shift" => snapshot.shift = true,
            "alt" => snapshot.alt = true,
            "gui" => snapshot.gui = true,
            other => panic!("unknown modifier flag {other}"),
        }
    }
    let host = HostModifiers {
        ctrl: snapshot.ctrl,
        shift: snapshot.shift,
        alt: snapshot.alt,
        gui: snapshot.gui,
    };
    (snapshot, host)
}

#[test]
fn layout_press_and_release_packets_match_golden() {
    let golden = fixture("layout_golden.json");
    let all_release = hex_bytes(&golden["all_release"]);
    let entries = golden["press"].as_array().expect("press entries");
    assert!(!entries.is_empty());
    let catalog = LayoutCatalog::builtin();

    for entry in entries {
        let name = entry["name"].as_str().expect("entry name");
        let layout_id = entry["layout"].as_str().expect("entry layout");
        let layout = catalog
            .get(layout_id)
            .unwrap_or_else(|| panic!("{name}: layout {layout_id}"))
            .clone();
        let mut router = InputRouter::with_layout(layout);

        let (sync_snapshot, _) = modifier_flags(&entry["sync_modifiers"]);
        if !entry["sync_modifiers"].as_array().unwrap().is_empty() {
            router
                .sync_modifiers(sync_snapshot)
                .unwrap_or_else(|e| panic!("{name}: sync modifiers: {e}"));
        }
        let (_, host_modifiers) = modifier_flags(&entry["host_modifiers"]);
        let logical_key = entry["logical_key"].as_str();
        let text = entry["text"]
            .as_str()
            .map(|text| text.chars().next().expect("single char text"));

        let input = LayoutKeyInput {
            key: PhysicalKey::KeyA,
            logical_key,
            text,
            pressed: true,
            repeat: false,
            host_modifiers,
        };
        let packet = router
            .handle_layout_key(input)
            .unwrap_or_else(|e| panic!("{name}: press: {e}"))
            .unwrap_or_else(|| panic!("{name}: press produced no packet"));
        let bytes = keyboard_bytes(&packet);
        assert_eq!(
            bytes,
            hex_bytes(&entry["packet"]).as_slice(),
            "{name}: press packet"
        );

        // Releasing the same physical key clears the key and any auto-injected
        // Shift/AltGr; synced host modifiers stay held.
        let release = router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, false))
            .unwrap_or_else(|e| panic!("{name}: release: {e}"))
            .unwrap_or_else(|| panic!("{name}: release produced no packet"));
        let expected_release = if entry["sync_modifiers"].as_array().unwrap().is_empty() {
            all_release.clone()
        } else {
            build_keyboard(sync_snapshot.bits(), &[], keyboard_flags::NONE)
                .unwrap()
                .to_vec()
        };
        assert_eq!(
            keyboard_bytes(&release),
            expected_release.as_slice(),
            "{name}: release packet"
        );
        assert_eq!(
            router.keyboard().modifiers(),
            sync_snapshot.bits(),
            "{name}: only host modifiers remain"
        );
        assert!(
            router.keyboard().pressed_keys().is_empty(),
            "{name}: keys cleared"
        );
    }
}

#[test]
fn layout_sequence_holds_multiple_keys_and_clears_auto_modifiers() {
    let golden = fixture("layout_golden.json");
    let all_release = hex_bytes(&golden["all_release"]);
    let catalog = LayoutCatalog::builtin();
    let de = catalog.get("qwertz_de").expect("german layout").clone();
    let mut router = InputRouter::with_layout(de);

    // '@' injects AltGr, 'ä' does not: holding both keeps RALT until '@' is
    // released, and the remaining key keeps its own report.
    let packet = router
        .handle_layout_key(
            LayoutKeyInput::new(PhysicalKey::KeyQ, true)
                .with_logical_key("Key_Q")
                .with_text('@'),
        )
        .unwrap()
        .expect("press @");
    assert_eq!(
        keyboard_bytes(&packet),
        &build_keyboard(modifiers::RALT, &[0x14], keyboard_flags::NONE).unwrap()
    );

    let packet = router
        .handle_layout_key(
            LayoutKeyInput::new(PhysicalKey::KeyA, true)
                .with_logical_key("Key_A")
                .with_text('ä'),
        )
        .unwrap()
        .expect("press ä");
    assert_eq!(
        keyboard_bytes(&packet),
        &build_keyboard(modifiers::RALT, &[0x14, 0x34], keyboard_flags::NONE).unwrap()
    );

    let packet = router
        .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyQ, false))
        .unwrap()
        .expect("release @");
    assert_eq!(
        keyboard_bytes(&packet),
        &build_keyboard(0, &[0x34], keyboard_flags::NONE).unwrap()
    );

    let packet = router
        .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, false))
        .unwrap()
        .expect("release ä");
    assert_eq!(keyboard_bytes(&packet), all_release.as_slice());
}

#[test]
fn layout_switch_emits_golden_all_release_before_new_mapping() {
    let golden = fixture("layout_golden.json");
    let all_release = hex_bytes(&golden["all_release"]);
    let catalog = LayoutCatalog::builtin();
    let mut router =
        InputRouter::with_layout(catalog.get("qwertz_de").expect("german layout").clone());

    router
        .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyQ, true).with_text('@'))
        .unwrap()
        .expect("press @");
    let packets = router
        .set_layout(catalog.get("qwerty_us").expect("us layout").clone())
        .unwrap();
    assert_eq!(packets.len(), 2);
    assert_eq!(keyboard_bytes(&packets[0]), all_release.as_slice());
    assert_eq!(packets[1].kind(), "mouse_abs");
    assert_eq!(router.layout().id, "qwerty_us");
    assert_eq!(router.keyboard().modifiers(), 0);
    assert!(router.keyboard().pressed_keys().is_empty());

    // After switching, US mapping applies (`!` is Shift+1, no AltGr).
    let packet = router
        .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyQ, true).with_text('!'))
        .unwrap()
        .expect("press !");
    assert_eq!(
        keyboard_bytes(&packet),
        &build_keyboard(modifiers::LSHIFT, &[0x1E], keyboard_flags::NONE).unwrap()
    );
}

#[test]
fn egui_logical_key_names_resolve_through_layout_tables() {
    let catalog = LayoutCatalog::builtin();
    let de = catalog.get("qwertz_de").expect("german layout").clone();
    let cases: [(&str, u8, u8); 9] = [
        // egui `Key::name()` → German target mapping.
        ("Enter", 0, 0x28),
        ("Space", 0, 0x2C),
        ("Left", 0, 0x50),
        ("F1", 0, 0x3A),
        ("Equals", modifiers::LSHIFT, 0x27),
        ("OpenBracket", modifiers::RALT, 0x25),
        ("Semicolon", modifiers::LSHIFT, 0x36),
        ("CloseBracket", modifiers::RALT, 0x26),
        ("Minus", 0, 0x38),
    ];
    for (name, expected_modifiers, expected_usage) in cases {
        let mut router = InputRouter::with_layout(de.clone());
        let packet = router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, true).with_logical_key(name))
            .unwrap()
            .unwrap_or_else(|| panic!("{name}: expected a packet"));
        let bytes = keyboard_bytes(&packet);
        assert_eq!(
            (bytes[5], bytes[7]),
            (expected_modifiers, expected_usage),
            "{name}"
        );
    }
}

#[test]
fn layout_paste_packets_match_golden() {
    let golden = fixture("layout_golden.json");
    let entries = golden["paste"].as_array().expect("paste entries");
    assert!(!entries.is_empty());
    let catalog = LayoutCatalog::builtin();
    let hold_ms = PASTE_KEY_HOLD.as_millis() as u64;
    let gap_ms = PASTE_KEY_GAP.as_millis() as u64;

    for entry in entries {
        let name = entry["name"].as_str().expect("entry name");
        let layout_id = entry["layout"].as_str().expect("entry layout");
        let layout = catalog
            .get(layout_id)
            .unwrap_or_else(|| panic!("{name}: layout {layout_id}"));
        let text = entry["text"].as_str().expect("text");
        let flags = u8::try_from(entry["flags"].as_u64().expect("flags")).expect("u8 flags");
        let expected: Vec<Vec<u8>> = entry["packets"]
            .as_array()
            .expect("packet list")
            .iter()
            .map(hex_bytes)
            .collect();

        let t0 = Instant::now();
        let mut job = PasteJob::with_layout(text, layout, flags, t0);
        let progress = job.progress();
        assert_eq!(
            progress.total_chars,
            entry["total_chars"].as_u64().unwrap() as usize,
            "{name}: total_chars"
        );
        assert_eq!(
            progress.total_steps,
            entry["total_steps"].as_u64().unwrap() as usize,
            "{name}: total_steps"
        );
        assert_eq!(
            progress.skipped_chars,
            entry["skipped_chars"].as_u64().unwrap() as usize,
            "{name}: skipped_chars"
        );

        // Drive the job with the fixed press -> hold -> release -> gap cadence:
        // report k is emitted at t0 + (k/2)*(hold+gap) plus `hold` for releases.
        let mut emitted = Vec::with_capacity(expected.len());
        for k in 0..expected.len() {
            let cycle = (k as u64 / 2) * (hold_ms + gap_ms);
            let at = t0 + Duration::from_millis(cycle + if k % 2 == 1 { hold_ms } else { 0 });
            if k % 2 == 0 {
                // Nothing may be emitted one millisecond before the press.
                let early = at - Duration::from_millis(1);
                if early >= t0 {
                    assert_eq!(job.poll(early), None, "{name}: early report at {k}");
                }
            }
            let packet = job
                .poll(at)
                .unwrap_or_else(|| panic!("{name}: missing report {k}"));
            emitted.push(packet.to_vec());
        }
        assert_eq!(emitted, expected, "{name}: packet sequence");
        assert!(job.is_finished(), "{name}: finished flag");
        let progress = job.progress();
        assert_eq!(
            progress.typed_chars, progress.total_chars,
            "{name}: typed_chars"
        );
        assert_eq!(
            progress.steps_sent, progress.total_steps,
            "{name}: steps_sent"
        );
        assert_eq!(progress.ratio(), 1.0, "{name}: ratio");
    }
}
