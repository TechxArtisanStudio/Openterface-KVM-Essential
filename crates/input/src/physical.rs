//! Host physical key → HID usage table (US layout) and modifier bits.
//!
//! The key identifiers mirror W3C `KeyboardEvent.code` / winit `KeyCode`
//! names (`KeyA`, `Digit1`, `ControlLeft`, `NumpadEnter`, ...), so a window
//! backend only needs a thin lookup to reach [`PhysicalKey`].
//!
//! Only the US layout is built in. Non-US layouts from the Qt host
//! (`../Openterface_QT/config/keyboards/*.json`, loaded by
//! `KeyboardLayouts.cpp` as a `key_map` of W3C code names → HID usage, e.g.
//! `"Key_A": "0x04"`, `"Key_Exclam": "0x1E"`) are a documented extension
//! point: replace [`PhysicalKey::hid_usage`] with a per-layout table while
//! keeping every caller in this crate unchanged.

use openterface_kvm_essential_core::input::modifiers;

macro_rules! physical_keys {
    ($( $variant:ident => $label:literal, $usage:expr );* $(;)?) => {
        /// A physical key position, independent of the active OS layout.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum PhysicalKey {
            $( $variant, )*
        }

        impl PhysicalKey {
            /// W3C `KeyboardEvent.code` style name (also winit `KeyCode` name).
            pub fn label(self) -> &'static str {
                match self {
                    $( Self::$variant => $label, )*
                }
            }

            /// US-layout HID usage code (HID usage page 0x07), or `None` for
            /// modifier keys (encoded in the report's modifier byte instead)
            /// and keys this table does not map.
            pub fn hid_usage(self) -> Option<u8> {
                match self {
                    $( Self::$variant => $usage, )*
                }
            }
        }
    };
}

