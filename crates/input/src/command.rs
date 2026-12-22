//! Direct-control input commands for MCP and other non-window callers.
//!
//! The preview window translates egui events into [`InputRouter`] calls; the
//! MCP server needs to do the same without a window or pointer events. This
//! module provides the pure pieces:
//!
//! - [`KeyChord`]: parse `"ctrl+shift+s"`, `"alt+F4"`, `"cmd+space"`,
//!   `"ctrl+alt+del"` or a single named key (`"Enter"`, `"shift"`) into HID
//!   modifier bits plus a US physical key, and press/release it through the
//!   router while keeping modifier state consistent.
//! - [`abs_from_pixels`] / [`abs_from_normalized`]: map screenshot pixel or
//!   0..=4096 coordinates into the CH9329 absolute range with clamping.
//! - [`drag_points`]: linear interpolation for drag gestures.
//! - [`plan_text`]: layout-aware text typing plan (delegates to [`PasteJob`])
//!   that also reports skipped/unsupported characters.
//!
//! Chords intentionally address US HID positions so application shortcuts
//! (`ctrl+c`, `alt+F4`) behave the same on every target layout; free text is
//! mapped through the active target layout instead.

use std::fmt;
use std::time::Instant;

use openterface_kvm_essential_core::input::modifiers;
use openterface_kvm_essential_core::CoreResult;

use crate::layout::KeyboardLayout;
use crate::mouse::ABS_MAX;
use crate::paste::PasteJob;
use crate::physical::PhysicalKey;
use crate::router::{InputPacket, InputRouter, LayoutKeyInput};

/// Maximum number of characters accepted by text injection.
pub const MAX_TEXT_CHARS: usize = 4000;
/// Upper bound on interpolation steps for one drag gesture.
pub const MAX_DRAG_STEPS: usize = 128;

/// Failure while parsing a key chord or key name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChordError {
    /// Input was empty or whitespace only.
    Empty,
    /// A `+`-separated part was empty (e.g. `"ctrl++"` or `"ctrl+"`).
    EmptyPart,
    /// Unknown modifier name before the final key.
    UnknownModifier(String),
    /// Final key name was not recognized.
    UnknownKey(String),
    /// Only modifiers were given (`"ctrl+shift"` without a base key).
    MissingKey,
}

impl fmt::Display for ChordError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChordError::Empty => write!(formatter, "key chord is empty"),
            ChordError::EmptyPart => write!(formatter, "key chord contains an empty part"),
            ChordError::UnknownModifier(name) => write!(formatter, "unknown modifier '{name}'"),
            ChordError::UnknownKey(name) => write!(formatter, "unknown key name '{name}'"),
            ChordError::MissingKey => write!(formatter, "key chord is missing a base key"),
        }
    }
}

impl std::error::Error for ChordError {}

/// Parsed key or chord: HID modifier bits plus a US physical key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct KeyChord {
    /// HID modifier bits (`modifiers::*`) held while the base key is down.
    pub modifiers: u8,
    /// Base key position resolved on the US HID usage table.
    pub key: PhysicalKey,
}

impl KeyChord {
    /// Parse a chord string such as `"ctrl+shift+s"`, `"alt+F4"`, `"cmd+space"`,
    /// `"ctrl+alt+del"`, `"Enter"` or `"shift"`.
    pub fn parse(input: &str) -> Result<Self, ChordError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(ChordError::Empty);
        }
        let parts: Vec<&str> = trimmed.split('+').map(str::trim).collect();
        if parts.iter().any(|part| part.is_empty()) {
            return Err(ChordError::EmptyPart);
        }
        let (modifier_parts, key_parts) = parts.split_at(parts.len() - 1);
        let key_name = key_parts[0];
        let mut modifier_bits = 0u8;
        for part in modifier_parts {
            let bit = parse_modifier_name(part)
                .ok_or_else(|| ChordError::UnknownModifier((*part).to_string()))?;
            modifier_bits |= bit;
        }
        if modifier_parts.is_empty() {
            // Single token: a plain key or a standalone modifier key.
            let key = parse_key_name(key_name)?;
            return Ok(Self { modifiers: 0, key });
        }
        if is_modifier_name(key_name) {
            // e.g. "ctrl+shift": every part is a modifier, no base key.
            return Err(ChordError::MissingKey);
        }
        let key = parse_key_name(key_name)?;
        Ok(Self {
            modifiers: modifier_bits,
            key,
        })
    }

    /// Physical modifier keys that must be held for this chord.
    pub fn modifier_keys(&self) -> Vec<PhysicalKey> {
        const TABLE: [(u8, PhysicalKey); 8] = [
            (modifiers::LCTRL, PhysicalKey::ControlLeft),
            (modifiers::LSHIFT, PhysicalKey::ShiftLeft),
            (modifiers::LALT, PhysicalKey::AltLeft),
            (modifiers::LGUI, PhysicalKey::MetaLeft),
            (modifiers::RCTRL, PhysicalKey::ControlRight),
            (modifiers::RSHIFT, PhysicalKey::ShiftRight),
            (modifiers::RALT, PhysicalKey::AltRight),
            (modifiers::RGUI, PhysicalKey::MetaRight),
        ];
        TABLE
            .iter()
            .filter(|(bit, _)| self.modifiers & bit != 0)
            .map(|(_, key)| *key)
            .collect()
    }

    /// HID usage of the base key (0 for sole modifier keys).
    pub fn usage(&self) -> u8 {
        self.key.hid_usage().unwrap_or(0)
    }

    /// Canonical lower-case chord label (e.g. `"ctrl+shift+s"`).
    pub fn label(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for (bit, name) in [
            (modifiers::LCTRL, "ctrl"),
            (modifiers::RCTRL, "rctrl"),
            (modifiers::LSHIFT, "shift"),
            (modifiers::RSHIFT, "rshift"),
            (modifiers::LALT, "alt"),
            (modifiers::RALT, "altgr"),
            (modifiers::LGUI, "gui"),
            (modifiers::RGUI, "rgui"),
        ] {
            if self.modifiers & bit != 0 {
                parts.push(name.to_string());
            }
        }
        parts.push(key_canonical_name(self.key));
        parts.join("+")
    }
}

