//! Unified input router: host key/mouse events → Core CH9329 packets.
//!
//! [`InputRouter`] owns the keyboard and mouse state machines and tracks the
//! active mouse mode ([`MouseMode`]) plus physical keys that are currently
//! down, so the window layer can feed events and forward the returned
//! [`InputPacket`]s to the serial transport verbatim.
//!
//! Policies implemented here (plan Phase 5):
//! - US layout physical key → HID usage; left/right modifiers; macOS Command
//!   mapped to GUI (`MetaLeft`/`MetaRight` → `LGUI`/`RGUI`)
//! - auto-repeat: a press is sent once, repeats/duplicate presses are dropped,
//!   only a release clears the key
//! - focus loss / device switch: [`InputRouter::release_all`] always produces
//!   a full key-release packet (14 zero bytes) plus a button-release mouse
//!   packet in the active mode
//! - absolute mouse: window pointer → displayed video rect → 0..=4096,
//!   letterbox/pillarbox aware, out-of-rect clamped, button state kept across
//!   moves, wheel split into ±127 chunks
//! - relative mouse: accumulated deltas split into i8 chunks, coalesced and
//!   rate limited per flush
//! - mode switch: releasing everything in the old mode before changing

use openterface_core::input::{
    build_mouse_abs, build_mouse_rel, keyboard_flags, modifiers, mouse_buttons, PKT_APPLE_FN_SIZE,
    PKT_KEYBOARD_SIZE, PKT_MEDIA_SIZE, PKT_MOUSE_ABS_SIZE, PKT_MOUSE_REL_SIZE,
};
use openterface_core::CoreResult;

use crate::capture::MouseMode;
use crate::keymap::KeyboardState;
use crate::mouse::{
    MouseButton, MouseState, RelativeMotion, Viewport, DEFAULT_MAX_REL_PACKETS, REL_STEP,
};
use crate::physical::{modifier_bit, PhysicalKey};

/// Modifier state snapshot from a logical-key backend (e.g. egui/winit).
///
/// Logical backends usually expose only "a modifier is down" rather than left
/// vs right, so each flag maps to the left-hand modifier bit; macOS Command is
/// reported as `gui` and becomes `LGUI`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ModifierSnapshot {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub gui: bool,
}

impl ModifierSnapshot {
    /// Modifier bitmask with the left-hand bits.
    pub fn bits(self) -> u8 {
        let mut bits = modifiers::NONE;
        if self.ctrl {
            bits |= modifiers::LCTRL;
        }
        if self.shift {
            bits |= modifiers::LSHIFT;
        }
        if self.alt {
            bits |= modifiers::LALT;
        }
        if self.gui {
            bits |= modifiers::LGUI;
        }
        bits
    }
}

/// One complete packet ready to be sent as-is over the serial transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputPacket {
    Keyboard([u8; PKT_KEYBOARD_SIZE]),
    MouseAbsolute([u8; PKT_MOUSE_ABS_SIZE]),
    MouseRelative([u8; PKT_MOUSE_REL_SIZE]),
    Media([u8; PKT_MEDIA_SIZE]),
    AppleFn([u8; PKT_APPLE_FN_SIZE]),
}

impl InputPacket {
    /// Packet bytes (header + payload + checksum, already complete).
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            InputPacket::Keyboard(packet) => packet.as_slice(),
            InputPacket::MouseAbsolute(packet) => packet.as_slice(),
            InputPacket::MouseRelative(packet) => packet.as_slice(),
            InputPacket::Media(packet) => packet.as_slice(),
            InputPacket::AppleFn(packet) => packet.as_slice(),
        }
    }

    /// Short kind label for logs and tests.
    pub fn kind(&self) -> &'static str {
        match self {
            InputPacket::Keyboard(_) => "keyboard",
            InputPacket::MouseAbsolute(_) => "mouse_abs",
            InputPacket::MouseRelative(_) => "mouse_rel",
            InputPacket::Media(_) => "media",
            InputPacket::AppleFn(_) => "apple_fn",
        }
    }
}