physical_keys! {
    // Letters
    KeyA => "KeyA", Some(0x04);
    KeyB => "KeyB", Some(0x05);
    KeyC => "KeyC", Some(0x06);
    KeyD => "KeyD", Some(0x07);
    KeyE => "KeyE", Some(0x08);
    KeyF => "KeyF", Some(0x09);
    KeyG => "KeyG", Some(0x0A);
    KeyH => "KeyH", Some(0x0B);
    KeyI => "KeyI", Some(0x0C);
    KeyJ => "KeyJ", Some(0x0D);
    KeyK => "KeyK", Some(0x0E);
    KeyL => "KeyL", Some(0x0F);
    KeyM => "KeyM", Some(0x10);
    KeyN => "KeyN", Some(0x11);
    KeyO => "KeyO", Some(0x12);
    KeyP => "KeyP", Some(0x13);
    KeyQ => "KeyQ", Some(0x14);
    KeyR => "KeyR", Some(0x15);
    KeyS => "KeyS", Some(0x16);
    KeyT => "KeyT", Some(0x17);
    KeyU => "KeyU", Some(0x18);
    KeyV => "KeyV", Some(0x19);
    KeyW => "KeyW", Some(0x1A);
    KeyX => "KeyX", Some(0x1B);
    KeyY => "KeyY", Some(0x1C);
    KeyZ => "KeyZ", Some(0x1D);

    // Digit row (US positions)
    Digit1 => "Digit1", Some(0x1E);
    Digit2 => "Digit2", Some(0x1F);
    Digit3 => "Digit3", Some(0x20);
    Digit4 => "Digit4", Some(0x21);
    Digit5 => "Digit5", Some(0x22);
    Digit6 => "Digit6", Some(0x23);
    Digit7 => "Digit7", Some(0x24);
    Digit8 => "Digit8", Some(0x25);
    Digit9 => "Digit9", Some(0x26);
    Digit0 => "Digit0", Some(0x27);

    // Editing / whitespace
    Enter => "Enter", Some(0x28);
    Escape => "Escape", Some(0x29);
    Backspace => "Backspace", Some(0x2A);
    Tab => "Tab", Some(0x2B);
    Space => "Space", Some(0x2C);

    // US punctuation
    Minus => "Minus", Some(0x2D);
    Equal => "Equal", Some(0x2E);
    BracketLeft => "BracketLeft", Some(0x2F);
    BracketRight => "BracketRight", Some(0x30);
    Backslash => "Backslash", Some(0x31);
    Semicolon => "Semicolon", Some(0x33);
    Quote => "Quote", Some(0x34);
    Backquote => "Backquote", Some(0x35);
    Comma => "Comma", Some(0x36);
    Period => "Period", Some(0x37);
    Slash => "Slash", Some(0x38);
    CapsLock => "CapsLock", Some(0x39);

    // Function row
    F1 => "F1", Some(0x3A);
    F2 => "F2", Some(0x3B);
    F3 => "F3", Some(0x3C);
    F4 => "F4", Some(0x3D);
    F5 => "F5", Some(0x3E);
    F6 => "F6", Some(0x3F);
    F7 => "F7", Some(0x40);
    F8 => "F8", Some(0x41);
    F9 => "F9", Some(0x42);
    F10 => "F10", Some(0x43);
    F11 => "F11", Some(0x44);
    F12 => "F12", Some(0x45);
    F13 => "F13", Some(0x68);
    F14 => "F14", Some(0x69);
    F15 => "F15", Some(0x6A);
    F16 => "F16", Some(0x6B);
    F17 => "F17", Some(0x6C);
    F18 => "F18", Some(0x6D);
    F19 => "F19", Some(0x6E);
    F20 => "F20", Some(0x6F);
    F21 => "F21", Some(0x70);
    F22 => "F22", Some(0x71);
    F23 => "F23", Some(0x72);
    F24 => "F24", Some(0x73);

    // System / navigation
    PrintScreen => "PrintScreen", Some(0x46);
    ScrollLock => "ScrollLock", Some(0x47);
    Pause => "Pause", Some(0x48);
    Insert => "Insert", Some(0x49);
    Home => "Home", Some(0x4A);
    PageUp => "PageUp", Some(0x4B);
    Delete => "Delete", Some(0x4C);
    End => "End", Some(0x4D);
    PageDown => "PageDown", Some(0x4E);
    ArrowRight => "ArrowRight", Some(0x4F);
    ArrowLeft => "ArrowLeft", Some(0x50);
    ArrowDown => "ArrowDown", Some(0x51);
    ArrowUp => "ArrowUp", Some(0x52);

    // Numpad
    NumLock => "NumLock", Some(0x53);
    NumpadDivide => "NumpadDivide", Some(0x54);
    NumpadMultiply => "NumpadMultiply", Some(0x55);
    NumpadSubtract => "NumpadSubtract", Some(0x56);
    NumpadAdd => "NumpadAdd", Some(0x57);
    NumpadEnter => "NumpadEnter", Some(0x58);
    Numpad1 => "Numpad1", Some(0x59);
    Numpad2 => "Numpad2", Some(0x5A);
    Numpad3 => "Numpad3", Some(0x5B);
    Numpad4 => "Numpad4", Some(0x5C);
    Numpad5 => "Numpad5", Some(0x5D);
    Numpad6 => "Numpad6", Some(0x5E);
    Numpad7 => "Numpad7", Some(0x5F);
    Numpad8 => "Numpad8", Some(0x60);
    Numpad9 => "Numpad9", Some(0x61);
    Numpad0 => "Numpad0", Some(0x62);
    NumpadDecimal => "NumpadDecimal", Some(0x63);
    NumpadEqual => "NumpadEqual", Some(0x67);

    // International / system (US table keeps the positional usages)
    IntlBackslash => "IntlBackslash", Some(0x64);
    ContextMenu => "ContextMenu", Some(0x65);
    Power => "Power", Some(0x66);
    IntlRo => "IntlRo", Some(0x87);
    IntlYen => "IntlYen", Some(0x89);

    // Modifiers (encoded in the modifier byte, not in the 6 key slots)
    ControlLeft => "ControlLeft", None;
    ShiftLeft => "ShiftLeft", None;
    AltLeft => "AltLeft", None;
    MetaLeft => "MetaLeft", None;
    ControlRight => "ControlRight", None;
    ShiftRight => "ShiftRight", None;
    AltRight => "AltRight", None;
    MetaRight => "MetaRight", None;
}

/// Modifier keys in a stable order (useful for table-driven tests).
pub const MODIFIER_KEYS: [PhysicalKey; 8] = [
    PhysicalKey::ControlLeft,
    PhysicalKey::ShiftLeft,
    PhysicalKey::AltLeft,
    PhysicalKey::MetaLeft,
    PhysicalKey::ControlRight,
    PhysicalKey::ShiftRight,
    PhysicalKey::AltRight,
    PhysicalKey::MetaRight,
];