/// Canonical short name for a physical key (inverse of [`parse_key_name`]).
fn key_canonical_name(key: PhysicalKey) -> String {
    match key {
        PhysicalKey::KeyA => "a".to_string(),
        PhysicalKey::KeyB => "b".to_string(),
        PhysicalKey::KeyC => "c".to_string(),
        PhysicalKey::KeyD => "d".to_string(),
        PhysicalKey::KeyE => "e".to_string(),
        PhysicalKey::KeyF => "f".to_string(),
        PhysicalKey::KeyG => "g".to_string(),
        PhysicalKey::KeyH => "h".to_string(),
        PhysicalKey::KeyI => "i".to_string(),
        PhysicalKey::KeyJ => "j".to_string(),
        PhysicalKey::KeyK => "k".to_string(),
        PhysicalKey::KeyL => "l".to_string(),
        PhysicalKey::KeyM => "m".to_string(),
        PhysicalKey::KeyN => "n".to_string(),
        PhysicalKey::KeyO => "o".to_string(),
        PhysicalKey::KeyP => "p".to_string(),
        PhysicalKey::KeyQ => "q".to_string(),
        PhysicalKey::KeyR => "r".to_string(),
        PhysicalKey::KeyS => "s".to_string(),
        PhysicalKey::KeyT => "t".to_string(),
        PhysicalKey::KeyU => "u".to_string(),
        PhysicalKey::KeyV => "v".to_string(),
        PhysicalKey::KeyW => "w".to_string(),
        PhysicalKey::KeyX => "x".to_string(),
        PhysicalKey::KeyY => "y".to_string(),
        PhysicalKey::KeyZ => "z".to_string(),
        PhysicalKey::Digit0 => "0".to_string(),
        PhysicalKey::Digit1 => "1".to_string(),
        PhysicalKey::Digit2 => "2".to_string(),
        PhysicalKey::Digit3 => "3".to_string(),
        PhysicalKey::Digit4 => "4".to_string(),
        PhysicalKey::Digit5 => "5".to_string(),
        PhysicalKey::Digit6 => "6".to_string(),
        PhysicalKey::Digit7 => "7".to_string(),
        PhysicalKey::Digit8 => "8".to_string(),
        PhysicalKey::Digit9 => "9".to_string(),
        PhysicalKey::Enter => "enter".to_string(),
        PhysicalKey::Escape => "esc".to_string(),
        PhysicalKey::Backspace => "backspace".to_string(),
        PhysicalKey::Tab => "tab".to_string(),
        PhysicalKey::Space => "space".to_string(),
        PhysicalKey::Minus => "minus".to_string(),
        PhysicalKey::Equal => "equal".to_string(),
        PhysicalKey::BracketLeft => "bracketleft".to_string(),
        PhysicalKey::BracketRight => "bracketright".to_string(),
        PhysicalKey::Backslash => "backslash".to_string(),
        PhysicalKey::Semicolon => "semicolon".to_string(),
        PhysicalKey::Quote => "quote".to_string(),
        PhysicalKey::Backquote => "backquote".to_string(),
        PhysicalKey::Comma => "comma".to_string(),
        PhysicalKey::Period => "period".to_string(),
        PhysicalKey::Slash => "slash".to_string(),
        PhysicalKey::CapsLock => "capslock".to_string(),
        PhysicalKey::F1 => "f1".to_string(),
        PhysicalKey::F2 => "f2".to_string(),
        PhysicalKey::F3 => "f3".to_string(),
        PhysicalKey::F4 => "f4".to_string(),
        PhysicalKey::F5 => "f5".to_string(),
        PhysicalKey::F6 => "f6".to_string(),
        PhysicalKey::F7 => "f7".to_string(),
        PhysicalKey::F8 => "f8".to_string(),
        PhysicalKey::F9 => "f9".to_string(),
        PhysicalKey::F10 => "f10".to_string(),
        PhysicalKey::F11 => "f11".to_string(),
        PhysicalKey::F12 => "f12".to_string(),
        PhysicalKey::F13 => "f13".to_string(),
        PhysicalKey::F14 => "f14".to_string(),
        PhysicalKey::F15 => "f15".to_string(),
        PhysicalKey::F16 => "f16".to_string(),
        PhysicalKey::F17 => "f17".to_string(),
        PhysicalKey::F18 => "f18".to_string(),
        PhysicalKey::F19 => "f19".to_string(),
        PhysicalKey::F20 => "f20".to_string(),
        PhysicalKey::F21 => "f21".to_string(),
        PhysicalKey::F22 => "f22".to_string(),
        PhysicalKey::F23 => "f23".to_string(),
        PhysicalKey::F24 => "f24".to_string(),
        PhysicalKey::PrintScreen => "printscreen".to_string(),
        PhysicalKey::ScrollLock => "scrolllock".to_string(),
        PhysicalKey::Pause => "pause".to_string(),
        PhysicalKey::Insert => "insert".to_string(),
        PhysicalKey::Home => "home".to_string(),
        PhysicalKey::PageUp => "pageup".to_string(),
        PhysicalKey::Delete => "delete".to_string(),
        PhysicalKey::End => "end".to_string(),
        PhysicalKey::PageDown => "pagedown".to_string(),
        PhysicalKey::ArrowRight => "right".to_string(),
        PhysicalKey::ArrowLeft => "left".to_string(),
        PhysicalKey::ArrowDown => "down".to_string(),
        PhysicalKey::ArrowUp => "up".to_string(),
        PhysicalKey::NumLock => "numlock".to_string(),
        PhysicalKey::NumpadDivide => "numpaddivide".to_string(),
        PhysicalKey::NumpadMultiply => "numpadmultiply".to_string(),
        PhysicalKey::NumpadSubtract => "numpadsubtract".to_string(),
        PhysicalKey::NumpadAdd => "numpadadd".to_string(),
        PhysicalKey::NumpadEnter => "numpadenter".to_string(),
        PhysicalKey::Numpad1 => "numpad1".to_string(),
        PhysicalKey::Numpad2 => "numpad2".to_string(),
        PhysicalKey::Numpad3 => "numpad3".to_string(),
        PhysicalKey::Numpad4 => "numpad4".to_string(),
        PhysicalKey::Numpad5 => "numpad5".to_string(),
        PhysicalKey::Numpad6 => "numpad6".to_string(),
        PhysicalKey::Numpad7 => "numpad7".to_string(),
        PhysicalKey::Numpad8 => "numpad8".to_string(),
        PhysicalKey::Numpad9 => "numpad9".to_string(),
        PhysicalKey::Numpad0 => "numpad0".to_string(),
        PhysicalKey::NumpadDecimal => "numpaddecimal".to_string(),
        PhysicalKey::NumpadEqual => "numpadequal".to_string(),
        PhysicalKey::IntlBackslash => "intlbackslash".to_string(),
        PhysicalKey::ContextMenu => "menu".to_string(),
        PhysicalKey::Power => "power".to_string(),
        PhysicalKey::IntlRo => "intlro".to_string(),
        PhysicalKey::IntlYen => "intlyen".to_string(),
        PhysicalKey::ControlLeft => "ctrl".to_string(),
        PhysicalKey::ShiftLeft => "shift".to_string(),
        PhysicalKey::AltLeft => "alt".to_string(),
        PhysicalKey::MetaLeft => "gui".to_string(),
        PhysicalKey::ControlRight => "rctrl".to_string(),
        PhysicalKey::ShiftRight => "rshift".to_string(),
        PhysicalKey::AltRight => "altgr".to_string(),
        PhysicalKey::MetaRight => "rgui".to_string(),
    }
}

