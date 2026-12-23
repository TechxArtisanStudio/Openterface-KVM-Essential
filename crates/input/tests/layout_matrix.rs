//! XKB-derived regression matrix for all built-in target keyboard layouts.
//!
//! `tests/fixtures/layout_key_matrix.txt` is generated from the XKB reference
//! definitions (`us/basic`, `gb/basic`, `de/basic`, `fr/basic`, `be/basic`,
//! `ch/basic`, `ch/fr`, `dk/basic`, `se/basic`, `no/basic`, `fi/kotoistus`,
//! `es/basic`, `it/basic`, `jp/106`) and pins, for every layout, the HID usage
//! and Shift/AltGr modifier bits produced for digits, ASCII punctuation, the
//! Euro sign and language-specific characters.
//!
//! The Japanese `¥` row follows the Windows / OADG109A `Key_Yen` convention
//! (`0x89`), which differs from XKB `jp/106` (`AE13 = [backslash, bar]`).

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::PathBuf;

use openterface_kvm_essential_core::input::modifiers;
use openterface_kvm_essential_input::{HostModifiers, KeyboardLayout, LayoutCatalog, ResolvedStep};

fn resolved_vec(layout: &KeyboardLayout, ch: char) -> Option<Vec<ResolvedStep>> {
    layout
        .steps_for_char(ch)
        .map(|steps| steps.as_slice().to_vec())
}

const LAYOUT_IDS: [&str; 14] = [
    "azerty_be",
    "azerty_ch_fr",
    "azerty_fr",
    "japanese",
    "qwerty_dk",
    "qwerty_es",
    "qwerty_fi",
    "qwerty_it",
    "qwerty_no",
    "qwerty_se",
    "qwerty_uk",
    "qwerty_us",
    "qwertz_ch",
    "qwertz_de",
];

fn matrix_text() -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../tests/fixtures/layout_key_matrix.txt");
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

fn catalog() -> LayoutCatalog {
    LayoutCatalog::builtin()
}

#[test]
fn xkb_character_matrix_matches_all_builtin_layouts() {
    let catalog = catalog();
    let mut seen = BTreeSet::new();
    let mut rows = 0usize;

    for (line_no, raw) in matrix_text().lines().enumerate() {
        let line = raw.trim_end();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        assert_eq!(cols.len(), 5, "line {}: expected 5 columns", line_no + 1);
        let (id, ch_str, key_name, usage_hex, mods_hex) =
            (cols[0], cols[1], cols[2], cols[3], cols[4]);
        let mut chars = ch_str.chars();
        let ch = chars
            .next()
            .unwrap_or_else(|| panic!("line {}: empty char column", line_no + 1));
        assert!(
            chars.next().is_none(),
            "line {}: char column must be one scalar",
            line_no + 1
        );
        let usage = u8::from_str_radix(usage_hex, 16)
            .unwrap_or_else(|e| panic!("line {}: bad usage {usage_hex:?}: {e}", line_no + 1));
        let mods = u8::from_str_radix(mods_hex, 16)
            .unwrap_or_else(|e| panic!("line {}: bad mods {mods_hex:?}: {e}", line_no + 1));
        let layout = catalog
            .get(id)
            .unwrap_or_else(|| panic!("line {}: unknown layout {id}", line_no + 1));
        seen.insert(id.to_string());
        rows += 1;

        assert_eq!(
            layout.key_usage(key_name),
            Some(usage),
            "{id}: key_map[{key_name}] usage"
        );

        let steps = layout
            .steps_for_char(ch)
            .unwrap_or_else(|| panic!("{id}: missing char {ch:?}"));
        assert!(
            !steps.is_empty() && steps.len() <= 2,
            "{id}: {ch:?} should resolve to one physical step plus at most one dead-key commit step"
        );
        assert_eq!(steps[0].usage, usage, "{id}: {ch:?} usage via {key_name}");
        assert_eq!(
            steps[0].modifiers, mods,
            "{id}: {ch:?} modifiers via {key_name}"
        );

        if steps.len() == 1 {
            let expected_bits = (if layout.need_shift_keys.contains(&ch) {
                modifiers::LSHIFT
            } else {
                0
            }) | (if layout.need_altgr_keys.contains(&ch) {
                modifiers::RALT
            } else {
                0
            });
            assert_eq!(
                mods, expected_bits,
                "{id}: {ch:?} modifier sets disagree with steps_for_char"
            );
        } else {
            // A standalone dead-key character commits literally with Space or
            // by repeating the same dead key (Compose dead+dead -> spacing
            // accent). The commit step never carries character-level modifiers.
            assert!(
                !layout.need_shift_keys.contains(&ch) && !layout.need_altgr_keys.contains(&ch),
                "{id}: {ch:?} multi-step mapping must not carry char-level modifiers"
            );
            let space_usage = layout
                .key_usage("Key_Space")
                .unwrap_or_else(|| panic!("{id}: missing Key_Space"));
            let space_commit = steps[1].usage == space_usage && steps[1].modifiers == 0;
            let repeat_commit = steps[1] == steps[0];
            assert!(
                space_commit || repeat_commit,
                "{id}: {ch:?} second step must commit the dead key (got {:?})",
                steps[1]
            );
        }
    }

    assert!(
        rows >= 700,
        "matrix should cover all layouts exhaustively, got {rows} rows"
    );
    let expected: BTreeSet<String> = LAYOUT_IDS.iter().map(|s| s.to_string()).collect();
    assert_eq!(seen, expected, "matrix must cover every built-in layout");
}