/// Counters for diagnostics and `--preview --log`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InputStats {
    pub keyboard_packets: u64,
    pub mouse_absolute_packets: u64,
    pub mouse_relative_packets: u64,
    pub keys_pressed: u64,
    pub repeats_ignored: u64,
    pub relative_dropped_pixels: u64,
    pub release_all_count: u64,
}

/// Routes host key and mouse events to CH9329 packets.
#[derive(Debug, Clone)]
pub struct InputRouter {
    keyboard: KeyboardState,
    mouse: MouseState,
    keyboard_flags: u8,
    mode: MouseMode,
    pressed_physical: Vec<PhysicalKey>,
    last_abs: (u16, u16),
    has_abs_position: bool,
    relative: RelativeMotion,
    max_relative_packets: usize,
    stats: InputStats,
}

impl Default for InputRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl InputRouter {
    pub fn new() -> Self {
        Self {
            keyboard: KeyboardState::new(),
            mouse: MouseState::new(),
            keyboard_flags: keyboard_flags::NONE,
            mode: MouseMode::Absolute,
            pressed_physical: Vec::new(),
            last_abs: (0, 0),
            has_abs_position: false,
            relative: RelativeMotion::new(),
            max_relative_packets: DEFAULT_MAX_REL_PACKETS,
            stats: InputStats::default(),
        }
    }

    /// Router that always builds keyboard packets with explicit builder flags
    /// (e.g. `keyboard_flags::CH9329_WORKAROUND`).
    pub fn with_keyboard_flags(flags: u8) -> Self {
        Self {
            keyboard_flags: flags,
            ..Self::new()
        }
    }

    pub fn keyboard(&self) -> &KeyboardState {
        &self.keyboard
    }

    pub fn mouse(&self) -> &MouseState {
        &self.mouse
    }

    pub fn keyboard_flags(&self) -> u8 {
        self.keyboard_flags
    }

    pub fn mode(&self) -> MouseMode {
        self.mode
    }

    pub fn stats(&self) -> InputStats {
        self.stats
    }

    pub fn relative_motion(&self) -> &RelativeMotion {
        &self.relative
    }

    /// Set how many relative packets one flush may emit (minimum 1).
    pub fn set_max_relative_packets(&mut self, max_packets: usize) {
        self.max_relative_packets = max_packets.max(1);
    }

    /// Change the mouse packet mode without emitting packets.
    ///
    /// Callers that switch modes interactively should use
    /// [`InputRouter::switch_mode`] so pending buttons/keys are released
    /// first.
    pub fn set_mode(&mut self, mode: MouseMode) {
        self.mode = mode;
        self.mouse.release_all();
        self.relative.clear();
    }

    /// Switch mouse mode, releasing keys and buttons in the old mode first.
    pub fn switch_mode(&mut self, mode: MouseMode) -> CoreResult<Vec<InputPacket>> {
        if self.mode == mode {
            return Ok(Vec::new());
        }
        let packets = self.release_all()?;
        self.mode = mode;
        Ok(packets)
    }