/// Modifier bit (`modifiers::*`) for a modifier key, `None` for other keys.
///
/// macOS reports Command as `MetaLeft`/`MetaRight`, so macOS Command maps to
/// the GUI bits (`LGUI`/`RGUI`) without any platform-specific branch.
pub fn modifier_bit(key: PhysicalKey) -> Option<u8> {
    match key {
        PhysicalKey::ControlLeft => Some(modifiers::LCTRL),
        PhysicalKey::ShiftLeft => Some(modifiers::LSHIFT),
        PhysicalKey::AltLeft => Some(modifiers::LALT),
        PhysicalKey::MetaLeft => Some(modifiers::LGUI),
        PhysicalKey::ControlRight => Some(modifiers::RCTRL),
        PhysicalKey::ShiftRight => Some(modifiers::RSHIFT),
        PhysicalKey::AltRight => Some(modifiers::RALT),
        PhysicalKey::MetaRight => Some(modifiers::RGUI),
        _ => None,
    }
}

/// True for keys that set a modifier bit instead of occupying a key slot.
pub fn is_modifier(key: PhysicalKey) -> bool {
    modifier_bit(key).is_some()
}

/// US-layout HID usage for a physical key.
pub fn hid_usage(key: PhysicalKey) -> Option<u8> {
    key.hid_usage()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_and_digits_follow_hid_usage_order() {
        let letters = [
            PhysicalKey::KeyA,
            PhysicalKey::KeyB,
            PhysicalKey::KeyC,
            PhysicalKey::KeyD,
            PhysicalKey::KeyE,
            PhysicalKey::KeyF,
            PhysicalKey::KeyG,
            PhysicalKey::KeyH,
            PhysicalKey::KeyI,
            PhysicalKey::KeyJ,
            PhysicalKey::KeyK,
            PhysicalKey::KeyL,
            PhysicalKey::KeyM,
            PhysicalKey::KeyN,
            PhysicalKey::KeyO,
            PhysicalKey::KeyP,
            PhysicalKey::KeyQ,
            PhysicalKey::KeyR,
            PhysicalKey::KeyS,
            PhysicalKey::KeyT,
            PhysicalKey::KeyU,
            PhysicalKey::KeyV,
            PhysicalKey::KeyW,
            PhysicalKey::KeyX,
            PhysicalKey::KeyY,
            PhysicalKey::KeyZ,
        ];
        for (index, key) in letters.iter().enumerate() {
            assert_eq!(hid_usage(*key), Some(0x04 + index as u8), "{}", key.label());
        }

        let digits = [
            (PhysicalKey::Digit1, 0x1E),
            (PhysicalKey::Digit2, 0x1F),
            (PhysicalKey::Digit3, 0x20),
            (PhysicalKey::Digit4, 0x21),
            (PhysicalKey::Digit5, 0x22),
            (PhysicalKey::Digit6, 0x23),
            (PhysicalKey::Digit7, 0x24),
            (PhysicalKey::Digit8, 0x25),
            (PhysicalKey::Digit9, 0x26),
            (PhysicalKey::Digit0, 0x27),
        ];
        for (key, usage) in digits {
            assert_eq!(hid_usage(key), Some(usage), "{}", key.label());
        }
    }

    #[test]
    fn punctuation_navigation_and_numpad_usages_match_core_name_table() {
        for (key, name, expected) in [
            (PhysicalKey::Enter, "Enter", 0x28),
            (PhysicalKey::Escape, "Escape", 0x29),
            (PhysicalKey::Backspace, "Backspace", 0x2A),
            (PhysicalKey::Tab, "Tab", 0x2B),
            (PhysicalKey::Space, "Space", 0x2C),
            (PhysicalKey::Minus, "Minus", 0x2D),
            (PhysicalKey::Equal, "Equal", 0x2E),
            (PhysicalKey::BracketLeft, "BracketLeft", 0x2F),
            (PhysicalKey::Backslash, "Backslash", 0x31),
            (PhysicalKey::Semicolon, "Semicolon", 0x33),
            (PhysicalKey::Quote, "Quote", 0x34),
            (PhysicalKey::Backquote, "Backquote", 0x35),
            (PhysicalKey::Comma, "Comma", 0x36),
            (PhysicalKey::Period, "Period", 0x37),
            (PhysicalKey::Slash, "Slash", 0x38),
            (PhysicalKey::CapsLock, "Caps", 0x39),
            (PhysicalKey::F1, "F1", 0x3A),
            (PhysicalKey::F12, "F12", 0x45),
            (PhysicalKey::PrintScreen, "PrtSc", 0x46),
            (PhysicalKey::ScrollLock, "ScrollLock", 0x47),
            (PhysicalKey::Pause, "Pause", 0x48),
            (PhysicalKey::Insert, "Insert", 0x49),
            (PhysicalKey::Home, "Home", 0x4A),
            (PhysicalKey::PageUp, "PageUp", 0x4B),
            (PhysicalKey::Delete, "Delete", 0x4C),
            (PhysicalKey::End, "End", 0x4D),
            (PhysicalKey::PageDown, "PageDown", 0x4E),
            (PhysicalKey::ArrowRight, "Right", 0x4F),
            (PhysicalKey::ArrowLeft, "Left", 0x50),
            (PhysicalKey::ArrowDown, "Down", 0x51),
            (PhysicalKey::ArrowUp, "Up", 0x52),
            (PhysicalKey::NumLock, "NumLock", 0x53),
            (PhysicalKey::NumpadDivide, "NumpadSlash", 0x54),
            (PhysicalKey::NumpadMultiply, "NumpadAsterisk", 0x55),
            (PhysicalKey::NumpadSubtract, "NumpadMinus", 0x56),
            (PhysicalKey::NumpadAdd, "NumpadPlus", 0x57),
            (PhysicalKey::NumpadEnter, "NumpadEnter", 0x58),
            (PhysicalKey::Numpad1, "Numpad1", 0x59),
            (PhysicalKey::Numpad0, "Numpad0", 0x62),
            (PhysicalKey::NumpadDecimal, "NumpadDot", 0x63),
            (PhysicalKey::NumpadEqual, "NumpadEquals", 0x67),
        ] {
            assert_eq!(hid_usage(key), Some(expected), "{}", key.label());
            // Rust table and Core C lookup must stay byte-identical.
            assert_eq!(
                openterface_kvm_essential_core::input::hid_code_from_name(name),
                Some(expected),
                "Core lookup for {name}"
            );
        }
    }

    #[test]
    fn modifiers_map_to_left_and_right_bits_with_command_as_gui() {
        let expected = [
            (PhysicalKey::ControlLeft, modifiers::LCTRL),
            (PhysicalKey::ShiftLeft, modifiers::LSHIFT),
            (PhysicalKey::AltLeft, modifiers::LALT),
            (PhysicalKey::MetaLeft, modifiers::LGUI),
            (PhysicalKey::ControlRight, modifiers::RCTRL),
            (PhysicalKey::ShiftRight, modifiers::RSHIFT),
            (PhysicalKey::AltRight, modifiers::RALT),
            (PhysicalKey::MetaRight, modifiers::RGUI),
        ];
        for (key, bit) in expected {
            assert_eq!(modifier_bit(key), Some(bit), "{}", key.label());
            assert!(is_modifier(key));
            assert_eq!(hid_usage(key), None);
        }
        assert_eq!(modifier_bit(PhysicalKey::KeyA), None);
        assert!(!is_modifier(PhysicalKey::KeyA));
        assert_eq!(MODIFIER_KEYS.len(), 8);
        // Every modifier bit is unique and covers all 8 modifier bits.
        let all = MODIFIER_KEYS
            .iter()
            .fold(0u8, |acc, key| acc | modifier_bit(*key).unwrap());
        assert_eq!(all, 0xFF);
    }

    #[test]
    fn labels_use_w3c_code_names() {
        assert_eq!(PhysicalKey::KeyA.label(), "KeyA");
        assert_eq!(PhysicalKey::Digit1.label(), "Digit1");
        assert_eq!(PhysicalKey::ControlLeft.label(), "ControlLeft");
        assert_eq!(PhysicalKey::NumpadEnter.label(), "NumpadEnter");
        assert_eq!(PhysicalKey::MetaRight.label(), "MetaRight");
    }
}