fn compact_name(name: &str) -> String {
    name.trim()
        .to_ascii_lowercase()
        .replace(['_', '-', ' '], "")
}

/// True when `name` is one of the modifier names accepted by [`KeyChord::parse`].
pub fn is_modifier_name(name: &str) -> bool {
    parse_modifier_name(name).is_some()
}

/// Parse a modifier name into its HID modifier bit.
pub fn parse_modifier_name(name: &str) -> Option<u8> {
    let normalized = compact_name(name);
    match normalized.as_str() {
        "ctrl" | "control" | "lctrl" | "leftctrl" | "controlleft" => Some(modifiers::LCTRL),
        "shift" | "lshift" | "leftshift" | "shiftleft" => Some(modifiers::LSHIFT),
        "alt" | "option" | "lalt" | "leftalt" | "altleft" => Some(modifiers::LALT),
        "altgr" | "ralt" | "rightalt" | "altright" => Some(modifiers::RALT),
        "meta" | "gui" | "win" | "windows" | "cmd" | "command" | "super" | "lgui" | "metaleft"
        | "leftgui" | "leftmeta" => Some(modifiers::LGUI),
        "rctrl" | "rightctrl" | "controlright" => Some(modifiers::RCTRL),
        "rshift" | "rightshift" | "shiftright" => Some(modifiers::RSHIFT),
        "rgui" | "rightgui" | "metaright" | "rightmeta" => Some(modifiers::RGUI),
        _ => None,
    }
}

fn letter_key(ch: char) -> Option<PhysicalKey> {
    Some(match ch {
        'a' => PhysicalKey::KeyA,
        'b' => PhysicalKey::KeyB,
        'c' => PhysicalKey::KeyC,
        'd' => PhysicalKey::KeyD,
        'e' => PhysicalKey::KeyE,
        'f' => PhysicalKey::KeyF,
        'g' => PhysicalKey::KeyG,
        'h' => PhysicalKey::KeyH,
        'i' => PhysicalKey::KeyI,
        'j' => PhysicalKey::KeyJ,
        'k' => PhysicalKey::KeyK,
        'l' => PhysicalKey::KeyL,
        'm' => PhysicalKey::KeyM,
        'n' => PhysicalKey::KeyN,
        'o' => PhysicalKey::KeyO,
        'p' => PhysicalKey::KeyP,
        'q' => PhysicalKey::KeyQ,
        'r' => PhysicalKey::KeyR,
        's' => PhysicalKey::KeyS,
        't' => PhysicalKey::KeyT,
        'u' => PhysicalKey::KeyU,
        'v' => PhysicalKey::KeyV,
        'w' => PhysicalKey::KeyW,
        'x' => PhysicalKey::KeyX,
        'y' => PhysicalKey::KeyY,
        'z' => PhysicalKey::KeyZ,
        _ => return None,
    })
}

