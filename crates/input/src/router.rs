//! Unified input router: host key/mouse events → Core CH9329 packets.
//!
//! [`InputRouter`] owns the keyboard and mouse state machines and tracks the
//! active mouse mode ([`MouseMode`]) plus physical keys that are currently
//! down, so the window layer can feed events and forward the returned
//! [`InputPacket`]s to the serial transport verbatim.
//!
//! Policies implemented here (plan Phase 5 + keyboard layout Phase 2):
//! - target keyboard layout mapping: logical key / character first (Shift from
//!   `need_shift_keys`, AltGr from `need_altgr_keys`/`RALT`), falling back to
//!   the US physical key table when no logical information is available or the
//!   character is not mapped by the active layout
//! - auto-injected character modifiers (Shift/AltGr) are tracked per pressed
//!   physical key and released precisely; host modifiers (Ctrl/Alt/GUI/Shift)
//!   are tracked separately so host shortcuts use the layout `key_map` without
//!   character modifiers
//! - left/right modifiers; macOS Command mapped to GUI
//!   (`MetaLeft`/`MetaRight` → `LGUI`/`RGUI`)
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

use openterface_kvm_essential_core::input::{
    build_mouse_abs, build_mouse_abs_ext, build_mouse_rel, build_mouse_rel_ext, keyboard_flags,
    modifiers, mouse_buttons, PKT_APPLE_FN_SIZE, PKT_KEYBOARD_SIZE, PKT_MEDIA_SIZE,
    PKT_MOUSE_ABS_SIZE, PKT_MOUSE_REL_SIZE,
};
use openterface_kvm_essential_core::CoreResult;

use crate::capture::MouseMode;
use crate::keymap::{KeyboardState, MAX_PRESSED_KEYS};
use crate::layout::{builtin_default_layout, HostModifiers, KeyboardLayout, ResolvedStep};
use crate::mouse::{
    split_axis, MouseButton, MouseState, RelativeMotion, Viewport, ABS_MAX, DEFAULT_MAX_REL_PACKETS,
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

/// Layout-aware key event fed to [`InputRouter::handle_layout_key`].
///
/// `key` is always the physical position (used for press/release tracking);
/// `logical_key` and `text` carry the host's logical key name and character
/// when the window backend provides them. Missing or unresolvable logical
/// information falls back to the physical US usage table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutKeyInput<'a> {
    pub key: PhysicalKey,
    /// Host logical key name (`Key_A`, `A`, `Key_Dead_Acute`, ...), if known.
    pub logical_key: Option<&'a str>,
    /// Character produced by the press (egui `Event::Text`), if any.
    pub text: Option<char>,
    pub pressed: bool,
    pub repeat: bool,
    /// Host modifier state at the time of the event (shortcut detection).
    pub host_modifiers: HostModifiers,
}

impl<'a> LayoutKeyInput<'a> {
    /// Physical-only key input (host shortcut detection sees no modifiers).
    pub fn new(key: PhysicalKey, pressed: bool) -> Self {
        Self {
            key,
            logical_key: None,
            text: None,
            pressed,
            repeat: false,
            host_modifiers: HostModifiers::NONE,
        }
    }

    pub fn with_logical_key(mut self, logical_key: &'a str) -> Self {
        self.logical_key = Some(logical_key);
        self
    }

    pub fn with_text(mut self, text: char) -> Self {
        self.text = Some(text);
        self
    }

    pub fn with_host_modifiers(mut self, host_modifiers: HostModifiers) -> Self {
        self.host_modifiers = host_modifiers;
        self
    }

    pub fn with_repeat(mut self, repeat: bool) -> Self {
        self.repeat = repeat;
        self
    }
}

/// A physical key currently held down, with the target report it produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PressedKey {
    key: PhysicalKey,
    usage: u8,
    /// Character-level modifiers (Shift/AltGr) injected on behalf of this key.
    auto_modifiers: u8,
}