#[test]
fn builtin_layouts_cover_printable_ascii_and_self_consistent_tables() {
    for layout in catalog().layouts() {
        let usages: HashSet<u8> = layout.key_map.values().copied().collect();

        // Every built-in layout must be able to paste all printable ASCII.
        // Dead-key accent punctuation stays ASCII: a second step commits the
        // standalone spacing character (Space or the same dead key twice).
        let space_usage = layout
            .key_usage("Key_Space")
            .unwrap_or_else(|| panic!("{}: missing Key_Space", layout.id));
        for code in 0x20u8..=0x7E {
            let ch = code as char;
            let steps = layout
                .steps_for_char(ch)
                .unwrap_or_else(|| panic!("{}: missing printable ASCII {ch:?}", layout.id));
            assert!(
                !steps.is_empty() && steps.len() <= 2,
                "{}: ASCII {ch:?} has unexpected step count {}",
                layout.id,
                steps.len()
            );
            for step in &steps {
                assert!(
                    usages.contains(&step.usage),
                    "{}: ASCII {ch:?} usage {:#04x} missing from key_map",
                    layout.id,
                    step.usage
                );
            }
            if steps.len() == 2 {
                let space_commit = steps[1].usage == space_usage && steps[1].modifiers == 0;
                let repeat_commit = steps[1] == steps[0];
                assert!(
                    space_commit || repeat_commit,
                    "{}: ASCII {ch:?} second step must commit its dead key",
                    layout.id
                );
            }
        }

        // Character-level modifier sets must only name mapped characters.
        for &ch in layout
            .need_shift_keys
            .iter()
            .chain(layout.need_altgr_keys.iter())
        {
            assert!(
                layout.char_mapping.contains_key(&ch),
                "{}: modifier-set char {ch:?} missing from char_mapping",
                layout.id
            );
        }

        for (ch, steps) in &layout.char_mapping {
            assert!(!steps.is_empty(), "{}: empty mapping for {ch:?}", layout.id);
            let resolved = layout
                .steps_for_char(*ch)
                .unwrap_or_else(|| panic!("{}: cannot resolve {ch:?}", layout.id));
            assert_eq!(
                resolved.len(),
                steps.len(),
                "{}: step count mismatch for {ch:?}",
                layout.id
            );

            let single = steps.len() == 1;
            for step in &resolved {
                assert!(
                    usages.contains(&step.usage),
                    "{}: {ch:?} resolves to usage {:#04x} missing from key_map",
                    layout.id,
                    step.usage
                );
                assert_eq!(
                    step.modifiers & !(modifiers::LSHIFT | modifiers::RALT),
                    0,
                    "{}: {ch:?} has unexpected modifier bits {:#04x}",
                    layout.id,
                    step.modifiers
                );
            }

            if single {
                let expected_mods = (if layout.need_shift_keys.contains(ch) {
                    modifiers::LSHIFT
                } else {
                    0
                }) | (if layout.need_altgr_keys.contains(ch) {
                    modifiers::RALT
                } else {
                    0
                });
                assert_eq!(
                    resolved[0].modifiers, expected_mods,
                    "{}: char modifier bits mismatch for {ch:?}",
                    layout.id
                );
            } else {
                // Multi-step (dead-key) mappings encode modifiers on each step.
                assert!(
                    !layout.need_shift_keys.contains(ch) && !layout.need_altgr_keys.contains(ch),
                    "{}: multi-step char {ch:?} must not carry char-level modifiers",
                    layout.id
                );
            }
        }
    }
}