fn digit_key(ch: char) -> Option<PhysicalKey> {
    Some(match ch {
        '0' => PhysicalKey::Digit0,
        '1' => PhysicalKey::Digit1,
        '2' => PhysicalKey::Digit2,
        '3' => PhysicalKey::Digit3,
        '4' => PhysicalKey::Digit4,
        '5' => PhysicalKey::Digit5,
        '6' => PhysicalKey::Digit6,
        '7' => PhysicalKey::Digit7,
        '8' => PhysicalKey::Digit8,
        '9' => PhysicalKey::Digit9,
        _ => return None,
    })
}

fn function_key(index: u8) -> Option<PhysicalKey> {
    Some(match index {
        1 => PhysicalKey::F1,
        2 => PhysicalKey::F2,
        3 => PhysicalKey::F3,
        4 => PhysicalKey::F4,
        5 => PhysicalKey::F5,
        6 => PhysicalKey::F6,
        7 => PhysicalKey::F7,
        8 => PhysicalKey::F8,
        9 => PhysicalKey::F9,
        10 => PhysicalKey::F10,
        11 => PhysicalKey::F11,
        12 => PhysicalKey::F12,
        13 => PhysicalKey::F13,
        14 => PhysicalKey::F14,
        15 => PhysicalKey::F15,
        16 => PhysicalKey::F16,
        17 => PhysicalKey::F17,
        18 => PhysicalKey::F18,
        19 => PhysicalKey::F19,
        20 => PhysicalKey::F20,
        21 => PhysicalKey::F21,
        22 => PhysicalKey::F22,
        23 => PhysicalKey::F23,
        24 => PhysicalKey::F24,
        _ => return None,
    })
}

/// Parse a single key name (case-insensitive) into a US physical key.
///
/// Accepts letters (`"a"`, `"KeyA"`), digits (`"1"`, `"Digit1"`), named keys
/// (`"Enter"`, `"Esc"`, `"Backspace"`, `"Tab"`, `"Space"`, arrows, `"Home"`,
/// `"End"`, `"PageUp"`, `"PageDown"`, `"Insert"`, `"Delete"`, `"F1"`..`"F24"`,
/// `"CapsLock"`, `"NumLock"`, `"ScrollLock"`, `"PrintScreen"`, `"Pause"`,
/// `"Menu"`), punctuation aliases (`"-"`, `"="`, `"["`, `"]"`, `"\\"`, `";"`,
/// `"'"`, ``"`"``, `","`, `"."`, `"/"`), numpad keys and modifier keys
/// (`"Ctrl"`, `"Shift"`, `"Alt"`, `"AltGr"`, `"Cmd"`/`"Gui"`, including
/// left/right variants).
pub fn parse_key_name(name: &str) -> Result<PhysicalKey, ChordError> {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return Err(ChordError::UnknownKey(String::new()));
    }
    if lower.chars().count() == 1 {
        let ch = lower.chars().next().unwrap_or_default();
        if let Some(key) = letter_key(ch) {
            return Ok(key);
        }
        if let Some(key) = digit_key(ch) {
            return Ok(key);
        }
    }
    if let Some(rest) = lower.strip_prefix("key") {
        if rest.chars().count() == 1 {
            if let Some(key) = rest.chars().next().and_then(letter_key) {
                return Ok(key);
            }
        }
    }
    if let Some(rest) = lower.strip_prefix("digit") {
        if rest.chars().count() == 1 {
            if let Some(key) = rest.chars().next().and_then(digit_key) {
                return Ok(key);
            }
        }
    }
    if let Some(rest) = lower.strip_prefix("f") {
        if !rest.is_empty() && rest.chars().all(|ch| ch.is_ascii_digit()) {
            if let Ok(index) = rest.parse::<u8>() {
                if let Some(key) = function_key(index) {
                    return Ok(key);
                }
            }
        }
    }
    if let Some(rest) = lower.strip_prefix("numpad") {
        if rest.len() == 1 {
            if let Some(key) = rest.chars().next().and_then(digit_key) {
                return Ok(match key {
                    PhysicalKey::Digit0 => PhysicalKey::Numpad0,
                    PhysicalKey::Digit1 => PhysicalKey::Numpad1,
                    PhysicalKey::Digit2 => PhysicalKey::Numpad2,
                    PhysicalKey::Digit3 => PhysicalKey::Numpad3,
                    PhysicalKey::Digit4 => PhysicalKey::Numpad4,
                    PhysicalKey::Digit5 => PhysicalKey::Numpad5,
                    PhysicalKey::Digit6 => PhysicalKey::Numpad6,
                    PhysicalKey::Digit7 => PhysicalKey::Numpad7,
                    PhysicalKey::Digit8 => PhysicalKey::Numpad8,
                    PhysicalKey::Digit9 => PhysicalKey::Numpad9,
                    _ => unreachable!(),
                });
            }
        }
    }

    let compact = compact_name(&lower);
    let key = match compact.as_str() {
        "enter" | "return" => PhysicalKey::Enter,
        "esc" | "escape" => PhysicalKey::Escape,
        "tab" => PhysicalKey::Tab,
        "backspace" | "back" => PhysicalKey::Backspace,
        "delete" | "del" => PhysicalKey::Delete,
        "insert" | "ins" => PhysicalKey::Insert,
        "space" | "spacebar" => PhysicalKey::Space,
        "up" | "arrowup" => PhysicalKey::ArrowUp,
        "down" | "arrowdown" => PhysicalKey::ArrowDown,
        "left" | "arrowleft" => PhysicalKey::ArrowLeft,
        "right" | "arrowright" => PhysicalKey::ArrowRight,
        "home" => PhysicalKey::Home,
        "end" => PhysicalKey::End,
        "pageup" | "pgup" => PhysicalKey::PageUp,
        "pagedown" | "pgdn" => PhysicalKey::PageDown,
        "capslock" | "caps" => PhysicalKey::CapsLock,
        "numlock" => PhysicalKey::NumLock,
        "scrolllock" => PhysicalKey::ScrollLock,
        "printscreen" | "prtsc" | "prtscn" => PhysicalKey::PrintScreen,
        "pause" | "break" => PhysicalKey::Pause,
        "menu" | "contextmenu" | "apps" | "application" => PhysicalKey::ContextMenu,
        "power" => PhysicalKey::Power,
        "minus" | "-" => PhysicalKey::Minus,
        "equal" | "=" => PhysicalKey::Equal,
        "bracketleft" | "leftbracket" | "[" => PhysicalKey::BracketLeft,
        "bracketright" | "rightbracket" | "]" => PhysicalKey::BracketRight,
        "backslash" | "\\" => PhysicalKey::Backslash,
        "semicolon" | ";" => PhysicalKey::Semicolon,
        "quote" | "'" | "apostrophe" => PhysicalKey::Quote,
        "backquote" | "`" | "grave" | "graveaccent" => PhysicalKey::Backquote,
        "comma" | "," => PhysicalKey::Comma,
        "period" | "." | "dot" => PhysicalKey::Period,
        "slash" | "/" => PhysicalKey::Slash,
        "intlbackslash" | "nonusbackslash" => PhysicalKey::IntlBackslash,
        "intlro" => PhysicalKey::IntlRo,
        "intlyen" | "yen" => PhysicalKey::IntlYen,
        "numpadenter" => PhysicalKey::NumpadEnter,
        "numpadadd" | "numpadplus" => PhysicalKey::NumpadAdd,
        "numpadsubtract" | "numpadminus" => PhysicalKey::NumpadSubtract,
        "numpadmultiply" | "numpadasterisk" | "numpadstar" | "numpadtimes" => {
            PhysicalKey::NumpadMultiply
        }
        "numpaddivide" | "numpadslash" => PhysicalKey::NumpadDivide,
        "numpaddecimal" | "numpaddot" | "numpadperiod" => PhysicalKey::NumpadDecimal,
        "numpadequal" | "numpadequals" => PhysicalKey::NumpadEqual,
        // Modifier keys as standalone keys (also used by key_down/key_up).
        "ctrl" | "control" | "controlleft" | "lctrl" | "leftctrl" => PhysicalKey::ControlLeft,
        "rctrl" | "controlright" | "rightctrl" => PhysicalKey::ControlRight,
        "shift" | "shiftleft" | "lshift" | "leftshift" => PhysicalKey::ShiftLeft,
        "rshift" | "shiftright" | "rightshift" => PhysicalKey::ShiftRight,
        "alt" | "option" | "altleft" | "lalt" | "leftalt" => PhysicalKey::AltLeft,
        "altgr" | "altright" | "ralt" | "rightalt" => PhysicalKey::AltRight,
        "meta" | "metaleft" | "gui" | "win" | "windows" | "cmd" | "command" | "super" | "lgui"
        | "leftgui" | "leftmeta" => PhysicalKey::MetaLeft,
        "metaright" | "rgui" | "rightgui" | "rightmeta" => PhysicalKey::MetaRight,
        _ => return Err(ChordError::UnknownKey(name.trim().to_string())),
    };
    Ok(key)
}