    /// Apply a physical key press/release.
    ///
    /// Returns `Ok(None)` for auto-repeat/duplicate presses, unmapped keys and
    /// state changes that produce no new report (e.g. the 6-key limit).
    pub fn handle_key(
        &mut self,
        key: PhysicalKey,
        pressed: bool,
        repeat: bool,
    ) -> CoreResult<Option<InputPacket>> {
        if repeat {
            self.stats.repeats_ignored += 1;
            return Ok(None);
        }

        if let Some(mask) = modifier_bit(key) {
            if pressed {
                if self.keyboard.modifiers() & mask != 0 {
                    self.stats.repeats_ignored += 1;
                    return Ok(None);
                }
                self.keyboard.set_modifier(mask, true);
            } else {
                if self.keyboard.modifiers() & mask == 0 {
                    return Ok(None);
                }
                self.keyboard.set_modifier(mask, false);
            }
            return Ok(Some(self.emit_keyboard()?));
        }

        let Some(usage) = key.hid_usage() else {
            return Ok(None);
        };

        if pressed {
            if self.pressed_physical.contains(&key) {
                self.stats.repeats_ignored += 1;
                return Ok(None);
            }
            self.pressed_physical.push(key);
            let modifiers_before = self.keyboard.modifiers();
            let keys_before = self.keyboard.pressed_keys().to_vec();
            self.keyboard.press_usage(usage);
            if modifiers_before == self.keyboard.modifiers()
                && keys_before.as_slice() == self.keyboard.pressed_keys()
            {
                // 6-key rollover limit reached (or usage already present).
                return Ok(None);
            }
            self.stats.keys_pressed += 1;
        } else {
            let Some(index) = self.pressed_physical.iter().position(|down| *down == key) else {
                return Ok(None);
            };
            self.pressed_physical.remove(index);
            let keys_before = self.keyboard.pressed_keys().to_vec();
            self.keyboard.release_usage(usage);
            if keys_before.as_slice() == self.keyboard.pressed_keys() {
                return Ok(None);
            }
        }

        Ok(Some(self.emit_keyboard()?))
    }

    /// Synchronize modifier bits from a logical modifier snapshot.
    ///
    /// Intended for backends (egui) that report modifier state separately from
    /// key events; emits a keyboard packet only when the bitmask changed.
    pub fn sync_modifiers(
        &mut self,
        snapshot: ModifierSnapshot,
    ) -> CoreResult<Option<InputPacket>> {
        let desired = snapshot.bits();
        if self.keyboard.modifiers() == desired {
            return Ok(None);
        }
        self.keyboard.set_modifier_bits(desired);
        Ok(Some(self.emit_keyboard()?))
    }

    /// Move the absolute pointer to `viewport`'s mapped position.
    ///
    /// Only emits a packet in [`MouseMode::Absolute`] and only when the mapped
    /// 0..=4096 coordinate changed. Button state is preserved across moves
    /// (dragging).
    pub fn pointer_move(&mut self, viewport: Option<&Viewport>) -> CoreResult<Option<InputPacket>> {
        if self.mode != MouseMode::Absolute {
            return Ok(None);
        }
        let Some(viewport) = viewport else {
            return Ok(None);
        };
        let position = viewport.map();
        if self.has_abs_position && self.last_abs == position {
            return Ok(None);
        }
        self.last_abs = position;
        self.has_abs_position = true;
        let packet = build_mouse_abs(self.mouse.buttons(), position.0, position.1, 0)?;
        self.stats.mouse_absolute_packets += 1;
        Ok(Some(InputPacket::MouseAbsolute(packet)))
    }

    /// Press or release a mouse button.
    ///
    /// In absolute mode the packet carries the mapped viewport position; in
    /// relative mode a zero-delta relative report is emitted.
    pub fn pointer_button(
        &mut self,
        viewport: Option<&Viewport>,
        button: MouseButton,
        pressed: bool,
    ) -> CoreResult<Option<InputPacket>> {
        let was_down = self.mouse.is_button_down(button);
        if was_down == pressed {
            return Ok(None);
        }
        if self.mode == MouseMode::Absolute && viewport.is_none() {
            return Ok(None);
        }
        self.mouse.set_mouse_button(button, pressed);
        match self.mode {
            MouseMode::Absolute => {
                let position = viewport
                    .map(|viewport| viewport.map())
                    .unwrap_or(self.last_abs);
                self.last_abs = position;
                self.has_abs_position = true;
                let packet = build_mouse_abs(self.mouse.buttons(), position.0, position.1, 0)?;
                self.stats.mouse_absolute_packets += 1;
                Ok(Some(InputPacket::MouseAbsolute(packet)))
            }
            MouseMode::Relative => {
                let packet = build_mouse_rel(self.mouse.buttons(), 0, 0, 0)?;
                self.stats.mouse_relative_packets += 1;
                Ok(Some(InputPacket::MouseRelative(packet)))
            }
        }
    }