#[test]
fn builtin_layouts_map_letter_rows_and_digit_keys_consistently() {
    let catalog = catalog();
    let digit_row: [(&str, u8); 10] = [
        ("Key_1", 0x1E),
        ("Key_2", 0x1F),
        ("Key_3", 0x20),
        ("Key_4", 0x21),
        ("Key_5", 0x22),
        ("Key_6", 0x23),
        ("Key_7", 0x24),
        ("Key_8", 0x25),
        ("Key_9", 0x26),
        ("Key_0", 0x27),
    ];
    // Distinguishing keys of the QWERTY, QWERTZ and AZERTY physical rows.
    let qwerty: [(&str, u8); 5] = [
        ("Key_Q", 0x14),
        ("Key_W", 0x1A),
        ("Key_A", 0x04),
        ("Key_Y", 0x1C),
        ("Key_Z", 0x1D),
    ];
    let qwertz: [(&str, u8); 5] = [
        ("Key_Q", 0x14),
        ("Key_W", 0x1A),
        ("Key_A", 0x04),
        ("Key_Y", 0x1D),
        ("Key_Z", 0x1C),
    ];
    let azerty: [(&str, u8); 6] = [
        ("Key_Q", 0x04),
        ("Key_W", 0x1D),
        ("Key_A", 0x14),
        ("Key_Y", 0x1C),
        ("Key_Z", 0x1A),
        ("Key_M", 0x33),
    ];

    for layout in catalog.layouts() {
        for (name, usage) in digit_row {
            assert_eq!(
                layout.key_usage(name),
                Some(usage),
                "{}: {name} digit-row usage",
                layout.id
            );
        }
        let letters: &[(&str, u8)] = match layout.id.as_str() {
            "qwertz_de" | "qwertz_ch" | "azerty_ch_fr" => &qwertz,
            "azerty_fr" | "azerty_be" => &azerty,
            _ => &qwerty,
        };
        for (name, usage) in letters {
            assert_eq!(
                layout.key_usage(name),
                Some(*usage),
                "{}: {name} letter-row usage",
                layout.id
            );
        }
    }

    // Japanese-specific keys stay on their JIS usages.
    let jp = catalog.get("japanese").expect("japanese layout");
    assert_eq!(jp.key_usage("Key_Yen"), Some(0x89));
    assert_eq!(jp.key_usage("Key_Henkan"), Some(0x8A));
    assert_eq!(jp.key_usage("Key_Muhenkan"), Some(0x8B));
}

#[test]
fn dead_key_sequences_resolve_to_expected_usage_and_modifiers() {
    let catalog = catalog();
    let cases: &[(&str, char, &[&str])] = &[
        ("azerty_fr", 'â', &["Key_Dead_Circumflex", "Key_A"]),
        ("azerty_fr", 'ê', &["Key_Dead_Circumflex", "Key_E"]),
        ("azerty_fr", 'ë', &["Shift+Key_Dead_Diaeresis", "Key_E"]),
        ("azerty_fr", 'î', &["Key_Dead_Circumflex", "Key_I"]),
        ("azerty_fr", 'ï', &["Shift+Key_Dead_Diaeresis", "Key_I"]),
        ("azerty_fr", 'ô', &["Key_Dead_Circumflex", "Key_O"]),
        ("azerty_fr", 'û', &["Key_Dead_Circumflex", "Key_U"]),
        ("azerty_fr", 'ü', &["Shift+Key_Dead_Diaeresis", "Key_U"]),
        ("azerty_fr", 'ÿ', &["Shift+Key_Dead_Diaeresis", "Key_Y"]),
        (
            "azerty_ch_fr",
            'É',
            &["AltGr+Key_Dead_Acute", "Shift+Key_E"],
        ),
        ("azerty_ch_fr", 'Ö', &["Key_Dead_Diaeresis", "Shift+Key_O"]),
        ("qwerty_es", 'Á', &["Key_Dead_Acute", "Shift+Key_A"]),
        ("qwerty_es", 'É', &["Key_Dead_Acute", "Shift+Key_E"]),
        ("qwerty_es", 'Í', &["Key_Dead_Acute", "Shift+Key_I"]),
        ("qwerty_es", 'Ó', &["Key_Dead_Acute", "Shift+Key_O"]),
        ("qwerty_es", 'Ú', &["Key_Dead_Acute", "Shift+Key_U"]),
        ("qwerty_es", 'á', &["Key_Dead_Acute", "Key_A"]),
        ("qwerty_es", 'é', &["Key_Dead_Acute", "Key_E"]),
        ("qwerty_es", 'í', &["Key_Dead_Acute", "Key_I"]),
        ("qwerty_es", 'ó', &["Key_Dead_Acute", "Key_O"]),
        ("qwerty_es", 'ú', &["Key_Dead_Acute", "Key_U"]),
        ("qwerty_es", 'ü', &["Shift+Key_Dead_Diaeresis", "Key_U"]),
    ];

    for (id, ch, raw_steps) in cases {
        let layout: &KeyboardLayout = catalog
            .get(id)
            .unwrap_or_else(|| panic!("unknown layout {id}"));
        let expected: Vec<ResolvedStep> = raw_steps
            .iter()
            .map(|raw| {
                let mut text = *raw;
                let mut shift = false;
                let mut altgr = false;
                loop {
                    let lower = text.to_ascii_lowercase();
                    if let Some(rest) = lower.strip_prefix("shift+") {
                        shift = true;
                        text = &text[text.len() - rest.len()..];
                    } else if let Some(rest) = lower.strip_prefix("altgr+") {
                        altgr = true;
                        text = &text[text.len() - rest.len()..];
                    } else {
                        break;
                    }
                }
                let usage = layout
                    .key_usage(text)
                    .unwrap_or_else(|| panic!("{id}: unknown key {text}"));
                ResolvedStep {
                    usage,
                    modifiers: (if shift { modifiers::LSHIFT } else { 0 })
                        | (if altgr { modifiers::RALT } else { 0 }),
                }
            })
            .collect();
        assert_eq!(
            resolved_vec(layout, *ch),
            Some(expected),
            "{id}: dead-key sequence for {ch:?}"
        );
    }

    // Dead-key characters themselves stay resolvable as logical keys without
    // character modifiers (egui/key names such as Key_Dead_Circumflex).
    let fr = catalog.get("azerty_fr").expect("fr layout");
    assert_eq!(
        fr.usage_for_logical_key("Key_Dead_Circumflex", HostModifiers::NONE),
        Some(ResolvedStep {
            usage: fr.key_usage("Key_Dead_Circumflex").unwrap(),
            modifiers: 0,
        })
    );
}

