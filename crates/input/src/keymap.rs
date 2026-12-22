//! Keyboard state machine producing complete CH9329 keyboard packets.

use openterface_kvm_essential_core::input::{
    build_keyboard, hid_code_from_char, hid_code_from_name, keyboard_flags, modifiers,
    PKT_KEYBOARD_SIZE,
};
use openterface_kvm_essential_core::CoreResult;

/// Maximum simultaneous non-modifier HID usages in a boot keyboard report.
pub const MAX_PRESSED_KEYS: usize = 6;

/// Tracks modifiers and pressed HID usages for one target.
#[derive(Debug, Clone, Default)]
pub struct KeyboardState {
    modifier_bits: u8,
    pressed: Vec<u8>,
}

impl KeyboardState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Current modifier bitmask.
    pub fn modifiers(&self) -> u8 {
        self.modifier_bits
    }

    /// Pressed HID usages in press order (at most 6).
    pub fn pressed_keys(&self) -> &[u8] {
        &self.pressed
    }

    /// Set or clear a modifier bit (see [`modifiers`]).
    pub fn set_modifier(&mut self, mask: u8, down: bool) {
        if down {
            self.modifier_bits |= mask;
        } else {
            self.modifier_bits &= !mask;
        }
    }

    /// Replace the whole modifier bitmask (used when syncing a logical
    /// modifier snapshot from the window layer).
    pub fn set_modifier_bits(&mut self, bits: u8) {
        self.modifier_bits = bits;
    }

    /// Press a HID usage code. Duplicate presses are ignored (auto-repeat),
    /// and at most [`MAX_PRESSED_KEYS`] keys are tracked.
    pub fn press_usage(&mut self, usage: u8) {
        if usage == 0 || self.pressed.contains(&usage) {
            return;
        }
        if self.pressed.len() < MAX_PRESSED_KEYS {
            self.pressed.push(usage);
        }
    }

    /// Release a HID usage code.
    pub fn release_usage(&mut self, usage: u8) {
        self.pressed.retain(|&pressed| pressed != usage);
    }

    /// Release every pressed key and clear modifiers (focus loss / device switch).
    pub fn release_all(&mut self) {
        self.pressed.clear();
        self.modifier_bits = 0;
    }

    /// Build the complete packet for the current state.
    pub fn packet(&self, flags: u8) -> CoreResult<[u8; PKT_KEYBOARD_SIZE]> {
        build_keyboard(self.modifier_bits, &self.pressed, flags)
    }

    /// Press a printable ASCII char (US layout) and return the packet.
    ///
    /// Shift is added automatically when needed and left held until
    /// [`KeyboardState::release_char`] or [`KeyboardState::release_all`].
    pub fn press_char(&mut self, c: char) -> CoreResult<Option<[u8; PKT_KEYBOARD_SIZE]>> {
        self.press_char_with_flags(c, keyboard_flags::NONE)
    }

    /// Like [`KeyboardState::press_char`], using explicit CH9329 builder flags
    /// (e.g. [`keyboard_flags::CH9329_WORKAROUND`]).
    pub fn press_char_with_flags(
        &mut self,
        c: char,
        flags: u8,
    ) -> CoreResult<Option<[u8; PKT_KEYBOARD_SIZE]>> {
        let Some((usage, needs_shift)) = hid_code_from_char(c) else {
            return Ok(None);
        };
        if needs_shift {
            self.set_modifier(modifiers::LSHIFT, true);
        }
        self.press_usage(usage);
        Ok(Some(self.packet(flags)?))
    }

    /// Release a printable ASCII char and its automatic shift.
    pub fn release_char(&mut self, c: char) -> CoreResult<Option<[u8; PKT_KEYBOARD_SIZE]>> {
        self.release_char_with_flags(c, keyboard_flags::NONE)
    }

    /// Like [`KeyboardState::release_char`], using explicit builder flags.
    pub fn release_char_with_flags(
        &mut self,
        c: char,
        flags: u8,
    ) -> CoreResult<Option<[u8; PKT_KEYBOARD_SIZE]>> {
        let Some((usage, needs_shift)) = hid_code_from_char(c) else {
            return Ok(None);
        };
        self.release_usage(usage);
        if needs_shift {
            self.set_modifier(modifiers::LSHIFT, false);
        }
        Ok(Some(self.packet(flags)?))
    }

    /// Press a named key (e.g. `"Enter"`, `"F1"`, `"LeftCtrl"`) via Core lookup.
    pub fn press_named(&mut self, name: &str) -> CoreResult<Option<[u8; PKT_KEYBOARD_SIZE]>> {
        self.press_named_with_flags(name, keyboard_flags::NONE)
    }

    /// Like [`KeyboardState::press_named`], using explicit builder flags.
    pub fn press_named_with_flags(
        &mut self,
        name: &str,
        flags: u8,
    ) -> CoreResult<Option<[u8; PKT_KEYBOARD_SIZE]>> {
        let Some(usage) = hid_code_from_name(name) else {
            return Ok(None);
        };
        self.press_usage(usage);
        Ok(Some(self.packet(flags)?))
    }

    /// Release a named key via Core lookup.
    pub fn release_named(&mut self, name: &str) -> CoreResult<Option<[u8; PKT_KEYBOARD_SIZE]>> {
        self.release_named_with_flags(name, keyboard_flags::NONE)
    }

    /// Like [`KeyboardState::release_named`], using explicit builder flags.
    pub fn release_named_with_flags(
        &mut self,
        name: &str,
        flags: u8,
    ) -> CoreResult<Option<[u8; PKT_KEYBOARD_SIZE]>> {
        let Some(usage) = hid_code_from_name(name) else {
            return Ok(None);
        };
        self.release_usage(usage);
        Ok(Some(self.packet(flags)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openterface_kvm_essential_core::input::checksum;

    #[test]
    fn press_and_release_char_produces_golden_packet() {
        let mut keyboard = KeyboardState::new();
        let packet = keyboard.press_char('a').unwrap().expect("mapped char");
        assert_eq!(
            packet,
            [0x57, 0xAB, 0x00, 0x02, 0x08, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10]
        );

        let released = keyboard.release_char('a').unwrap().expect("mapped char");
        assert_eq!(&released[7..13], &[0u8; 6]);
        assert_eq!(released[13], checksum(&released[..13]));
        assert!(keyboard.pressed_keys().is_empty());
    }

    #[test]
    fn shifted_char_sets_and_clears_shift() {
        let mut keyboard = KeyboardState::new();
        let packet = keyboard.press_char('!').unwrap().expect("mapped char");
        assert_eq!(packet[5], modifiers::LSHIFT);
        assert_ne!(packet[7], 0);
        assert_eq!(keyboard.modifiers(), modifiers::LSHIFT);

        keyboard.release_char('!').unwrap();
        assert_eq!(keyboard.modifiers(), 0);
        assert!(keyboard.pressed_keys().is_empty());
    }

    #[test]
    fn duplicate_press_is_ignored_and_six_key_limit_holds() {
        let mut keyboard = KeyboardState::new();
        for usage in [0x04, 0x05, 0x04, 0x06, 0x07, 0x08, 0x09, 0x0A] {
            keyboard.press_usage(usage);
        }
        assert_eq!(
            keyboard.pressed_keys(),
            &[0x04, 0x05, 0x06, 0x07, 0x08, 0x09]
        );
        let packet = keyboard.packet(keyboard_flags::NONE).unwrap();
        assert_eq!(&packet[7..13], &[0x04, 0x05, 0x06, 0x07, 0x08, 0x09]);
    }

    #[test]
    fn release_all_clears_keys_and_modifiers() {
        let mut keyboard = KeyboardState::new();
        keyboard.set_modifier(modifiers::LCTRL | modifiers::LSHIFT, true);
        keyboard.press_usage(0x04);
        let packet = keyboard.packet(keyboard_flags::NONE).unwrap();
        assert_eq!(packet[5], modifiers::LCTRL | modifiers::LSHIFT);

        keyboard.release_all();
        assert_eq!(keyboard.modifiers(), 0);
        assert!(keyboard.pressed_keys().is_empty());
        let packet = keyboard.packet(keyboard_flags::NONE).unwrap();
        assert_eq!(&packet[5..13], &[0u8; 8]);
        assert_eq!(packet[13], checksum(&packet[..13]));
    }

    #[test]
    fn named_keys_resolve_through_core() {
        let mut keyboard = KeyboardState::new();
        let packet = keyboard.press_named("Enter").unwrap().expect("Enter");
        assert_eq!(packet[7], 0x28);
        assert!(keyboard.press_named("not-a-key").unwrap().is_none());
        keyboard.release_named("Enter").unwrap();
        assert!(keyboard.pressed_keys().is_empty());
    }
}