    /// Scroll the wheel by `lines` (positive = up in HID terms).
    pub fn wheel(&mut self, lines: i32) -> CoreResult<Vec<InputPacket>> {
        if lines == 0 {
            return Ok(Vec::new());
        }
        match self.mode {
            MouseMode::Absolute => {
                let mut packets = Vec::new();
                let mut remaining = lines;
                while remaining != 0 {
                    let step = remaining.clamp(-REL_STEP, REL_STEP) as i8;
                    remaining -= i32::from(step);
                    let (x, y) = if self.has_abs_position {
                        self.last_abs
                    } else {
                        (0, 0)
                    };
                    let packet = build_mouse_abs(self.mouse.buttons(), x, y, step)?;
                    self.stats.mouse_absolute_packets += 1;
                    packets.push(InputPacket::MouseAbsolute(packet));
                }
                Ok(packets)
            }
            MouseMode::Relative => {
                self.relative.accumulate_wheel(lines);
                self.flush_relative()
            }
        }
    }

    /// Accumulate raw relative mouse motion (ignored in absolute mode).
    pub fn motion_relative(&mut self, dx: f32, dy: f32) {
        if self.mode == MouseMode::Relative {
            self.relative.accumulate(dx, dy);
        }
    }

    /// Flush accumulated relative motion into packet(s).
    pub fn flush_relative(&mut self) -> CoreResult<Vec<InputPacket>> {
        if self.mode != MouseMode::Relative {
            return Ok(Vec::new());
        }
        let packets = self
            .relative
            .flush(&self.mouse, self.max_relative_packets)?;
        self.stats.relative_dropped_pixels = self.relative.dropped_pixels();
        self.stats.mouse_relative_packets += packets.len() as u64;
        Ok(packets
            .into_iter()
            .map(InputPacket::MouseRelative)
            .collect())
    }

    /// Release every key, modifier and mouse button (focus loss / device
    /// switch / shutdown).
    ///
    /// Always returns a keyboard all-release packet followed by a mouse button
    /// release packet for the active mode, even when the tracked state is
    /// already empty, so a missed release on the target is cleared.
    pub fn release_all(&mut self) -> CoreResult<Vec<InputPacket>> {
        self.keyboard.release_all();
        self.pressed_physical.clear();
        self.mouse.release_all();
        self.relative.clear();

        let keyboard_packet = self.emit_keyboard()?;
        let mouse_packet = match self.mode {
            MouseMode::Absolute => {
                let (x, y) = self.last_abs;
                let packet = build_mouse_abs(mouse_buttons::NONE, x, y, 0)?;
                self.stats.mouse_absolute_packets += 1;
                InputPacket::MouseAbsolute(packet)
            }
            MouseMode::Relative => {
                let packet = build_mouse_rel(mouse_buttons::NONE, 0, 0, 0)?;
                self.stats.mouse_relative_packets += 1;
                InputPacket::MouseRelative(packet)
            }
        };
        self.stats.release_all_count += 1;
        Ok(vec![keyboard_packet, mouse_packet])
    }