/// Modifier bits the router may inject for character mapping.
const AUTO_MODIFIER_MASK: u8 = modifiers::LSHIFT | modifiers::RALT;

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
    layout: KeyboardLayout,
    mode: MouseMode,
    pressed_keys: Vec<PressedKey>,
    /// Host-synchronized modifier bits (from physical modifier keys or
    /// [`InputRouter::sync_modifiers`]), without layout-injected modifiers.
    host_modifier_bits: u8,
    /// Layout-injected character modifiers currently held (OR of the pressed
    /// keys' `auto_modifiers`).
    auto_modifiers: u8,
    last_abs: (u16, u16),
    has_abs_position: bool,
    relative: RelativeMotion,
    max_relative_packets: usize,
    /// Firmware advertises the mouse extension (Button 4/5 + AC Pan). When
    /// false, legacy frames are emitted and extension inputs are ignored.
    mouse_ext: bool,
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
            layout: builtin_default_layout().clone(),
            mode: MouseMode::Absolute,
            pressed_keys: Vec::new(),
            host_modifier_bits: modifiers::NONE,
            auto_modifiers: modifiers::NONE,
            last_abs: (0, 0),
            has_abs_position: false,
            relative: RelativeMotion::new(),
            max_relative_packets: DEFAULT_MAX_REL_PACKETS,
            mouse_ext: false,
            stats: InputStats::default(),
        }
    }

    /// Router initialized with a specific target keyboard layout.
    pub fn with_layout(layout: KeyboardLayout) -> Self {
        Self {
            layout,
            ..Self::new()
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

    /// Active target keyboard layout.
    pub fn layout(&self) -> &KeyboardLayout {
        &self.layout
    }

    /// Switch the target keyboard layout, releasing every key/button first.
    ///
    /// Always emits the full release packets (see [`InputRouter::release_all`])
    /// so held keys and auto-injected Shift/AltGr cannot stick on the target
    /// under the old layout.
    pub fn set_layout(&mut self, layout: KeyboardLayout) -> CoreResult<Vec<InputPacket>> {
        let packets = self.release_all()?;
        self.layout = layout;
        Ok(packets)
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

    /// True when mouse frames use the firmware extension (Button 4/5 + AC Pan).
    pub fn mouse_extension(&self) -> bool {
        self.mouse_ext
    }

    /// Enable or disable extended mouse frames.
    ///
    /// Disabling releases any held Back/Forward bits so they cannot stick on
    /// a target that does not understand the extension.
    pub fn set_mouse_extension(&mut self, enabled: bool) {
        self.mouse_ext = enabled;
        if !enabled {
            self.mouse
                .set_button(mouse_buttons::BACK | mouse_buttons::FORWARD, false);
        }
    }

    fn abs_packet(
        &self,
        buttons: u8,
        x: u16,
        y: u16,
        wheel: i8,
        hpan: i8,
    ) -> CoreResult<[u8; PKT_MOUSE_ABS_SIZE]> {
        if self.mouse_ext {
            build_mouse_abs_ext(buttons, x, y, wheel, hpan)
        } else {
            build_mouse_abs(buttons, x, y, wheel)
        }
    }

    fn rel_packet(
        &self,
        buttons: u8,
        dx: i8,
        dy: i8,
        wheel: i8,
        hpan: i8,
    ) -> CoreResult<[u8; PKT_MOUSE_REL_SIZE]> {
        if self.mouse_ext {
            build_mouse_rel_ext(buttons, dx, dy, wheel, hpan)
        } else {
            build_mouse_rel(buttons, dx, dy, wheel)
        }
    }

    fn button_supported(&self, button: MouseButton) -> bool {
        !button.requires_mouse_extension() || self.mouse_ext
    }

    /// Set how many relative packets one flush may emit (minimum 1).
    pub fn set_max_relative_packets(&mut self, max_packets: usize) {
        self.max_relative_packets = max_packets.max(1);
    }

    /// Change the mouse packet mode without emitting packets.
    ///
    /// Callers that switch modes interactively should use
    /// [`InputRouter::switch_mode`] so pending buttons/keys are released
    /// first. Any layout-injected modifiers are dropped so they cannot stick.
    pub fn set_mode(&mut self, mode: MouseMode) {
        self.mode = mode;
        self.mouse.release_all();
        self.relative.clear();
        if self.auto_modifiers != modifiers::NONE {
            self.auto_modifiers = modifiers::NONE;
            self.apply_modifiers();
        }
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

    /// Apply a physical key press/release using the physical (US) table.
    ///
    /// Legacy entry point kept for callers/tests without logical key
    /// information; equivalent to [`InputRouter::handle_layout_key`] with no
    /// logical key, text or host modifiers, so the active layout never changes
    /// its positional behavior.
    ///
    /// Returns `Ok(None)` for auto-repeat/duplicate presses, unmapped keys and
    /// state changes that produce no new report (e.g. the 6-key limit).
    pub fn handle_key(
        &mut self,
        key: PhysicalKey,
        pressed: bool,
        repeat: bool,
    ) -> CoreResult<Option<InputPacket>> {
        self.handle_layout_key(LayoutKeyInput::new(key, pressed).with_repeat(repeat))
    }

    /// Apply a layout-aware key press/release.
    ///
    /// Resolution order (plan K2/K3):
    /// 1. `text` character through the target layout `char_mapping`/
    ///    `unicode_map` (single-step mappings only; dead-key sequences are not
    ///    typed as a single key press),
    /// 2. `logical_key` through the target layout `key_map`/character table
    ///    (host Ctrl/Alt/GUI held skips character modifiers: shortcut rule),
    /// 3. physical US usage table fallback.
    ///
    /// Character-level Shift/AltGr bits are injected while the key is held and
    /// cleared precisely when that key is released; host modifier bits set by
    /// [`InputRouter::sync_modifiers`] are preserved.
    pub fn handle_layout_key(
        &mut self,
        input: LayoutKeyInput<'_>,
    ) -> CoreResult<Option<InputPacket>> {
        let LayoutKeyInput {
            key,
            logical_key,
            text,
            pressed,
            repeat,
            host_modifiers,
        } = input;

        if repeat {
            self.stats.repeats_ignored += 1;
            return Ok(None);
        }

        if let Some(mask) = modifier_bit(key) {
            if pressed {
                if self.host_modifier_bits & mask != 0 {
                    self.stats.repeats_ignored += 1;
                    return Ok(None);
                }
                self.host_modifier_bits |= mask;
            } else {
                if self.host_modifier_bits & mask == 0 {
                    return Ok(None);
                }
                self.host_modifier_bits &= !mask;
            }
            self.apply_modifiers();
            return Ok(Some(self.emit_keyboard()?));
        }

        let Some(resolved) = self.resolve_layout_key(key, logical_key, text, host_modifiers) else {
            return Ok(None);
        };
        if resolved.usage == 0 {
            return Ok(None);
        }
        let usage = resolved.usage;

        if pressed {
            if self.pressed_keys.iter().any(|entry| entry.key == key) {
                self.stats.repeats_ignored += 1;
                return Ok(None);
            }
            let auto_modifiers = resolved.modifiers & AUTO_MODIFIER_MASK;
            let mut keys_before = [0u8; MAX_PRESSED_KEYS];
            let before = self.keyboard.pressed_keys();
            let before_len = before.len();
            keys_before[..before_len].copy_from_slice(before);
            self.pressed_keys.push(PressedKey {
                key,
                usage,
                auto_modifiers,
            });
            self.recompute_auto_modifiers();
            self.apply_modifiers();
            self.keyboard.press_usage(usage);
            if self.keyboard.pressed_keys() == &keys_before[..before_len] {
                // 6-key rollover limit reached (or usage already present):
                // keep the key tracked so its release is a no-op, but drop the
                // modifiers injected for a key that never reached the report.
                if let Some(entry) = self.pressed_keys.last_mut() {
                    entry.auto_modifiers = modifiers::NONE;
                }
                self.recompute_auto_modifiers();
                self.apply_modifiers();
                return Ok(None);
            }
            self.stats.keys_pressed += 1;
        } else {
            let Some(index) = self.pressed_keys.iter().position(|entry| entry.key == key) else {
                return Ok(None);
            };
            let entry = self.pressed_keys.remove(index);
            let modifiers_before = self.keyboard.modifiers();
            let mut keys_before = [0u8; MAX_PRESSED_KEYS];
            let before = self.keyboard.pressed_keys();
            let before_len = before.len();
            keys_before[..before_len].copy_from_slice(before);
            self.keyboard.release_usage(entry.usage);
            self.recompute_auto_modifiers();
            self.apply_modifiers();
            if modifiers_before == self.keyboard.modifiers()
                && self.keyboard.pressed_keys() == &keys_before[..before_len]
            {
                return Ok(None);
            }
        }

        Ok(Some(self.emit_keyboard()?))
    }

    /// Synchronize modifier bits from a logical modifier snapshot.
    ///
    /// Intended for backends (egui) that report modifier state separately from
    /// key events; emits a keyboard packet only when the effective bitmask
    /// changed. Layout-injected character modifiers are OR-ed on top of the
    /// snapshot so host modifier sync never clears auto Shift/AltGr while the
    /// corresponding key is still held.
    pub fn sync_modifiers(
        &mut self,
        snapshot: ModifierSnapshot,
    ) -> CoreResult<Option<InputPacket>> {
        self.host_modifier_bits = snapshot.bits();
        let effective = self.host_modifier_bits | self.auto_modifiers;
        if self.keyboard.modifiers() == effective {
            return Ok(None);
        }
        self.keyboard.set_modifier_bits(effective);
        Ok(Some(self.emit_keyboard()?))
    }

    /// Resolve one key event to its target usage and injected modifiers.
    fn resolve_layout_key(
        &self,
        key: PhysicalKey,
        logical_key: Option<&str>,
        text: Option<char>,
        host_modifiers: HostModifiers,
    ) -> Option<ResolvedStep> {
        let host = self.effective_host_modifiers(host_modifiers);
        if !host.is_shortcut() {
            if let Some(ch) = text {
                if let Some(step) = self.layout.single_step_for_char(ch) {
                    return Some(step);
                }
            }
        }
        if let Some(name) = logical_key {
            if let Some(step) = self.layout.usage_for_logical_key(name, host) {
                return Some(step);
            }
        }
        key.hid_usage().map(|usage| ResolvedStep {
            usage,
            modifiers: modifiers::NONE,
        })
    }

    /// Host modifiers reported by the event unioned with the tracked host bits.
    fn effective_host_modifiers(&self, input: HostModifiers) -> HostModifiers {
        let bits = self.host_modifier_bits | input.bits();
        HostModifiers {
            ctrl: input.ctrl || bits & (modifiers::LCTRL | modifiers::RCTRL) != 0,
            shift: input.shift || bits & (modifiers::LSHIFT | modifiers::RSHIFT) != 0,
            alt: input.alt || bits & (modifiers::LALT | modifiers::RALT) != 0,
            gui: input.gui || bits & (modifiers::LGUI | modifiers::RGUI) != 0,
        }
    }

    fn recompute_auto_modifiers(&mut self) {
        self.auto_modifiers = self
            .pressed_keys
            .iter()
            .fold(modifiers::NONE, |bits, entry| bits | entry.auto_modifiers);
    }

    fn apply_modifiers(&mut self) {
        self.keyboard
            .set_modifier_bits(self.host_modifier_bits | self.auto_modifiers);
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
        let packet = self.abs_packet(self.mouse.buttons(), position.0, position.1, 0, 0)?;
        self.stats.mouse_absolute_packets += 1;
        Ok(Some(InputPacket::MouseAbsolute(packet)))
    }

    /// Press or release a mouse button.
    ///
    /// In absolute mode the packet carries the mapped viewport position; in
    /// relative mode a zero-delta relative report is emitted. Button 4/5 are
    /// ignored when the firmware does not advertise the mouse extension.
    pub fn pointer_button(
        &mut self,
        viewport: Option<&Viewport>,
        button: MouseButton,
        pressed: bool,
    ) -> CoreResult<Option<InputPacket>> {
        if !self.button_supported(button) {
            return Ok(None);
        }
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
                let packet = self.abs_packet(self.mouse.buttons(), position.0, position.1, 0, 0)?;
                self.stats.mouse_absolute_packets += 1;
                Ok(Some(InputPacket::MouseAbsolute(packet)))
            }
            MouseMode::Relative => {
                let packet = self.rel_packet(self.mouse.buttons(), 0, 0, 0, 0)?;
                self.stats.mouse_relative_packets += 1;
                Ok(Some(InputPacket::MouseRelative(packet)))
            }
        }
    }

    /// Move the absolute pointer to programmatic 0..=4096 coordinates.
    ///
    /// Used by direct-control inputs (MCP) that have no window pointer; only
    /// emits in absolute mode and clamps out-of-range values.
    pub fn pointer_absolute(&mut self, x: u16, y: u16) -> CoreResult<Option<InputPacket>> {
        if self.mode != MouseMode::Absolute {
            return Ok(None);
        }
        let position = (x.min(ABS_MAX), y.min(ABS_MAX));
        self.last_abs = position;
        self.has_abs_position = true;
        let packet = self.abs_packet(self.mouse.buttons(), position.0, position.1, 0, 0)?;
        self.stats.mouse_absolute_packets += 1;
        Ok(Some(InputPacket::MouseAbsolute(packet)))
    }

    /// Press or release a mouse button at the last absolute position.
    ///
    /// Unlike [`InputRouter::pointer_button`] this does not need a viewport
    /// event: absolute mode reuses the last position set by
    /// [`InputRouter::pointer_absolute`] or [`InputRouter::pointer_move`]
    /// (falling back to the origin).
    pub fn pointer_button_injected(
        &mut self,
        button: MouseButton,
        pressed: bool,
    ) -> CoreResult<Option<InputPacket>> {
        if !self.button_supported(button) {
            return Ok(None);
        }
        if self.mouse.is_button_down(button) == pressed {
            return Ok(None);
        }
        self.mouse.set_mouse_button(button, pressed);
        match self.mode {
            MouseMode::Absolute => {
                let (x, y) = if self.has_abs_position {
                    self.last_abs
                } else {
                    (0, 0)
                };
                self.last_abs = (x, y);
                self.has_abs_position = true;
                let packet = self.abs_packet(self.mouse.buttons(), x, y, 0, 0)?;
                self.stats.mouse_absolute_packets += 1;
                Ok(Some(InputPacket::MouseAbsolute(packet)))
            }
            MouseMode::Relative => {
                let packet = self.rel_packet(self.mouse.buttons(), 0, 0, 0, 0)?;
                self.stats.mouse_relative_packets += 1;
                Ok(Some(InputPacket::MouseRelative(packet)))
            }
        }
    }

    /// Scroll the wheel by `lines` (positive = up in HID terms).
    pub fn wheel(&mut self, lines: i32) -> CoreResult<Vec<InputPacket>> {
        self.wheel_pan(lines, 0)
    }

    /// Scroll vertically and horizontally in one frame.
    ///
    /// `vertical` is positive = wheel up; `horizontal` is AC Pan lines,
    /// positive = pan right. Both axes share packets (split into ±127 chunks
    /// in absolute mode, accumulated in relative mode). Horizontal pan is
    /// ignored when the firmware does not advertise the mouse extension.
    pub fn wheel_pan(&mut self, vertical: i32, horizontal: i32) -> CoreResult<Vec<InputPacket>> {
        let horizontal = if self.mouse_ext { horizontal } else { 0 };
        if vertical == 0 && horizontal == 0 {
            return Ok(Vec::new());
        }
        match self.mode {
            MouseMode::Absolute => {
                let xs = split_axis(horizontal);
                let ys = split_axis(vertical);
                let count = xs.len().max(ys.len());
                let mut packets = Vec::with_capacity(count);
                let (x, y) = if self.has_abs_position {
                    self.last_abs
                } else {
                    (0, 0)
                };
                for index in 0..count {
                    let wheel = ys.get(index).copied().unwrap_or(0);
                    let hpan = xs.get(index).copied().unwrap_or(0);
                    let packet = self.abs_packet(self.mouse.buttons(), x, y, wheel, hpan)?;
                    self.stats.mouse_absolute_packets += 1;
                    packets.push(InputPacket::MouseAbsolute(packet));
                }
                Ok(packets)
            }
            MouseMode::Relative => {
                if vertical != 0 {
                    self.relative.accumulate_wheel(vertical);
                }
                if horizontal != 0 {
                    self.relative.accumulate_hpan(horizontal);
                }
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
        let packets =
            self.relative
                .flush_mode(&self.mouse, self.max_relative_packets, self.mouse_ext)?;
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
        self.pressed_keys.clear();
        self.host_modifier_bits = modifiers::NONE;
        self.auto_modifiers = modifiers::NONE;
        self.mouse.release_all();
        self.relative.clear();

        let keyboard_packet = self.emit_keyboard()?;
        let mouse_packet = match self.mode {
            MouseMode::Absolute => {
                let (x, y) = self.last_abs;
                let packet = self.abs_packet(mouse_buttons::NONE, x, y, 0, 0)?;
                self.stats.mouse_absolute_packets += 1;
                InputPacket::MouseAbsolute(packet)
            }
            MouseMode::Relative => {
                let packet = self.rel_packet(mouse_buttons::NONE, 0, 0, 0, 0)?;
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
    use openterface_kvm_essential_core::input::checksum;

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

    fn layout_router(id: &str) -> InputRouter {
        let catalog = crate::layout::LayoutCatalog::builtin();
        let layout = catalog
            .get(id)
            .unwrap_or_else(|| panic!("layout {id}"))
            .clone();
        InputRouter::with_layout(layout)
    }

    fn press_layout_bytes(id: &str, input: LayoutKeyInput<'_>) -> (u8, u8) {
        let mut router = layout_router(id);
        let packet = router
            .handle_layout_key(input)
            .unwrap()
            .expect("mapped press packet");
        let bytes = keyboard_bytes(&packet);
        valid_packet(bytes);
        (bytes[5], bytes[7])
    }

    #[test]
    fn layout_key_resolution_maps_us_de_fr_uk_and_jp_keys() {
        use crate::layout::HostModifiers;
        let none = HostModifiers::NONE;
        let cases: Vec<(&str, LayoutKeyInput<'_>, u8, u8)> = vec![
            // US QWERTY: character first, then logical key table.
            (
                "qwerty_us",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('!'),
                modifiers::LSHIFT,
                0x1E,
            ),
            (
                "qwerty_us",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_logical_key("Key_A"),
                0,
                0x04,
            ),
            (
                "qwerty_us",
                LayoutKeyInput::new(PhysicalKey::Enter, true).with_logical_key("Enter"),
                0,
                0x28,
            ),
            (
                "qwerty_us",
                LayoutKeyInput::new(PhysicalKey::Space, true).with_text(' '),
                0,
                0x2C,
            ),
            // German QWERTZ: Y/Z swap, umlauts, AltGr symbols and unicode_map.
            (
                "qwertz_de",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('y'),
                0,
                0x1D,
            ),
            (
                "qwertz_de",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('z'),
                0,
                0x1C,
            ),
            (
                "qwertz_de",
                LayoutKeyInput::new(PhysicalKey::KeyZ, true).with_logical_key("Key_Y"),
                0,
                0x1D,
            ),
            (
                "qwertz_de",
                LayoutKeyInput::new(PhysicalKey::KeyY, true).with_logical_key("Key_Z"),
                0,
                0x1C,
            ),
            (
                "qwertz_de",
                LayoutKeyInput::new(PhysicalKey::KeyA, true)
                    .with_text('@')
                    .with_host_modifiers(none),
                modifiers::RALT,
                0x14,
            ),
            (
                "qwertz_de",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('ä'),
                0,
                0x34,
            ),
            (
                "qwertz_de",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('Ä'),
                modifiers::LSHIFT,
                0x34,
            ),
            (
                "qwertz_de",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('ß'),
                0,
                0x2D,
            ),
            (
                "qwertz_de",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('€'),
                modifiers::RALT,
                0x08,
            ),
            (
                "qwertz_de",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('µ'),
                modifiers::RALT,
                0x10,
            ),
            (
                "qwertz_de",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('['),
                modifiers::RALT,
                0x25,
            ),
            // French AZERTY: A/Q swap, shifted digits, dead-key letters, €.
            (
                "azerty_fr",
                LayoutKeyInput::new(PhysicalKey::KeyQ, true).with_logical_key("Key_A"),
                0,
                0x14,
            ),
            (
                "azerty_fr",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_logical_key("Key_Q"),
                0,
                0x04,
            ),
            (
                "azerty_fr",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('1'),
                modifiers::LSHIFT,
                0x1E,
            ),
            (
                "azerty_fr",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('é'),
                0,
                0x1F,
            ),
            (
                "azerty_fr",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('ç'),
                0,
                0x26,
            ),
            (
                "azerty_fr",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('@'),
                modifiers::RALT,
                0x27,
            ),
            (
                "azerty_fr",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('€'),
                modifiers::RALT,
                0x08,
            ),
            // UK: shifted @, AltGr €, backslash key.
            (
                "qwerty_uk",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('@'),
                modifiers::LSHIFT,
                0x34,
            ),
            (
                "qwerty_uk",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('€'),
                modifiers::RALT,
                0x21,
            ),
            (
                "qwerty_uk",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_logical_key("Key_Backslash"),
                0,
                0x64,
            ),
            (
                "qwerty_uk",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('£'),
                modifiers::LSHIFT,
                0x20,
            ),
            // Japanese: JIS-specific keys.
            (
                "japanese",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_logical_key("Key_Yen"),
                0,
                0x89,
            ),
            (
                "japanese",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('¥'),
                0,
                0x89,
            ),
            (
                "japanese",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_logical_key("Key_Henkan"),
                0,
                0x8A,
            ),
            (
                "japanese",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_logical_key("Key_Muhenkan"),
                0,
                0x8B,
            ),
            (
                "japanese",
                LayoutKeyInput::new(PhysicalKey::KeyA, true)
                    .with_logical_key("Key_KatakanaHiragana"),
                0,
                0x88,
            ),
        ];

        for (id, input, expected_modifiers, expected_usage) in cases {
            let (got_modifiers, got_usage) = press_layout_bytes(id, input);
            assert_eq!(
                (got_modifiers, got_usage),
                (expected_modifiers, expected_usage),
                "{id} logical/text {:?}/{:?}",
                input.logical_key,
                input.text
            );
        }
    }

    #[test]
    fn layout_auto_modifiers_are_tracked_per_key_and_cleared_precisely() {
        // Two AltGr keys held: releasing one keeps RALT until the other ends.
        let mut router = layout_router("qwertz_de");
        let packet = router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('@'))
            .unwrap()
            .expect("press @");
        assert_eq!(keyboard_bytes(&packet)[5], modifiers::RALT);
        assert_eq!(&keyboard_bytes(&packet)[7..9], &[0x14, 0]);
        let packet = router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyB, true).with_text('€'))
            .unwrap()
            .expect("press € while @ held");
        assert_eq!(keyboard_bytes(&packet)[5], modifiers::RALT);
        assert_eq!(&keyboard_bytes(&packet)[7..9], &[0x14, 0x08]);
        let packet = router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, false))
            .unwrap()
            .expect("release @");
        assert_eq!(keyboard_bytes(&packet)[5], modifiers::RALT);
        assert_eq!(&keyboard_bytes(&packet)[7..9], &[0x08, 0]);
        let packet = router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyB, false))
            .unwrap()
            .expect("release €");
        assert_eq!(keyboard_bytes(&packet)[5], 0);
        assert_eq!(&keyboard_bytes(&packet)[7..13], &[0u8; 6]);

        // Shift-injected character clears its own Shift only.
        let mut router = layout_router("qwertz_de");
        let packet = router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('Ä'))
            .unwrap()
            .expect("press Ä");
        assert_eq!(keyboard_bytes(&packet)[5], modifiers::LSHIFT);
        assert_eq!(keyboard_bytes(&packet)[7], 0x34);
        let packet = router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, false))
            .unwrap()
            .expect("release Ä");
        assert_eq!(keyboard_bytes(&packet)[5], 0);
        assert_eq!(&keyboard_bytes(&packet)[7..13], &[0u8; 6]);

        // Host Shift stays held after the auto-shifted key is released.
        let mut router = layout_router("qwertz_de");
        router
            .sync_modifiers(ModifierSnapshot {
                shift: true,
                ..Default::default()
            })
            .unwrap();
        let packet = router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('Ä'))
            .unwrap()
            .expect("press Ä with host shift");
        assert_eq!(keyboard_bytes(&packet)[5], modifiers::LSHIFT);
        assert_eq!(keyboard_bytes(&packet)[5] & modifiers::RALT, 0);
        let packet = router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, false))
            .unwrap()
            .expect("release Ä with host shift");
        assert_eq!(keyboard_bytes(&packet)[5], modifiers::LSHIFT);
        assert_eq!(&keyboard_bytes(&packet)[7..13], &[0u8; 6]);
        let packet = router
            .sync_modifiers(ModifierSnapshot::default())
            .unwrap()
            .expect("release host shift");
        assert_eq!(keyboard_bytes(&packet)[5], 0);

        // Host modifier sync preserves auto-injected modifiers.
        let mut router = layout_router("qwertz_de");
        router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('@'))
            .unwrap();
        let packet = router
            .sync_modifiers(ModifierSnapshot {
                ctrl: true,
                ..Default::default()
            })
            .unwrap()
            .expect("host ctrl while @ held");
        assert_eq!(
            keyboard_bytes(&packet)[5],
            modifiers::LCTRL | modifiers::RALT
        );
        assert_eq!(keyboard_bytes(&packet)[7], 0x14);
        // Same auto state with no host modifier change does not resend RALT.
        assert!(router
            .sync_modifiers(ModifierSnapshot::default())
            .unwrap()
            .is_some());
        assert!(router
            .sync_modifiers(ModifierSnapshot::default())
            .unwrap()
            .is_none());
        let packet = router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, false))
            .unwrap()
            .expect("release @");
        assert_eq!(keyboard_bytes(&packet)[5], 0);
        assert_eq!(&keyboard_bytes(&packet)[7..13], &[0u8; 6]);
    }

    #[test]
    fn layout_shortcuts_use_key_map_without_character_modifiers() {
        use crate::layout::HostModifiers;

        // Ctrl+Z on a German target: key_map lookup, no character Shift/AltGr.
        let mut router = layout_router("qwertz_de");
        router
            .sync_modifiers(ModifierSnapshot {
                ctrl: true,
                ..Default::default()
            })
            .unwrap();
        let packet = router
            .handle_layout_key(
                LayoutKeyInput::new(PhysicalKey::KeyZ, true)
                    .with_logical_key("Key_Z")
                    .with_host_modifiers(HostModifiers {
                        ctrl: true,
                        ..HostModifiers::NONE
                    }),
            )
            .unwrap()
            .expect("Ctrl+Z");
        assert_eq!(keyboard_bytes(&packet)[5], modifiers::LCTRL);
        assert_eq!(keyboard_bytes(&packet)[7], 0x1C);

        // Ctrl+Shift+Z: host Shift comes from the snapshot only, no extra
        // character modifiers are injected.
        let mut router = layout_router("qwertz_de");
        router
            .sync_modifiers(ModifierSnapshot {
                ctrl: true,
                shift: true,
                ..Default::default()
            })
            .unwrap();
        let packet = router
            .handle_layout_key(
                LayoutKeyInput::new(PhysicalKey::KeyZ, true)
                    .with_logical_key("Key_Z")
                    .with_host_modifiers(HostModifiers {
                        ctrl: true,
                        shift: true,
                        ..HostModifiers::NONE
                    }),
            )
            .unwrap()
            .expect("Ctrl+Shift+Z");
        assert_eq!(
            keyboard_bytes(&packet)[5],
            modifiers::LCTRL | modifiers::LSHIFT
        );
        assert_eq!(keyboard_bytes(&packet)[7], 0x1C);

        // Alt held turns an otherwise AltGr character into a shortcut: text is
        // ignored and key_map resolves the key without RALT.
        let mut router = layout_router("qwertz_de");
        let packet = router
            .handle_layout_key(
                LayoutKeyInput::new(PhysicalKey::KeyA, true)
                    .with_logical_key("Key_Q")
                    .with_text('@')
                    .with_host_modifiers(HostModifiers {
                        alt: true,
                        ..HostModifiers::NONE
                    }),
            )
            .unwrap()
            .expect("Alt+Q");
        assert_eq!(keyboard_bytes(&packet)[5], 0);
        assert_eq!(keyboard_bytes(&packet)[7], 0x14);
        assert!(router.keyboard().modifiers() & modifiers::RALT == 0);
    }

    #[test]
    fn layout_missing_or_unresolvable_logical_info_falls_back_to_physical() {
        // No logical key/text: US physical table even under a German layout.
        let mut router = layout_router("qwertz_de");
        let packet = router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyY, true))
            .unwrap()
            .expect("physical Y fallback");
        assert_eq!(keyboard_bytes(&packet)[5], 0);
        assert_eq!(keyboard_bytes(&packet)[7], 0x1C);
        let packet = router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyY, false))
            .unwrap()
            .expect("release physical Y fallback");
        assert!(keyboard_bytes(&packet)[7..13].iter().all(|byte| *byte == 0));

        // Unknown logical key name and unmapped character also fall back.
        assert_eq!(
            press_layout_bytes(
                "qwertz_de",
                LayoutKeyInput::new(PhysicalKey::KeyY, true).with_logical_key("Key_NotAKey"),
            ),
            (0, 0x1C)
        );
        assert_eq!(
            press_layout_bytes(
                "qwertz_de",
                LayoutKeyInput::new(PhysicalKey::KeyY, true).with_text('中'),
            ),
            (0, 0x1C)
        );

        // Multi-step dead-key characters are not typed by one key press; the
        // logical key mapping is used when present, physical fallback otherwise.
        assert_eq!(
            press_layout_bytes(
                "azerty_fr",
                LayoutKeyInput::new(PhysicalKey::KeyA, true)
                    .with_logical_key("Key_A")
                    .with_text('â'),
            ),
            (0, 0x14)
        );
        assert_eq!(
            press_layout_bytes(
                "azerty_fr",
                LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('â'),
            ),
            (0, 0x04)
        );
    }

    #[test]
    fn set_layout_releases_everything_and_clears_auto_modifiers() {
        let mut router = layout_router("qwertz_de");
        let center = center_viewport();
        router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('@'))
            .unwrap()
            .expect("press @");
        router
            .pointer_button(Some(&center), MouseButton::Left, true)
            .unwrap()
            .expect("left press");

        let us = crate::layout::LayoutCatalog::builtin()
            .get("qwerty_us")
            .unwrap()
            .clone();
        let packets = router.set_layout(us).unwrap();
        assert_eq!(packets.len(), 2);
        assert_eq!(
            keyboard_bytes(&packets[0]),
            &[0x57, 0xAB, 0x00, 0x02, 0x08, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0x0C]
        );
        assert_eq!(packets[1].kind(), "mouse_abs");
        assert_eq!(router.layout().id, "qwerty_us");
        assert_eq!(router.keyboard().modifiers(), 0);
        assert!(router.keyboard().pressed_keys().is_empty());
        assert_eq!(router.stats().release_all_count, 1);

        // Old held key release is now a no-op; new keys use US mapping.
        assert!(router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, false))
            .unwrap()
            .is_none());
        let packet = router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyY, true))
            .unwrap()
            .expect("US Y press");
        assert_eq!(keyboard_bytes(&packet)[7], 0x1C);
        assert_eq!(keyboard_bytes(&packet)[5], 0);
    }

    #[test]
    fn layout_repeats_six_key_limit_and_release_all_clear_auto_modifiers() {
        let mut router = layout_router("qwertz_de");
        router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('@'))
            .unwrap()
            .expect("press @");
        // Duplicate press and OS repeat are dropped.
        assert!(router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('@'))
            .unwrap()
            .is_none());
        assert!(router
            .handle_layout_key(
                LayoutKeyInput::new(PhysicalKey::KeyA, true)
                    .with_text('@')
                    .with_repeat(true)
            )
            .unwrap()
            .is_none());
        assert_eq!(router.stats().repeats_ignored, 2);

        // Fill the remaining five slots; the seventh key (with AltGr) is
        // dropped without leaving RALT stuck in the report.
        let mut router = layout_router("qwertz_de");
        let digits = [
            (PhysicalKey::Digit1, '1'),
            (PhysicalKey::Digit2, '2'),
            (PhysicalKey::Digit3, '3'),
            (PhysicalKey::Digit4, '4'),
            (PhysicalKey::Digit5, '5'),
            (PhysicalKey::Digit6, '6'),
        ];
        for (key, ch) in digits {
            router
                .handle_layout_key(LayoutKeyInput::new(key, true).with_text(ch))
                .unwrap()
                .expect("digit press");
        }
        assert!(router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('@'))
            .unwrap()
            .is_none());
        assert_eq!(router.keyboard().modifiers(), 0);
        assert_eq!(router.keyboard().pressed_keys().len(), 6);
        // Releasing the dropped key is a no-op and does not clear anything.
        assert!(router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, false))
            .unwrap()
            .is_none());
        assert_eq!(router.keyboard().modifiers(), 0);
        // Freeing a slot lets the AltGr key press succeed again.
        router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::Digit1, false))
            .unwrap()
            .expect("release digit 1");
        let packet = router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, true).with_text('@'))
            .unwrap()
            .expect("press @ after slot freed");
        assert_eq!(keyboard_bytes(&packet)[5], modifiers::RALT);
        assert_eq!(keyboard_bytes(&packet)[12], 0x14);

        // release_all clears keys and auto modifiers.
        let packets = router.release_all().unwrap();
        assert_eq!(keyboard_bytes(&packets[0])[5], 0);
        assert_eq!(&keyboard_bytes(&packets[0])[7..13], &[0u8; 6]);
        assert_eq!(router.keyboard().modifiers(), 0);
        assert!(router.keyboard().pressed_keys().is_empty());
        assert!(router
            .handle_layout_key(LayoutKeyInput::new(PhysicalKey::KeyA, false))
            .unwrap()
            .is_none());
    }

    #[test]
    fn mouse_extension_gates_side_buttons_hpan_and_switches_frame_layout() {
        let mut router = InputRouter::new();
        let center = center_viewport();

        // Legacy firmware / stock CH9329: side buttons and pan are ignored
        // and frames keep the traditional mode byte.
        assert!(!router.mouse_extension());
        assert!(router
            .pointer_button(Some(&center), MouseButton::Back, true)
            .unwrap()
            .is_none());
        assert!(router
            .pointer_button(Some(&center), MouseButton::Forward, true)
            .unwrap()
            .is_none());
        assert_eq!(router.mouse().buttons(), 0);
        assert!(router.wheel_pan(0, 5).unwrap().is_empty());
        let legacy = router.wheel_pan(2, -3).unwrap();
        assert_eq!(legacy.len(), 1);
        match &legacy[0] {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(bytes[5], 0x02);
                assert_eq!(bytes[6], 0);
                assert_eq!(bytes[11] as i8, 2);
                valid_packet(bytes);
            }
            other => panic!("expected abs mouse packet, got {}", other.kind()),
        }

        // Extension enabled: side buttons use bits 3/4 and data[0] is hpan.
        router.set_mouse_extension(true);
        assert!(router.mouse_extension());
        let back = router
            .pointer_button(Some(&center), MouseButton::Back, true)
            .unwrap()
            .expect("Back press");
        match &back {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(bytes[5], 0x00);
                assert_eq!(bytes[6], mouse_buttons::BACK);
                assert_eq!(u16::from_le_bytes([bytes[7], bytes[8]]), 2048);
                assert_eq!(u16::from_le_bytes([bytes[9], bytes[10]]), 2048);
                valid_packet(bytes);
            }
            other => panic!("expected abs mouse packet, got {}", other.kind()),
        }
        let both = router
            .pointer_button(Some(&center), MouseButton::Forward, true)
            .unwrap()
            .expect("Forward press");
        match &both {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(bytes[6], mouse_buttons::BACK | mouse_buttons::FORWARD)
            }
            other => panic!("expected abs mouse packet, got {}", other.kind()),
        }
        let forward_only = router
            .pointer_button(Some(&center), MouseButton::Back, false)
            .unwrap()
            .expect("Back release");
        match &forward_only {
            InputPacket::MouseAbsolute(bytes) => assert_eq!(bytes[6], mouse_buttons::FORWARD),
            other => panic!("expected abs mouse packet, got {}", other.kind()),
        }
        let released = router
            .pointer_button(Some(&center), MouseButton::Forward, false)
            .unwrap()
            .expect("Forward release");
        match &released {
            InputPacket::MouseAbsolute(bytes) => assert_eq!(bytes[6], 0),
            other => panic!("expected abs mouse packet, got {}", other.kind()),
        }

        // Combined vertical scroll + horizontal pan share chunks.
        let pan = router.wheel_pan(2, 300).unwrap();
        assert_eq!(pan.len(), 3);
        let hpans: Vec<i8> = pan
            .iter()
            .map(|packet| match packet {
                InputPacket::MouseAbsolute(bytes) => bytes[5] as i8,
                other => panic!("expected abs mouse packet, got {}", other.kind()),
            })
            .collect();
        let wheels: Vec<i8> = pan
            .iter()
            .map(|packet| match packet {
                InputPacket::MouseAbsolute(bytes) => bytes[11] as i8,
                other => panic!("expected abs mouse packet, got {}", other.kind()),
            })
            .collect();
        assert_eq!(hpans, vec![127, 127, 46]);
        assert_eq!(wheels, vec![2, 0, 0]);

        // Relative mode carries hpan and buttons in extended frames.
        let release = router.switch_mode(MouseMode::Relative).unwrap();
        assert_eq!(release.len(), 2);
        router
            .pointer_button(None, MouseButton::Back, true)
            .unwrap()
            .expect("relative Back press");
        let rel = router.wheel_pan(1, -4).unwrap();
        assert_eq!(rel.len(), 1);
        match &rel[0] {
            InputPacket::MouseRelative(bytes) => {
                assert_eq!(bytes[5] as i8, -4);
                assert_eq!(bytes[6], mouse_buttons::BACK);
                assert_eq!(bytes[9] as i8, 1);
                valid_packet(bytes);
            }
            other => panic!("expected rel mouse packet, got {}", other.kind()),
        }

        // Disabling the extension clears held side buttons and restores
        // legacy framing for release_all.
        router.set_mouse_extension(false);
        assert_eq!(
            router.mouse().buttons() & (mouse_buttons::BACK | mouse_buttons::FORWARD),
            0
        );
        let releases = router.release_all().unwrap();
        match &releases[1] {
            InputPacket::MouseRelative(bytes) => {
                assert_eq!(bytes[5], 0x01);
                assert_eq!(bytes[6], 0);
                valid_packet(bytes);
            }
            other => panic!("expected rel mouse packet, got {}", other.kind()),
        }
        router.set_mouse_extension(true);
        let ext_releases = router.release_all().unwrap();
        match &ext_releases[1] {
            InputPacket::MouseRelative(bytes) => {
                assert_eq!(bytes[5], 0x00);
                assert_eq!(bytes[6], 0);
                valid_packet(bytes);
            }
            other => panic!("expected ext rel mouse packet, got {}", other.kind()),
        }
    }
}