impl InputRouter {
    /// Press every modifier of `chord` and then its base key.
    ///
    /// Modifiers go through the normal layout-key path so the modifier byte
    /// and `host_modifier_bits` stay consistent with physical key events.
    pub fn press_chord(&mut self, chord: &KeyChord) -> CoreResult<Vec<InputPacket>> {
        let mut packets = Vec::new();
        for key in chord.modifier_keys() {
            if let Some(packet) = self.handle_layout_key(LayoutKeyInput::new(key, true))? {
                packets.push(packet);
            }
        }
        if let Some(packet) = self.handle_layout_key(LayoutKeyInput::new(chord.key, true))? {
            packets.push(packet);
        }
        Ok(packets)
    }

    /// Release the base key of `chord` and then its modifiers in reverse.
    pub fn release_chord(&mut self, chord: &KeyChord) -> CoreResult<Vec<InputPacket>> {
        let mut packets = Vec::new();
        if let Some(packet) = self.handle_layout_key(LayoutKeyInput::new(chord.key, false))? {
            packets.push(packet);
        }
        for key in chord.modifier_keys().into_iter().rev() {
            if let Some(packet) = self.handle_layout_key(LayoutKeyInput::new(key, false))? {
                packets.push(packet);
            }
        }
        Ok(packets)
    }
}

/// Map a screenshot pixel coordinate into the CH9329 0..=4096 absolute range.
///
/// `x`/`y` are measured from the top-left of a `width` × `height` frame;
/// values on or beyond the edges are clamped. Zero dimensions map to `(0, 0)`.
pub fn abs_from_pixels(x: f32, y: f32, width: u32, height: u32) -> (u16, u16) {
    if width == 0 || height == 0 {
        return (0, 0);
    }
    if !x.is_finite() || !y.is_finite() {
        return (0, 0);
    }
    let norm_x = (x / width as f32).clamp(0.0, 1.0);
    let norm_y = (y / height as f32).clamp(0.0, 1.0);
    (
        (norm_x * f32::from(ABS_MAX)).round() as u16,
        (norm_y * f32::from(ABS_MAX)).round() as u16,
    )
}