    fn emit_keyboard(&mut self) -> CoreResult<InputPacket> {
        let packet = self.keyboard.packet(self.keyboard_flags)?;
        self.stats.keyboard_packets += 1;
        Ok(InputPacket::Keyboard(packet))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mouse::ABS_MAX;
    use openterface_core::input::checksum;

    fn center_viewport() -> Viewport {
        Viewport::new(960.0, 540.0, 1920.0, 1080.0, 1920.0, 1080.0)
    }

    fn keyboard_bytes(packet: &InputPacket) -> &[u8] {
        match packet {
            InputPacket::Keyboard(bytes) => bytes.as_slice(),
            other => panic!("expected keyboard packet, got {}", other.kind()),
        }
    }

    fn valid_packet(bytes: &[u8]) {
        assert_eq!(bytes[0], 0x57);
        assert_eq!(bytes[1], 0xAB);
        assert_eq!(*bytes.last().unwrap(), checksum(&bytes[..bytes.len() - 1]));
    }

    #[test]
    fn physical_key_and_modifiers_produce_golden_keyboard_packets() {
        let mut router = InputRouter::new();

        let packet = router
            .handle_key(PhysicalKey::KeyA, true, false)
            .unwrap()
            .expect("KeyA press");
        let bytes = keyboard_bytes(&packet);
        assert_eq!(
            bytes,
            &[0x57, 0xAB, 0x00, 0x02, 0x08, 0x00, 0x00, 0x04, 0, 0, 0, 0, 0, 0x10]
        );
        valid_packet(bytes);

        // Shift down: modifier byte changes, key slot stays.
        let packet = router
            .handle_key(PhysicalKey::ShiftLeft, true, false)
            .unwrap()
            .expect("Shift press");
        assert_eq!(keyboard_bytes(&packet)[5], modifiers::LSHIFT);
        assert_eq!(keyboard_bytes(&packet)[7], 0x04);

        // Shift up: modifier clears while KeyA remains held.
        let packet = router
            .handle_key(PhysicalKey::ShiftLeft, false, false)
            .unwrap()
            .expect("Shift release");
        assert_eq!(keyboard_bytes(&packet)[5], 0);
        assert_eq!(keyboard_bytes(&packet)[7], 0x04);

        let packet = router
            .handle_key(PhysicalKey::KeyA, false, false)
            .unwrap()
            .expect("KeyA release");
        assert_eq!(&keyboard_bytes(&packet)[7..13], &[0u8; 6]);
        valid_packet(keyboard_bytes(&packet));
        assert_eq!(router.stats().keys_pressed, 1);
        assert_eq!(router.stats().keyboard_packets, 4);
    }

    #[test]
    fn left_right_modifiers_and_macos_command_to_gui() {
        let mut router = InputRouter::new();
        let packet = router
            .handle_key(PhysicalKey::MetaLeft, true, false)
            .unwrap()
            .expect("Command press");
        assert_eq!(keyboard_bytes(&packet)[5], modifiers::LGUI);
        router
            .handle_key(PhysicalKey::ControlRight, true, false)
            .unwrap();
        let packet = router
            .handle_key(PhysicalKey::ShiftRight, true, false)
            .unwrap()
            .expect("right shift");
        assert_eq!(
            keyboard_bytes(&packet)[5],
            modifiers::LGUI | modifiers::RCTRL | modifiers::RSHIFT
        );

        // Logical snapshot from egui: Command -> GUI (left-hand bits).
        let mut router = InputRouter::new();
        let packet = router
            .sync_modifiers(ModifierSnapshot {
                ctrl: true,
                shift: true,
                alt: false,
                gui: true,
            })
            .unwrap()
            .expect("modifier sync");
        assert_eq!(
            keyboard_bytes(&packet)[5],
            modifiers::LCTRL | modifiers::LSHIFT | modifiers::LGUI
        );
        // Same snapshot again does not resend.
        assert!(router
            .sync_modifiers(ModifierSnapshot {
                ctrl: true,
                shift: true,
                alt: false,
                gui: true,
            })
            .unwrap()
            .is_none());
        let packet = router
            .sync_modifiers(ModifierSnapshot::default())
            .unwrap()
            .expect("modifier release");
        assert_eq!(keyboard_bytes(&packet)[5], 0);
    }

    #[test]
    fn repeats_and_duplicate_presses_do_not_resend() {
        let mut router = InputRouter::new();
        assert!(router
            .handle_key(PhysicalKey::KeyB, true, false)
            .unwrap()
            .is_some());
        // OS auto-repeat.
        assert!(router
            .handle_key(PhysicalKey::KeyB, true, true)
            .unwrap()
            .is_none());
        // Duplicate press without the repeat flag (e.g. focus regained).
        assert!(router
            .handle_key(PhysicalKey::KeyB, true, false)
            .unwrap()
            .is_none());
        assert_eq!(router.keyboard().pressed_keys(), &[0x05]);
        assert_eq!(router.stats().repeats_ignored, 2);

        // Release clears the key once; a second release is a no-op.
        let packet = router
            .handle_key(PhysicalKey::KeyB, false, false)
            .unwrap()
            .expect("release");
        assert_eq!(&keyboard_bytes(&packet)[7..13], &[0u8; 6]);
        assert!(router
            .handle_key(PhysicalKey::KeyB, false, false)
            .unwrap()
            .is_none());
    }

    #[test]
    fn six_key_limit_holds_and_later_keys_can_still_be_pressed() {
        let mut router = InputRouter::new();
        for key in [
            PhysicalKey::KeyA,
            PhysicalKey::KeyB,
            PhysicalKey::KeyC,
            PhysicalKey::KeyD,
            PhysicalKey::KeyE,
            PhysicalKey::KeyF,
        ] {
            assert!(router.handle_key(key, true, false).unwrap().is_some());
        }
        // Seventh key is dropped by the 6-key rollover limit.
        assert!(router
            .handle_key(PhysicalKey::KeyG, true, false)
            .unwrap()
            .is_none());
        assert_eq!(router.keyboard().pressed_keys().len(), 6);
        // Releasing the dropped key is also a no-op.
        assert!(router
            .handle_key(PhysicalKey::KeyG, false, false)
            .unwrap()
            .is_none());
        assert_eq!(router.keyboard().pressed_keys().len(), 6);
        // Releasing a held key frees a slot.
        let packet = router
            .handle_key(PhysicalKey::KeyA, false, false)
            .unwrap()
            .expect("release");
        assert_eq!(
            &keyboard_bytes(&packet)[7..12],
            &[0x05, 0x06, 0x07, 0x08, 0x09]
        );
        assert!(router
            .handle_key(PhysicalKey::KeyG, true, false)
            .unwrap()
            .is_some());
    }

    #[test]
    fn release_all_sends_all_release_packets_and_clears_state() {
        let mut router = InputRouter::new();
        router
            .handle_key(PhysicalKey::ControlLeft, true, false)
            .unwrap();
        router.handle_key(PhysicalKey::KeyC, true, false).unwrap();
        router
            .pointer_button(Some(&center_viewport()), MouseButton::Left, true)
            .unwrap();

        let packets = router.release_all().unwrap();
        assert_eq!(packets.len(), 2);
        assert_eq!(
            keyboard_bytes(&packets[0]),
            &[0x57, 0xAB, 0x00, 0x02, 0x08, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0x0C]
        );
        valid_packet(keyboard_bytes(&packets[0]));
        match &packets[1] {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(bytes[6], 0, "left button released");
                assert_eq!(bytes[7], 0x00);
                assert_eq!(bytes[8], 0x08);
                assert_eq!(bytes[9], 0x00);
                assert_eq!(bytes[10], 0x08);
                valid_packet(bytes);
            }
            other => panic!("expected absolute mouse release, got {}", other.kind()),
        }
        assert_eq!(router.keyboard().modifiers(), 0);
        assert!(router.keyboard().pressed_keys().is_empty());
        assert_eq!(router.mouse().buttons(), 0);
        assert_eq!(router.stats().release_all_count, 1);

        // Releasing the already-released key is a no-op now.
        assert!(router
            .handle_key(PhysicalKey::KeyC, false, false)
            .unwrap()
            .is_none());
    }