#[test]
fn standalone_dead_key_chars_commit_literally_or_are_unsupported() {
    let catalog = catalog();
    let space = |layout: &KeyboardLayout| ResolvedStep {
        usage: layout.key_usage("Key_Space").expect("Key_Space"),
        modifiers: modifiers::NONE,
    };
    let step = |layout: &KeyboardLayout, key: &str, modifiers: u8| ResolvedStep {
        usage: layout
            .key_usage(key)
            .unwrap_or_else(|| panic!("{}: missing key {key}", layout.id)),
        modifiers,
    };

    // Belgian AZERTY: dead key steps followed by Space commit the spacing
    // accent; diaeresis/acute repeat the dead key (Compose dead+dead -> spacing
    // accent) because dead+Space yields quote characters instead.
    let be = catalog.get("azerty_be").expect("azerty_be");
    assert_eq!(
        resolved_vec(be, '`'),
        Some(vec![step(be, "Key_mu", modifiers::RALT), space(be),])
    );
    let diaeresis = resolved_vec(be, '¨').expect("¨");
    assert_eq!(
        diaeresis,
        vec![
            step(be, "Key_AsciiCircum", modifiers::LSHIFT),
            step(be, "Key_AsciiCircum", modifiers::LSHIFT),
        ]
    );

    // Spanish layout: caron/double-acute/ring-above were previously swapped
    // between physical keys. Caron and double acute now land on the right dead
    // keys with a Space commit; ring above/hook/horn have no Compose literal
    // and are reported unsupported instead of typing the wrong character.
    let es = catalog.get("qwerty_es").expect("qwerty_es");
    assert_eq!(
        resolved_vec(es, 'ˇ'),
        Some(vec![
            step(es, "Key_acute", modifiers::LSHIFT | modifiers::RALT),
            space(es),
        ])
    );
    assert_eq!(
        resolved_vec(es, '˝'),
        Some(vec![
            step(es, "Key_Ntilde", modifiers::LSHIFT | modifiers::RALT),
            space(es),
        ])
    );
    assert_eq!(resolved_vec(es, '˚'), None);
    assert_eq!(resolved_vec(es, 'ˀ'), None);
    assert_eq!(resolved_vec(es, 'ˁ'), None);

    // German QWERTZ: dead circumflex commits with Space.
    let de = catalog.get("qwertz_de").expect("qwertz_de");
    assert_eq!(
        resolved_vec(de, '^'),
        Some(vec![
            step(de, "Key_AsciiCircum", modifiers::NONE),
            space(de)
        ])
    );

    // U+02C0/U+02C1/U+02DA have no keyboard-only XKB/Compose literal on any
    // built-in layout, so they must not be advertised as typeable.
    for layout in catalog.layouts() {
        for ch in ['ˀ', 'ˁ', '˚'] {
            assert_eq!(
                resolved_vec(layout, ch),
                None,
                "{}: {ch:?} should be unsupported",
                layout.id
            );
        }
    }
}