/// Clamp a normalized 0..=4096 coordinate pair into the valid range.
pub fn clamp_abs(x: i64, y: i64) -> (u16, u16) {
    let clamp = |value: i64| value.clamp(0, i64::from(ABS_MAX)) as u16;
    (clamp(x), clamp(y))
}

/// Clamp floating-point normalized coordinates into 0..=4096.
pub fn abs_from_normalized(x: f32, y: f32) -> (u16, u16) {
    let clamp = |value: f32| {
        if value.is_finite() {
            value.round().clamp(0.0, f32::from(ABS_MAX)) as u16
        } else {
            0
        }
    };
    (clamp(x), clamp(y))
}

/// Interpolated absolute points for a drag gesture from `from` to `to`.
///
/// Returns `steps` points after `from` (the last point is exactly `to`);
/// `steps` is clamped to `1..=MAX_DRAG_STEPS`.
pub fn drag_points(from: (u16, u16), to: (u16, u16), steps: usize) -> Vec<(u16, u16)> {
    let steps = steps.clamp(1, MAX_DRAG_STEPS);
    let (fx, fy) = (f32::from(from.0), f32::from(from.1));
    let (tx, ty) = (f32::from(to.0), f32::from(to.1));
    let mut points = Vec::with_capacity(steps);
    for index in 1..=steps {
        if index == steps {
            points.push(to);
            continue;
        }
        let t = index as f32 / steps as f32;
        points.push((
            (fx + (tx - fx) * t).round() as u16,
            (fy + (ty - fy) * t).round() as u16,
        ));
    }
    points
}

/// Result of planning a text injection through the active target layout.
#[derive(Debug)]
pub struct TextPlan {
    /// Supported characters queued (unsupported characters excluded).
    pub total_chars: usize,
    /// Unsupported characters skipped (occurrences).
    pub skipped_chars: usize,
    /// Distinct unsupported characters in first-seen order.
    pub unsupported: Vec<char>,
    /// Queued typing job with per-step hold/gap timing.
    pub job: PasteJob,
}