    #[test]
    fn release_all_in_relative_mode_uses_zero_delta_relative_packet() {
        let mut router = InputRouter::new();
        router.set_mode(MouseMode::Relative);
        router
            .pointer_button(None, MouseButton::Right, true)
            .unwrap();
        router.motion_relative(50.0, 20.0);
        let packets = router.release_all().unwrap();
        assert_eq!(packets.len(), 2);
        match &packets[1] {
            InputPacket::MouseRelative(bytes) => {
                assert_eq!(bytes[6], 0);
                assert_eq!(bytes[7], 0);
                assert_eq!(bytes[8], 0);
                assert_eq!(bytes[9], 0);
                valid_packet(bytes);
            }
            other => panic!("expected relative release, got {}", other.kind()),
        }
        assert!(router.relative_motion().is_empty());
        assert!(router.flush_relative().unwrap().is_empty());
    }

    #[test]
    fn absolute_pointer_maps_letterbox_and_keeps_buttons_across_moves() {
        let mut router = InputRouter::new();
        // 4:3 window showing 16:9 video -> letterbox top/bottom.
        let top_bar = Viewport::new(500.0, 10.0, 1000.0, 1000.0, 1920.0, 1080.0);
        let packet = router
            .pointer_move(Some(&top_bar))
            .unwrap()
            .expect("first move emits");
        match &packet {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(
                    (bytes[7], bytes[8], bytes[9], bytes[10]),
                    (0x00, 0x08, 0x00, 0x00)
                );
                valid_packet(bytes);
            }
            other => panic!("expected absolute, got {}", other.kind()),
        }