/// Build a layout-aware typing job for `text` and report unsupported chars.
///
/// `\n`, `\r\n` and `\r` map to Enter, `\t` to Tab; other characters resolve
/// through `layout` (Shift/AltGr, dead-key sequences, `unicode_map`).
pub fn plan_text(text: &str, layout: &KeyboardLayout, flags: u8, now: Instant) -> TextPlan {
    let job = PasteJob::with_layout(text, layout, flags, now);
    let mut unsupported = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
            }
            '\n' | '\t' => {}
            _ => {
                let supported =
                    matches!(layout.steps_for_char(ch), Some(steps) if !steps.is_empty());
                if !supported && !unsupported.contains(&ch) {
                    unsupported.push(ch);
                }
            }
        }
    }
    let progress = job.progress();
    TextPlan {
        total_chars: progress.total_chars,
        skipped_chars: progress.skipped_chars,
        unsupported,
        job,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::LayoutCatalog;
    use crate::mouse::MouseButton;
    use openterface_kvm_essential_core::input::build_keyboard;

    fn layout(id: &str) -> KeyboardLayout {
        LayoutCatalog::builtin()
            .get(id)
            .unwrap_or_else(|| panic!("missing builtin layout {id}"))
            .clone()
    }

    fn keyboard_bytes(packet: &InputPacket) -> &[u8] {
        match packet {
            InputPacket::Keyboard(bytes) => bytes.as_slice(),
            other => panic!("expected keyboard packet, got {}", other.kind()),
        }
    }

    #[test]
    fn parses_chords_aliases_and_reports_errors() {
        let ctrl_c = KeyChord::parse("ctrl+c").unwrap();
        assert_eq!(ctrl_c.modifiers, modifiers::LCTRL);
        assert_eq!(ctrl_c.key, PhysicalKey::KeyC);
        assert_eq!(ctrl_c.usage(), 0x06);
        assert_eq!(ctrl_c.label(), "ctrl+c");

        let alt_f4 = KeyChord::parse(" Alt + F4 ").unwrap();
        assert_eq!(alt_f4.modifiers, modifiers::LALT);
        assert_eq!(alt_f4.key, PhysicalKey::F4);
        assert_eq!(alt_f4.usage(), 0x3D);
        assert_eq!(alt_f4.label(), "alt+f4");

        let cmd_space = KeyChord::parse("cmd+space").unwrap();
        assert_eq!(cmd_space.modifiers, modifiers::LGUI);
        assert_eq!(cmd_space.key, PhysicalKey::Space);
        assert_eq!(cmd_space.usage(), 0x2C);

        let cad = KeyChord::parse("ctrl+alt+del").unwrap();
        assert_eq!(cad.modifiers, modifiers::LCTRL | modifiers::LALT);
        assert_eq!(cad.key, PhysicalKey::Delete);
        assert_eq!(cad.usage(), 0x4C);

        // Single named keys and standalone modifiers.
        assert_eq!(KeyChord::parse("Enter").unwrap().key, PhysicalKey::Enter);
        assert_eq!(KeyChord::parse("escape").unwrap().key, PhysicalKey::Escape);
        assert_eq!(KeyChord::parse("PageUp").unwrap().key, PhysicalKey::PageUp);
        assert_eq!(
            KeyChord::parse("shift").unwrap().key,
            PhysicalKey::ShiftLeft
        );
        assert_eq!(KeyChord::parse("shift").unwrap().modifiers, 0);
        assert_eq!(KeyChord::parse("altgr").unwrap().key, PhysicalKey::AltRight);

        // Aliases and punctuation.
        assert_eq!(parse_key_name("return").unwrap(), PhysicalKey::Enter);
        assert_eq!(parse_key_name("KeyA").unwrap(), PhysicalKey::KeyA);
        assert_eq!(parse_key_name("Digit7").unwrap(), PhysicalKey::Digit7);
        assert_eq!(parse_key_name("7").unwrap(), PhysicalKey::Digit7);
        assert_eq!(parse_key_name("PRTSC").unwrap(), PhysicalKey::PrintScreen);
        assert_eq!(parse_key_name("pgdn").unwrap(), PhysicalKey::PageDown);
        assert_eq!(parse_key_name("numpad5").unwrap(), PhysicalKey::Numpad5);
        assert_eq!(parse_key_name(".").unwrap(), PhysicalKey::Period);
        assert_eq!(parse_key_name(";").unwrap(), PhysicalKey::Semicolon);
        assert_eq!(parse_key_name("menu").unwrap(), PhysicalKey::ContextMenu);
        assert_eq!(
            parse_key_name("numpadenter").unwrap(),
            PhysicalKey::NumpadEnter
        );
        assert_eq!(parse_key_name("numpadadd").unwrap(), PhysicalKey::NumpadAdd);
        assert!(parse_key_name("F25").is_err());
        assert!(parse_key_name("bogus").is_err());

        assert_eq!(KeyChord::parse(""), Err(ChordError::Empty));
        assert_eq!(KeyChord::parse("   "), Err(ChordError::Empty));
        assert_eq!(KeyChord::parse("ctrl+"), Err(ChordError::EmptyPart));
        assert_eq!(KeyChord::parse("ctrl++c"), Err(ChordError::EmptyPart));
        assert_eq!(
            KeyChord::parse("hyper+c"),
            Err(ChordError::UnknownModifier("hyper".to_string()))
        );
        assert_eq!(KeyChord::parse("ctrl+shift"), Err(ChordError::MissingKey));
        assert_eq!(
            KeyChord::parse("ctrl+nope"),
            Err(ChordError::UnknownKey("nope".to_string()))
        );

        let chord = KeyChord::parse("ctrl+altgr+shift+é").unwrap_err();
        assert_eq!(chord, ChordError::UnknownKey("é".to_string()));
    }

    #[test]
    fn modifier_keys_cover_bits_in_canonical_order() {
        let chord = KeyChord {
            modifiers: modifiers::LCTRL | modifiers::RSHIFT | modifiers::RALT,
            key: PhysicalKey::KeyA,
        };
        assert_eq!(
            chord.modifier_keys(),
            vec![
                PhysicalKey::ControlLeft,
                PhysicalKey::ShiftRight,
                PhysicalKey::AltRight
            ]
        );
        assert_eq!(chord.label(), "ctrl+rshift+altgr+a");
    }

    #[test]
    fn chord_press_and_release_emit_golden_keyboard_packets() {
        let mut router = InputRouter::new();
        let flags = router.keyboard_flags();
        let chord = KeyChord::parse("ctrl+c").unwrap();
        let packets = router.press_chord(&chord).unwrap();
        // Ctrl press, C press (Ctrl held), C release (Ctrl held), Ctrl release.
        let expected = [
            build_keyboard(modifiers::LCTRL, &[], flags).unwrap(),
            build_keyboard(modifiers::LCTRL, &[0x06], flags).unwrap(),
            build_keyboard(modifiers::LCTRL, &[], flags).unwrap(),
            build_keyboard(0, &[], flags).unwrap(),
        ];
        let press_expected = &expected[..2];
        assert_eq!(packets.len(), 2);
        for (packet, expected) in packets.iter().zip(press_expected) {
            assert_eq!(keyboard_bytes(packet), expected.as_slice());
        }
        assert_eq!(router.keyboard().modifiers(), modifiers::LCTRL);
        assert_eq!(router.keyboard().pressed_keys(), &[0x06]);

        let released = router.release_chord(&chord).unwrap();
        assert_eq!(released.len(), 2);
        for (packet, expected) in released.iter().zip(&expected[2..]) {
            assert_eq!(keyboard_bytes(packet), expected.as_slice());
        }
        assert_eq!(router.keyboard().modifiers(), 0);
        assert!(router.keyboard().pressed_keys().is_empty());

        // alt+F4 resolves to HID 0x3D with LALT held.
        let chord = KeyChord::parse("alt+F4").unwrap();
        let packets = router.press_chord(&chord).unwrap();
        let last = keyboard_bytes(packets.last().unwrap());
        assert_eq!(
            last,
            build_keyboard(modifiers::LALT, &[0x3D], flags)
                .unwrap()
                .as_slice()
        );
        let _ = router.release_chord(&chord).unwrap();
        assert_eq!(router.keyboard().modifiers(), 0);

        // Standalone modifier key press/release.
        let chord = KeyChord::parse("shift").unwrap();
        let packets = router.press_chord(&chord).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(
            keyboard_bytes(&packets[0]),
            build_keyboard(modifiers::LSHIFT, &[], flags)
                .unwrap()
                .as_slice()
        );
        let released = router.release_chord(&chord).unwrap();
        assert_eq!(released.len(), 1);
        assert_eq!(
            keyboard_bytes(&released[0]),
            build_keyboard(0, &[], flags).unwrap().as_slice()
        );
    }

    #[test]
    fn pixel_and_normalized_coordinates_clamp_into_abs_range() {
        assert_eq!(abs_from_pixels(0.0, 0.0, 1920, 1080), (0, 0));
        assert_eq!(abs_from_pixels(960.0, 540.0, 1920, 1080), (2048, 2048));
        assert_eq!(abs_from_pixels(1920.0, 1080.0, 1920, 1080), (4096, 4096));
        assert_eq!(abs_from_pixels(3000.0, -50.0, 1920, 1080), (4096, 0));
        assert_eq!(abs_from_pixels(10.0, 10.0, 0, 0), (0, 0));
        assert_eq!(abs_from_pixels(f32::NAN, 10.0, 1920, 1080), (0, 0));

        assert_eq!(abs_from_normalized(2048.0, -5.0), (2048, 0));
        assert_eq!(abs_from_normalized(9000.0, 4096.4), (4096, 4096));
        assert_eq!(clamp_abs(-10, 5000), (0, 4096));
    }

    #[test]
    fn drag_points_are_linear_inclusive_and_bounded() {
        let points = drag_points((0, 0), (100, 50), 4);
        assert_eq!(points, vec![(25, 13), (50, 25), (75, 38), (100, 50)]);
        assert_eq!(points.last(), Some(&(100, 50)));

        let single = drag_points((10, 20), (90, 40), 0);
        assert_eq!(single, vec![(90, 40)]);
        let capped = drag_points((0, 0), (200, 0), 10_000);
        assert_eq!(capped.len(), MAX_DRAG_STEPS);
        assert_eq!(capped.last(), Some(&(200, 0)));
        // Stepping backwards works too.
        let back = drag_points((100, 100), (0, 0), 2);
        assert_eq!(back, vec![(50, 50), (0, 0)]);
    }

    #[test]
    fn text_plan_reports_supported_and_unsupported_chars_per_layout() {
        let now = Instant::now();

        let us = layout("qwerty_us");
        let plan = plan_text("aA1!\n\t中中é", &us, 0, now);
        assert_eq!(plan.total_chars, 6, "aA1! + enter + tab");
        assert_eq!(plan.skipped_chars, 3, "two CJK + one accented char");
        assert_eq!(plan.unsupported, vec!['中', 'é']);
        assert_eq!(plan.job.progress().total_chars, plan.total_chars);

        let de = layout("qwertz_de");
        let plan = plan_text("@ä€中", &de, 0, now);
        let progress = plan.job.progress();
        assert_eq!(plan.total_chars, 3, "de types @, ä, €; skips CJK");
        assert_eq!(plan.skipped_chars, 1);
        assert_eq!(plan.unsupported, vec!['中']);
        assert_eq!(progress.total_chars, plan.total_chars);
        assert!(progress.total_steps >= 3);

        let fr = layout("azerty_fr");
        let plan = plan_text("éàç€\r\n", &fr, 0, now);
        assert_eq!(plan.skipped_chars, 0, "unsupported: {:?}", plan.unsupported);
        assert_eq!(plan.total_chars, 5, "4 chars + CRLF as one Enter");

        let jp = layout("japanese");
        let plan = plan_text("¥abc中", &jp, 0, now);
        assert_eq!(plan.total_chars, 4, "japanese layout types ¥abc, skips 中");
        assert_eq!(plan.skipped_chars, 1);
        assert_eq!(plan.unsupported, vec!['中']);
    }

    #[test]
    fn router_absolute_and_injected_button_packets_use_last_position() {
        let mut router = InputRouter::new();
        let moved = router.pointer_absolute(1024, 2048).unwrap().unwrap();
        match moved {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(bytes[6], 0);
                assert_eq!(u16::from_le_bytes([bytes[7], bytes[8]]), 1024);
                assert_eq!(u16::from_le_bytes([bytes[9], bytes[10]]), 2048);
            }
            other => panic!("expected abs mouse packet, got {}", other.kind()),
        }
        let pressed = router
            .pointer_button_injected(MouseButton::Left, true)
            .unwrap()
            .unwrap();
        match pressed {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(bytes[6], MouseButton::Left.bit());
                assert_eq!(u16::from_le_bytes([bytes[7], bytes[8]]), 1024);
                assert_eq!(u16::from_le_bytes([bytes[9], bytes[10]]), 2048);
            }
            other => panic!("expected abs mouse packet, got {}", other.kind()),
        }
        let released = router
            .pointer_button_injected(MouseButton::Left, false)
            .unwrap()
            .unwrap();
        match released {
            InputPacket::MouseAbsolute(bytes) => assert_eq!(bytes[6], 0),
            other => panic!("expected abs mouse packet, got {}", other.kind()),
        }
        // Clamps out-of-range absolute coordinates.
        let clamped = router.pointer_absolute(9999, 0).unwrap().unwrap();
        match clamped {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(u16::from_le_bytes([bytes[7], bytes[8]]), ABS_MAX);
                assert_eq!(u16::from_le_bytes([bytes[9], bytes[10]]), 0);
            }
            other => panic!("expected abs mouse packet, got {}", other.kind()),
        }
        // Relative mode ignores absolute moves.
        router.set_mode(crate::capture::MouseMode::Relative);
        assert!(router.pointer_absolute(100, 100).unwrap().is_none());
        let rel = router
            .pointer_button_injected(MouseButton::Right, true)
            .unwrap()
            .unwrap();
        assert_eq!(rel.kind(), "mouse_rel");
    }
}