        // Moving within the same clamp region does not resend.
        assert!(router.pointer_move(Some(&top_bar)).unwrap().is_none());

        // Drag: press left at the center, move to bottom-right and keep LEFT.
        let center = Viewport::new(495.0, 495.0, 1000.0, 1000.0, 1920.0, 1080.0);
        let press = router
            .pointer_button(Some(&center), MouseButton::Left, true)
            .unwrap()
            .expect("press");
        match &press {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(bytes[6], mouse_buttons::LEFT);
                let x = u16::from_le_bytes([bytes[7], bytes[8]]);
                let y = u16::from_le_bytes([bytes[9], bytes[10]]);
                assert_eq!((x, y), (2028, 2012));
            }
            other => panic!("expected absolute, got {}", other.kind()),
        }
        let corner = Viewport::new(1200.0, 1200.0, 1000.0, 1000.0, 1920.0, 1080.0);
        let drag = router
            .pointer_move(Some(&corner))
            .unwrap()
            .expect("drag move");
        match &drag {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(bytes[6], mouse_buttons::LEFT, "button held while moving");
                assert_eq!(u16::from_le_bytes([bytes[7], bytes[8]]), ABS_MAX);
                assert_eq!(u16::from_le_bytes([bytes[9], bytes[10]]), ABS_MAX);
            }
            other => panic!("expected absolute, got {}", other.kind()),
        }
        // Duplicate press is ignored.
        assert!(router
            .pointer_button(Some(&corner), MouseButton::Left, true)
            .unwrap()
            .is_none());
        let release = router
            .pointer_button(Some(&corner), MouseButton::Left, false)
            .unwrap()
            .expect("release");
        match &release {
            InputPacket::MouseAbsolute(bytes) => assert_eq!(bytes[6], 0),
            other => panic!("expected absolute, got {}", other.kind()),
        }
    }

    #[test]
    fn wheel_splits_into_chunks_in_both_modes() {
        let mut router = InputRouter::new();
        let center = Viewport::new(960.0, 540.0, 1920.0, 1080.0, 1920.0, 1080.0);
        router.pointer_move(Some(&center)).unwrap();

        let packets = router.wheel(-1).unwrap();
        assert_eq!(packets.len(), 1);
        match &packets[0] {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(bytes[11] as i8, -1);
                valid_packet(bytes);
            }
            other => panic!("expected absolute, got {}", other.kind()),
        }

        let packets = router.wheel(300).unwrap();
        let wheels: Vec<i32> = packets
            .iter()
            .map(|packet| match packet {
                InputPacket::MouseAbsolute(bytes) => i32::from(bytes[11] as i8),
                other => panic!("expected absolute, got {}", other.kind()),
            })
            .collect();
        assert_eq!(wheels, vec![127, 127, 46]);
        assert!(router.wheel(0).unwrap().is_empty());

        // Relative mode: wheel without motion still produces a packet.
        router.set_mode(MouseMode::Relative);
        let packets = router.wheel(3).unwrap();
        assert_eq!(packets.len(), 1);
        match &packets[0] {
            InputPacket::MouseRelative(bytes) => {
                assert_eq!(bytes[7], 0);
                assert_eq!(bytes[8], 0);
                assert_eq!(bytes[9] as i8, 3);
            }
            other => panic!("expected relative, got {}", other.kind()),
        }
    }

    #[test]
    fn relative_mode_coalesces_splits_and_rate_limits_motion() {
        let mut router = InputRouter::new();
        // Absolute mode ignores relative motion.
        router.motion_relative(100.0, 100.0);
        assert!(router.flush_relative().unwrap().is_empty());

        router.set_mode(MouseMode::Relative);
        router.set_max_relative_packets(4);
        router.motion_relative(2000.0, -100.0);
        let packets = router.flush_relative().unwrap();
        assert_eq!(packets.len(), 4);
        let mut dx_total = 0i32;
        let mut dy_total = 0i32;
        for packet in &packets {
            match packet {
                InputPacket::MouseRelative(bytes) => {
                    valid_packet(bytes);
                    dx_total += i32::from(bytes[7] as i8);
                    dy_total += i32::from(bytes[8] as i8);
                }
                other => panic!("expected relative, got {}", other.kind()),
            }
        }
        assert_eq!(dx_total, 4 * 127);
        assert_eq!(dy_total, -100);
        assert_eq!(router.stats().relative_dropped_pixels, 2000 - 4 * 127);
        assert_eq!(router.stats().mouse_relative_packets, 4);
        assert!(router.flush_relative().unwrap().is_empty());

        // A normal delta beyond 255 counts still splits into 3 packets.
        router.motion_relative(260.0, 0.0);
        let packets = router.flush_relative().unwrap();
        assert_eq!(packets.len(), 3);
    }

    #[test]
    fn switch_mode_releases_old_mode_state_before_changing() {
        let mut router = InputRouter::new();
        let center = center_viewport();
        router
            .pointer_button(Some(&center), MouseButton::Left, true)
            .unwrap();
        router.handle_key(PhysicalKey::KeyQ, true, false).unwrap();

        let packets = router.switch_mode(MouseMode::Relative).unwrap();
        assert_eq!(packets.len(), 2);
        assert_eq!(&keyboard_bytes(&packets[0])[7..13], &[0u8; 6]);
        match &packets[1] {
            InputPacket::MouseAbsolute(bytes) => assert_eq!(bytes[6], 0),
            other => panic!("expected absolute release, got {}", other.kind()),
        }
        assert_eq!(router.mode(), MouseMode::Relative);
        assert_eq!(router.mouse().buttons(), 0);
        assert!(router.keyboard().pressed_keys().is_empty());

        // Switching to the same mode is a no-op.
        assert!(router.switch_mode(MouseMode::Relative).unwrap().is_empty());

        // Relative button press works without a viewport.
        let press = router
            .pointer_button(None, MouseButton::Right, true)
            .unwrap()
            .expect("relative press");
        match &press {
            InputPacket::MouseRelative(bytes) => {
                assert_eq!(bytes[6], mouse_buttons::RIGHT);
                assert_eq!((bytes[7], bytes[8]), (0, 0));
            }
            other => panic!("expected relative, got {}", other.kind()),
        }

        let back = router.switch_mode(MouseMode::Absolute).unwrap();
        assert_eq!(back.len(), 2);
        match &back[1] {
            InputPacket::MouseRelative(bytes) => assert_eq!(bytes[6], 0),
            other => panic!("expected relative release, got {}", other.kind()),
        }
        assert_eq!(router.mode(), MouseMode::Absolute);
    }
}
