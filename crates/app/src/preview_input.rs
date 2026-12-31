//! Host input routing for the `--preview` window (macOS Phase 5).
//!
//! egui/winit events are translated into [`HostInput`] calls:
//! - physical key / modifier events feed [`InputRouter`] (target keyboard
//!   layout, logical keys/characters, left/right modifiers, macOS Command →
//!   GUI, auto-repeat dropped, 6-key rollover)
//! - absolute pointer mapping uses the video panel rect and captured frame
//!   size (letterbox/pillarbox aware, clamped to the video edges)
//! - relative pointer mode uses raw `MouseMoved` deltas accumulated and split
//!   into i8 HID reports by the router
//! - [`PointerCapture`] drives grab/cursor-visibility viewport commands and
//!   switches the router between absolute and relative mode, falling back to
//!   absolute where the platform cannot lock the pointer (Wayland)
//! - focus loss releases every key/button and drops the grab
//!
//! Complete [`InputPacket`]s are written byte-for-byte to the KVM serial
//! session handed in by the session orchestrator through
//! [`HostInput::attach_serial`]; while the transport is closed the router
//! still updates its state but writes are skipped, and the session UI reports
//! the reconnect state.

use std::path::Path;
use std::time::Instant;

use eframe::egui;
use openterface_kvm_essential_core::input::{build_keyboard, keyboard_flags};
use openterface_kvm_essential_core::{SerialChipKind, SerialTransport, UsbMode};
use openterface_kvm_essential_input::{
    drag_points, plan_text, GrabMode, HostModifiers, HostPlatform, InputPacket, InputRouter,
    InputStats, KeyChord, KeyboardLayout, LayoutCatalog, LayoutKeyInput, LayoutLoadReport,
    ModifierSnapshot, MouseButton, MouseMode, PasteJob, PasteProgress, PhysicalKey, PointerCapture,
    PointerCaptureState, Viewport, MAX_TEXT_CHARS,
};
use openterface_kvm_essential_kvm::serial::{
    SerialSession, CH9329_BAUDRATE_HIGH, CH9329_BAUDRATE_LOW,
};

/// Hotkey toggling pointer capture (Esc releases capture while active).
pub const CAPTURE_HOTKEY: egui::Key = egui::Key::F9;
/// Precise-scroll points accumulated per HID wheel line.
pub const POINTS_PER_WHEEL_LINE: f32 = 40.0;
/// Lines emitted per page scroll event.
pub const PAGE_WHEEL_LINES: i32 = 10;
/// Auto-release deadline for keys held through [`HostInput::inject_key_down`].
pub const INJECTED_KEY_HOLD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Result of starting a programmatic text injection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InjectedText {
    /// Supported characters queued for typing.
    pub total_chars: usize,
    /// Characters skipped because the target layout cannot type them.
    pub skipped_chars: usize,
    /// Distinct skipped characters in first-seen order.
    pub unsupported: Vec<char>,
}

#[derive(Debug, Clone)]
struct InjectedHold {
    key: PhysicalKey,
    release_at: Instant,
}

/// Map an egui logical/physical key to a US-layout [`PhysicalKey`].
///
/// egui's `Key` mirrors winit `KeyCode` names for the main key block. Its
/// shifted punctuation variants (`Plus`, `Exclamationmark`, ...) map back to
/// the corresponding unshifted physical position because the modifier byte
/// already carries Shift. Numpad keys are not distinguishable through egui
/// (`NumpadEnter`/`Numpad0` surface as `Enter`/`Num0`), so they map to the
/// main-block positions; numpad-specific usages remain a window-layer
/// extension point.
pub fn physical_key_from_egui(key: egui::Key) -> Option<PhysicalKey> {
    use egui::Key;
    Some(match key {
        Key::ArrowDown => PhysicalKey::ArrowDown,
        Key::ArrowLeft => PhysicalKey::ArrowLeft,
        Key::ArrowRight => PhysicalKey::ArrowRight,
        Key::ArrowUp => PhysicalKey::ArrowUp,
        Key::Escape => PhysicalKey::Escape,
        Key::Tab => PhysicalKey::Tab,
        Key::Backspace => PhysicalKey::Backspace,
        Key::Enter => PhysicalKey::Enter,
        Key::Space => PhysicalKey::Space,
        Key::Insert => PhysicalKey::Insert,
        Key::Delete => PhysicalKey::Delete,
        Key::Home => PhysicalKey::Home,
        Key::End => PhysicalKey::End,
        Key::PageUp => PhysicalKey::PageUp,
        Key::PageDown => PhysicalKey::PageDown,

        // Shifted / alternate punctuation maps to its physical position.
        Key::Colon | Key::Semicolon => PhysicalKey::Semicolon,
        Key::Comma => PhysicalKey::Comma,
        Key::Backslash | Key::Pipe => PhysicalKey::Backslash,
        Key::Slash | Key::Questionmark => PhysicalKey::Slash,
        Key::Exclamationmark | Key::Num1 => PhysicalKey::Digit1,
        Key::OpenBracket | Key::OpenCurlyBracket => PhysicalKey::BracketLeft,
        Key::CloseBracket | Key::CloseCurlyBracket => PhysicalKey::BracketRight,
        Key::Backtick => PhysicalKey::Backquote,
        Key::Minus => PhysicalKey::Minus,
        Key::Period => PhysicalKey::Period,
        Key::Plus | Key::Equals => PhysicalKey::Equal,
        Key::Quote => PhysicalKey::Quote,

        Key::Num0 => PhysicalKey::Digit0,
        Key::Num2 => PhysicalKey::Digit2,
        Key::Num3 => PhysicalKey::Digit3,
        Key::Num4 => PhysicalKey::Digit4,
        Key::Num5 => PhysicalKey::Digit5,
        Key::Num6 => PhysicalKey::Digit6,
        Key::Num7 => PhysicalKey::Digit7,
        Key::Num8 => PhysicalKey::Digit8,
        Key::Num9 => PhysicalKey::Digit9,

        Key::A => PhysicalKey::KeyA,
        Key::B => PhysicalKey::KeyB,
        Key::C => PhysicalKey::KeyC,
        Key::D => PhysicalKey::KeyD,
        Key::E => PhysicalKey::KeyE,
        Key::F => PhysicalKey::KeyF,
        Key::G => PhysicalKey::KeyG,
        Key::H => PhysicalKey::KeyH,
        Key::I => PhysicalKey::KeyI,
        Key::J => PhysicalKey::KeyJ,
        Key::K => PhysicalKey::KeyK,
        Key::L => PhysicalKey::KeyL,
        Key::M => PhysicalKey::KeyM,
        Key::N => PhysicalKey::KeyN,
        Key::O => PhysicalKey::KeyO,
        Key::P => PhysicalKey::KeyP,
        Key::Q => PhysicalKey::KeyQ,
        Key::R => PhysicalKey::KeyR,
        Key::S => PhysicalKey::KeyS,
        Key::T => PhysicalKey::KeyT,
        Key::U => PhysicalKey::KeyU,
        Key::V => PhysicalKey::KeyV,
        Key::W => PhysicalKey::KeyW,
        Key::X => PhysicalKey::KeyX,
        Key::Y => PhysicalKey::KeyY,
        Key::Z => PhysicalKey::KeyZ,

        Key::F1 => PhysicalKey::F1,
        Key::F2 => PhysicalKey::F2,
        Key::F3 => PhysicalKey::F3,
        Key::F4 => PhysicalKey::F4,
        Key::F5 => PhysicalKey::F5,
        Key::F6 => PhysicalKey::F6,
        Key::F7 => PhysicalKey::F7,
        Key::F8 => PhysicalKey::F8,
        Key::F9 => PhysicalKey::F9,
        Key::F10 => PhysicalKey::F10,
        Key::F11 => PhysicalKey::F11,
        Key::F12 => PhysicalKey::F12,
        Key::F13 => PhysicalKey::F13,
        Key::F14 => PhysicalKey::F14,
        Key::F15 => PhysicalKey::F15,
        Key::F16 => PhysicalKey::F16,
        Key::F17 => PhysicalKey::F17,
        Key::F18 => PhysicalKey::F18,
        Key::F19 => PhysicalKey::F19,
        Key::F20 => PhysicalKey::F20,
        Key::F21 => PhysicalKey::F21,
        Key::F22 => PhysicalKey::F22,
        Key::F23 => PhysicalKey::F23,
        Key::F24 => PhysicalKey::F24,

        // HID usage table ends at F24; editor commands / browser keys are
        // host UI concepts rather than target keys.
        Key::F25
        | Key::F26
        | Key::F27
        | Key::F28
        | Key::F29
        | Key::F30
        | Key::F31
        | Key::F32
        | Key::F33
        | Key::F34
        | Key::F35
        | Key::Copy
        | Key::Cut
        | Key::Paste
        | Key::BrowserBack => return None,
    })
}

/// Host modifier flags at the time of a key event (shortcut detection).
///
/// Uses the same platform mapping as [`modifier_snapshot`] (macOS Command →
/// GUI) so host shortcuts match the synchronised modifier byte.
pub fn host_modifiers(modifiers: egui::Modifiers) -> HostModifiers {
    let snapshot = modifier_snapshot(modifiers);
    HostModifiers {
        ctrl: snapshot.ctrl,
        shift: snapshot.shift,
        alt: snapshot.alt,
        gui: snapshot.gui,
    }
}

/// Single character of an `Event::Text` payload (`None` for empty or
/// multi-character text such as IME commits).
fn single_text_char(text: &str) -> Option<char> {
    let mut chars = text.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) => Some(ch),
        _ => None,
    }
}

/// Convert egui modifier flags into a router modifier snapshot.
///
/// On macOS egui-winit reports Command as both `mac_cmd` and `command`; both
/// map to the GUI modifier bit (the router emits LGUI, matching the macOS
/// Command→GUI rule). On other hosts `command` mirrors Ctrl, so only the
/// explicit Mac Command flag is used to avoid mistaking Ctrl for GUI.
pub fn modifier_snapshot(modifiers: egui::Modifiers) -> ModifierSnapshot {
    let gui = if cfg!(target_os = "macos") {
        modifiers.mac_cmd || modifiers.command
    } else {
        modifiers.mac_cmd
    };
    ModifierSnapshot {
        ctrl: modifiers.ctrl,
        shift: modifiers.shift,
        alt: modifiers.alt,
        gui,
    }
}

/// Map an egui pointer button to the CH9329 button set.
///
/// egui-winit maps winit `Back`/`Forward` (including macOS mouse buttons 3/4)
/// to `Extra1`/`Extra2`; the router gates those two buttons on the firmware
/// mouse extension.
pub fn mouse_button_from_egui(button: egui::PointerButton) -> Option<MouseButton> {
    match button {
        egui::PointerButton::Primary => Some(MouseButton::Left),
        egui::PointerButton::Secondary => Some(MouseButton::Right),
        egui::PointerButton::Middle => Some(MouseButton::Middle),
        egui::PointerButton::Extra1 => Some(MouseButton::Back),
        egui::PointerButton::Extra2 => Some(MouseButton::Forward),
    }
}

/// Converts egui wheel events into signed HID wheel lines (positive = up).
///
/// egui reports deltas in the content coordinate system: positive y moves
/// content down (revealing content above), which is scrolling up and thus a
/// positive HID wheel value. Line deltas are used as-is; precise trackpad
/// `Point` deltas are accumulated until a full [`POINTS_PER_WHEEL_LINE`] line
/// is reached so small trackpad motions are not lost; `Page` deltas expand to
/// [`PAGE_WHEEL_LINES`] lines.
///
/// The horizontal axis uses the same conversion for AC Pan lines, with the
/// sign flipped: positive x moves content right (panning left), while the
/// firmware defines positive `hpan` as panning right.
#[derive(Debug, Clone, Default)]
pub struct WheelAccumulator {
    points: f32,
    pan_points: f32,
}

impl WheelAccumulator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop any accumulated fractional scroll (focus loss / mode switch).
    pub fn reset(&mut self) {
        self.points = 0.0;
        self.pan_points = 0.0;
    }

    #[cfg(test)]
    pub fn pending_points(&self) -> f32 {
        self.points
    }

    #[cfg(test)]
    pub fn pending_pan_points(&self) -> f32 {
        self.pan_points
    }

    pub fn lines(&mut self, unit: egui::MouseWheelUnit, delta: egui::Vec2) -> i32 {
        Self::axis_lines(&mut self.points, unit, delta.y, false)
    }

    /// Horizontal pan lines, positive = pan right (AC Pan `hpan` sign).
    pub fn pan_lines(&mut self, unit: egui::MouseWheelUnit, delta: egui::Vec2) -> i32 {
        Self::axis_lines(&mut self.pan_points, unit, delta.x, true)
    }

    fn axis_lines(points: &mut f32, unit: egui::MouseWheelUnit, value: f32, negate: bool) -> i32 {
        let lines = match unit {
            egui::MouseWheelUnit::Line => value.round() as i32,
            egui::MouseWheelUnit::Page => (value * PAGE_WHEEL_LINES as f32).round() as i32,
            egui::MouseWheelUnit::Point => {
                if !value.is_finite() {
                    return 0;
                }
                *points += value;
                let lines = (*points / POINTS_PER_WHEEL_LINE).trunc();
                if lines != 0.0 {
                    *points -= lines * POINTS_PER_WHEEL_LINE;
                }
                lines as i32
            }
        };
        if negate {
            -lines
        } else {
            lines
        }
    }
}

/// Screen-space rectangle of the video panel plus the frame size.
///
/// The panel rect is the full allocated video area including any letterbox
/// or pillarbox bars; [`Viewport`] maps cursor positions inside it to
/// 0..=4096 while clamping positions in the bars to the video edges. Pointer
/// events outside the panel (toolbar/footer) are ignored.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoGeometry {
    pub min: [f32; 2],
    pub size: [f32; 2],
    pub video: [u32; 2],
}

impl VideoGeometry {
    pub fn new(min: [f32; 2], size: [f32; 2], video: [u32; 2]) -> Self {
        Self { min, size, video }
    }

    pub fn contains(&self, point: [f32; 2]) -> bool {
        point[0] >= self.min[0]
            && point[0] < self.min[0] + self.size[0]
            && point[1] >= self.min[1]
            && point[1] < self.min[1] + self.size[1]
    }

    /// Build a [`Viewport`] for a pointer position inside the video panel.
    pub fn viewport(&self, point: [f32; 2]) -> Option<Viewport> {
        if self.size[0] <= 0.0 || self.size[1] <= 0.0 || self.video[0] == 0 || self.video[1] == 0 {
            return None;
        }
        if !self.contains(point) {
            return None;
        }
        Some(Viewport::new(
            point[0] - self.min[0],
            point[1] - self.min[1],
            self.size[0],
            self.size[1],
            self.video[0] as f32,
            self.video[1] as f32,
        ))
    }
}

/// Viewport grab/cursor commands implied by a capture state.
pub fn cursor_commands(state: &PointerCaptureState) -> (egui::viewport::CursorGrab, bool) {
    let grab = match state.grab {
        GrabMode::None => egui::viewport::CursorGrab::None,
        GrabMode::Locked => egui::viewport::CursorGrab::Locked,
        GrabMode::Confined => egui::viewport::CursorGrab::Confined,
    };
    let visible = !(state.active && state.mouse_mode == MouseMode::Relative);
    (grab, visible)
}

/// Copy of the input status used by the footer UI.
#[derive(Debug, Clone)]
pub struct InputSnapshot {
    pub connected: bool,
    #[allow(dead_code)]
    pub serial_error: Option<String>,
    pub send_error: Option<String>,
    pub capture: PointerCaptureState,
    pub relative_supported: bool,
    pub policy_reason: &'static str,
    #[allow(dead_code)]
    pub stats: InputStats,
    pub sent_packets: u64,
}

/// Input session for the preview window: capture state + router + serial link.
pub struct HostInput {
    router: InputRouter,
    layouts: LayoutCatalog,
    capture: PointerCapture,
    serial: Option<SerialSession>,
    #[cfg(test)]
    test_connected: bool,
    serial_error: Option<String>,
    send_error: Option<String>,
    wheel: WheelAccumulator,
    pointer: Option<egui::Pos2>,
    last_viewport: Option<Viewport>,
    applied_grab: Option<egui::viewport::CursorGrab>,
    cursor_visible: bool,
    was_focused: bool,
    focused: bool,
    events_seen: u64,
    motion_events: u64,
    button_events: u64,
    /// Presses of the extended side buttons, split by direction.
    back_presses: u64,
    forward_presses: u64,
    /// Side-button events (press or release) that produced no packet.
    side_button_drops: u64,
    /// Host key events that look like browser navigation keys (mouse drivers
    /// sometimes report side buttons as keyboard/consumer events instead of
    /// mouse Button 4/5).
    browser_keys: u64,
    /// Drop pointer events for one frame after a toolbar click toggled
    /// capture/mouse mode (the click belonged to the UI, not the target).
    suppress_pointer_frame: bool,
    paste: Option<PasteJob>,
    injected_holds: Vec<InjectedHold>,
    sent_packets: u64,
}

impl HostInput {
    /// Session without a serial transport (the orchestrator attaches one).
    pub fn detached(platform: HostPlatform) -> Self {
        Self {
            router: InputRouter::with_keyboard_flags(keyboard_flags::NONE),
            layouts: LayoutCatalog::builtin(),
            capture: PointerCapture::new(platform),
            serial: None,
            #[cfg(test)]
            test_connected: false,
            serial_error: None,
            send_error: None,
            wheel: WheelAccumulator::new(),
            pointer: None,
            last_viewport: None,
            applied_grab: None,
            cursor_visible: true,
            was_focused: false,
            focused: false,
            events_seen: 0,
            motion_events: 0,
            button_events: 0,
            back_presses: 0,
            forward_presses: 0,
            side_button_drops: 0,
            browser_keys: 0,
            suppress_pointer_frame: false,
            paste: None,
            injected_holds: Vec::new(),
            sent_packets: 0,
        }
    }

    /// Attach the single serial session opened by the orchestrator.
    ///
    /// Starts from a clean all-released state because the target may have
    /// missed releases while the link was down.
    pub fn attach_serial(&mut self, session: SerialSession) {
        self.close_serial();
        self.serial = Some(session);
        self.serial_error = None;
        self.send_error = None;
        self.sync_mouse_extension();
        if let Ok(packets) = self.router.release_all() {
            let _ = self.emit(packets);
        }
        self.router.set_mode(self.capture.state().mouse_mode);
        self.wheel.reset();
        self.last_viewport = None;
    }

    /// Close and release the serial transport (called by the orchestrator).
    pub fn close_serial(&mut self) {
        self.paste = None;
        self.injected_holds.clear();
        if let Some(mut session) = self.serial.take() {
            let _ = session.close();
        }
        self.router.set_mouse_extension(false);
    }

    /// Align the router mouse frame format with the attached firmware's
    /// `GET_INFO` capability bitmap.
    fn sync_mouse_extension(&mut self) {
        let supported = self
            .serial
            .as_ref()
            .and_then(SerialSession::info)
            .is_some_and(|info| info.has_mouse_ext());
        self.router.set_mouse_extension(supported);
    }

    /// True when the attached firmware advertises the mouse extension
    /// (Button 4/5 and AC Pan).
    pub fn mouse_extension_supported(&self) -> bool {
        self.router.mouse_extension()
    }

    /// Borrow the serial transport for USB role-switch binding.
    pub fn serial_transport(&self) -> Option<&SerialTransport> {
        self.serial.as_ref().and_then(|session| session.transport())
    }

    /// Query the CH32V208 USB role through the session's framed parser so
    /// unrelated keyboard/mouse ACK frames are skipped.
    pub fn serial_usb_mode(&mut self) -> Result<UsbMode, String> {
        let session = self
            .serial
            .as_mut()
            .ok_or_else(|| "serial session is not open".to_string())?;
        session.usb_mode().map_err(|error| error.to_string())
    }

    /// Switch the CH32V208 USB role through the session's framed parser.
    pub fn serial_set_usb_mode(&mut self, mode: UsbMode) -> Result<UsbMode, String> {
        let session = self
            .serial
            .as_mut()
            .ok_or_else(|| "serial session is not open".to_string())?;
        session
            .set_usb_mode(mode)
            .map_err(|error| error.to_string())
    }

    /// Release every target key/button while the serial link is still open
    /// and drop pointer capture. Used on teardown/reconnect.
    pub fn release_input(&mut self) {
        self.cancel_paste();
        self.injected_holds.clear();
        if let Ok(packets) = self.router.release_all() {
            let _ = self.emit(packets);
        }
        self.capture.deactivate();
        self.router.set_mode(self.capture.state().mouse_mode);
        self.wheel.reset();
        self.last_viewport = None;
    }

    pub fn connected(&self) -> bool {
        #[cfg(test)]
        if self.test_connected {
            return true;
        }
        self.serial.is_some()
    }

    /// Simulate an attached serial transport (screenshot tests only).
    #[cfg(test)]
    pub(crate) fn set_test_connected(&mut self, connected: bool) {
        self.test_connected = connected;
    }

    /// Active target keyboard layout.
    pub fn keyboard_layout(&self) -> &KeyboardLayout {
        self.router.layout()
    }

    /// Id of the active target keyboard layout (`qwerty_us`, `qwertz_de`, ...).
    pub fn keyboard_layout_id(&self) -> &str {
        &self.router.layout().id
    }

    /// Available target layouts (built-in + loaded user files).
    pub fn layout_catalog(&self) -> &LayoutCatalog {
        &self.layouts
    }

    /// Merge user layouts from `dir` (`*.json`) into the catalog; files with
    /// the same stem/id override built-in layouts. Bad files are reported in
    /// the returned [`LayoutLoadReport`] and skipped instead of failing.
    pub fn load_custom_layouts(&mut self, dir: &Path) -> LayoutLoadReport {
        self.layouts.load_from_dir(dir)
    }

    /// Switch the target keyboard layout by id.
    ///
    /// Cancels an in-flight Host Paste and sends full release packets before
    /// the new layout takes effect so held keys and auto-injected Shift/AltGr
    /// cannot stick on the target.
    pub fn set_keyboard_layout(&mut self, id: &str) -> Result<Vec<InputPacket>, String> {
        let Some(layout) = self.layouts.get(id).cloned() else {
            return Err(format!("unknown keyboard layout '{id}'"));
        };
        self.injected_holds.clear();
        let mut packets = self.take_cancelled_paste_packets().unwrap_or_default();
        packets.extend(
            self.router
                .set_layout(layout)
                .map_err(|error| error.to_string())?,
        );
        Ok(self.emit(packets))
    }

    /// Configured baudrate of the open serial link, if any.
    pub fn serial_baudrate(&self) -> Option<u32> {
        self.serial.as_ref().map(|session| session.baudrate())
    }

    /// Serial chip of the open link, if any.
    pub fn serial_chip(&self) -> Option<SerialChipKind> {
        self.serial.as_ref().map(SerialSession::chip)
    }

    /// Switch the CH9329 serial baudrate live and resynchronize the target
    /// HID state (the chip resets as part of the switch).
    pub fn set_serial_baudrate(&mut self, target: u32) -> Result<u32, String> {
        self.cancel_paste();
        self.injected_holds.clear();
        if target != CH9329_BAUDRATE_LOW && target != CH9329_BAUDRATE_HIGH {
            return Err(format!("unsupported CH9329 baudrate {target}"));
        }
        let baudrate = {
            let session = self
                .serial
                .as_mut()
                .ok_or_else(|| "serial session is not open".to_string())?;
            if session.chip() != SerialChipKind::Ch9329 {
                return Err("baudrate selection is only supported on CH9329".to_string());
            }
            session
                .set_baudrate(target)
                .map_err(|error| error.to_string())?;
            session.baudrate()
        };
        self.serial_error = None;
        self.send_error = None;
        self.sync_mouse_extension();
        if let Ok(packets) = self.router.release_all() {
            let _ = self.emit(packets);
        }
        self.router.set_mode(self.capture.state().mouse_mode);
        self.wheel.reset();
        self.last_viewport = None;
        Ok(baudrate)
    }

    /// Send the CH9329 software reset (`CMD_RESET`) and resynchronize target
    /// input state.
    ///
    /// Recovers a CH9329 whose HID output stopped responding: the session
    /// writes `CMD_RESET` and verifies the chip answers `GET_INFO` again. All
    /// keys/buttons are released afterwards because the chip reboot drops its
    /// previous HID report state.
    pub fn reset_serial(&mut self) -> Result<(), String> {
        self.cancel_paste();
        self.injected_holds.clear();
        {
            let session = self
                .serial
                .as_mut()
                .ok_or_else(|| "serial session is not open".to_string())?;
            if session.chip() != SerialChipKind::Ch9329 {
                return Err("serial reset is only supported on CH9329".to_string());
            }
            session.reset().map_err(|error| error.to_string())?;
        }
        self.serial_error = None;
        self.send_error = None;
        self.sync_mouse_extension();
        if let Ok(packets) = self.router.release_all() {
            let _ = self.emit(packets);
        }
        self.router.set_mode(self.capture.state().mouse_mode);
        self.wheel.reset();
        self.last_viewport = None;
        Ok(())
    }

    /// Start a paste job without an attached serial transport (tests only):
    /// used by screenshot tests to render the Host Paste overlay.
    #[cfg(test)]
    pub(crate) fn test_start_paste(&mut self, text: &str, now: Instant) -> bool {
        let flags = self.router.keyboard_flags();
        let job = PasteJob::with_layout(text, self.router.layout(), flags, now);
        if job.progress().total_chars == 0 {
            return false;
        }
        self.paste = Some(job);
        true
    }

    /// Progress of an active Host Paste job, if any.
    pub fn paste_progress(&self) -> Option<PasteProgress> {
        self.paste.as_ref().map(PasteJob::progress)
    }

    /// Start typing `text` to the target as a Host Paste job.
    ///
    /// The clipboard text is mapped through the active target keyboard layout
    /// (Shift/AltGr symbols, accented keys, `unicode_map` fallback and dead-key
    /// sequences) and sent by [`HostInput::pump_paste`] with per-step
    /// press/release timing.
    pub fn start_paste(&mut self, text: &str, now: Instant) -> Result<(), String> {
        if self.serial.is_none() {
            return Err("serial session is not open".to_string());
        }
        if text.is_empty() {
            return Err("clipboard is empty".to_string());
        }
        let flags = self.router.keyboard_flags();
        let job = PasteJob::with_layout(text, self.router.layout(), flags, now);
        let progress = job.progress();
        if progress.total_chars == 0 {
            return Err(if progress.skipped_chars > 0 {
                format!(
                    "clipboard has no typeable ASCII characters ({} skipped)",
                    progress.skipped_chars
                )
            } else {
                "clipboard text is empty".to_string()
            });
        }
        self.cancel_paste();
        if let Ok(packets) = self.router.release_all() {
            let _ = self.emit(packets);
        }
        self.serial_error = None;
        self.send_error = None;
        self.paste = Some(job);
        Ok(())
    }

    /// Stop an active Host Paste job and release any held keys.
    pub fn cancel_paste(&mut self) -> bool {
        match self.take_cancelled_paste_packets() {
            Some(packets) => {
                let _ = self.emit(packets);
                true
            }
            None => false,
        }
    }

    /// Build the zero keyboard report for an active paste and drop the job;
    /// returns `Some` packets when a job was active, without writing them.
    fn take_cancelled_paste_packets(&mut self) -> Option<Vec<InputPacket>> {
        self.paste.take()?;
        let packets = match build_keyboard(0, &[], self.router.keyboard_flags()) {
            Ok(packet) => vec![InputPacket::Keyboard(packet)],
            Err(_) => Vec::new(),
        };
        Some(packets)
    }

    /// Advance the active Host Paste job; returns true when a keyboard report
    /// was written or the job finished this tick.
    pub fn pump_paste(&mut self, now: Instant) -> bool {
        let Some(job) = self.paste.as_mut() else {
            return false;
        };
        let packet = job.poll(now);
        let finished = job.is_finished();
        if let Some(packet) = packet {
            let _ = self.emit(vec![InputPacket::Keyboard(packet)]);
        }
        if finished {
            self.paste = None;
        }
        packet.is_some() || finished
    }

    /// Tick programmatic input: auto-release held keys past their deadline and
    /// advance any active text injection. Returns true when anything was sent.
    pub fn pump_injection(&mut self, now: Instant) -> bool {
        let mut produced = false;
        let expired: Vec<PhysicalKey> = self
            .injected_holds
            .iter()
            .filter(|hold| now >= hold.release_at)
            .map(|hold| hold.key)
            .collect();
        for key in expired {
            self.injected_holds.retain(|hold| hold.key != key);
            if let Ok(Some(packet)) = self
                .router
                .handle_layout_key(LayoutKeyInput::new(key, false))
            {
                let _ = self.emit(vec![packet]);
                produced = true;
            }
        }
        if self.pump_paste(now) {
            produced = true;
        }
        produced
    }

    /// Direct-control key press: send a chord (press then release) on the
    /// active keyboard layout.
    pub fn inject_key_chord(&mut self, chord: &KeyChord) -> Result<Vec<InputPacket>, String> {
        let mut packets = self
            .router
            .press_chord(chord)
            .map_err(|error| error.to_string())?;
        packets.extend(
            self.router
                .release_chord(chord)
                .map_err(|error| error.to_string())?,
        );
        self.serial_error = None;
        self.send_error = None;
        Ok(self.emit(packets))
    }

    /// Hold a single key down (tracked for auto-release after 5 s or on
    /// [`HostInput::inject_release_all`] / focus loss / disconnect).
    pub fn inject_key_down(
        &mut self,
        key: PhysicalKey,
        now: Instant,
    ) -> Result<Vec<InputPacket>, String> {
        let packet = self
            .router
            .handle_layout_key(LayoutKeyInput::new(key, true))
            .map_err(|error| error.to_string())?;
        self.injected_holds.retain(|hold| hold.key != key);
        self.injected_holds.push(InjectedHold {
            key,
            release_at: now + INJECTED_KEY_HOLD_TIMEOUT,
        });
        self.serial_error = None;
        self.send_error = None;
        Ok(self.emit(packet.into_iter().collect()))
    }

    /// Release a key held by [`HostInput::inject_key_down`].
    pub fn inject_key_up(&mut self, key: PhysicalKey) -> Result<Vec<InputPacket>, String> {
        self.injected_holds.retain(|hold| hold.key != key);
        let packet = self
            .router
            .handle_layout_key(LayoutKeyInput::new(key, false))
            .map_err(|error| error.to_string())?;
        Ok(self.emit(packet.into_iter().collect()))
    }

    /// Cancel text injection and release every key/button held by direct input.
    pub fn inject_release_all(&mut self) -> Vec<InputPacket> {
        let mut packets = self.take_cancelled_paste_packets().unwrap_or_default();
        self.injected_holds.clear();
        if let Ok(released) = self.router.release_all() {
            packets.extend(released);
        }
        self.emit(packets)
    }

    /// Move the absolute mouse pointer to normalized 0..=4096 coordinates.
    pub fn inject_mouse_move_absolute(
        &mut self,
        x: u16,
        y: u16,
    ) -> Result<Vec<InputPacket>, String> {
        let packet = self
            .router
            .pointer_absolute(x, y)
            .map_err(|error| error.to_string())?;
        Ok(self.emit(packet.into_iter().collect()))
    }

    /// Press or release a mouse button at the current absolute position
    /// (or emit a zero-delta relative report in relative mode).
    pub fn inject_mouse_button(
        &mut self,
        button: MouseButton,
        pressed: bool,
    ) -> Result<Vec<InputPacket>, String> {
        let packet = self
            .router
            .pointer_button_injected(button, pressed)
            .map_err(|error| error.to_string())?;
        Ok(self.emit(packet.into_iter().collect()))
    }

    /// Scroll the wheel by signed HID lines (positive = up).
    pub fn inject_mouse_scroll(&mut self, lines: i32) -> Result<Vec<InputPacket>, String> {
        let packets = self
            .router
            .wheel(lines)
            .map_err(|error| error.to_string())?;
        Ok(self.emit(packets))
    }

    /// Move relatively by `(dx, dy)` counts (only emits in relative mode).
    pub fn inject_mouse_move_relative(
        &mut self,
        dx: i32,
        dy: i32,
    ) -> Result<Vec<InputPacket>, String> {
        self.router.motion_relative(dx as f32, dy as f32);
        let packets = self
            .router
            .flush_relative()
            .map_err(|error| error.to_string())?;
        Ok(self.emit(packets))
    }

    /// Press at `from`, interpolate through `steps` moves to `to`, release.
    pub fn inject_mouse_drag(
        &mut self,
        from: (u16, u16),
        to: (u16, u16),
        button: MouseButton,
        steps: usize,
    ) -> Result<Vec<InputPacket>, String> {
        if self.router.mode() != MouseMode::Absolute {
            return Err("mouse drag requires absolute mouse mode".to_string());
        }
        let mut packets = Vec::new();
        if let Some(packet) = self
            .router
            .pointer_absolute(from.0, from.1)
            .map_err(|error| error.to_string())?
        {
            packets.push(packet);
        }
        if let Some(packet) = self
            .router
            .pointer_button_injected(button, true)
            .map_err(|error| error.to_string())?
        {
            packets.push(packet);
        }
        for (x, y) in drag_points(from, to, steps) {
            if let Some(packet) = self
                .router
                .pointer_absolute(x, y)
                .map_err(|error| error.to_string())?
            {
                packets.push(packet);
            }
        }
        if let Some(packet) = self
            .router
            .pointer_button_injected(button, false)
            .map_err(|error| error.to_string())?
        {
            packets.push(packet);
        }
        Ok(self.emit(packets))
    }

    /// Queue `text` for target typing through the active keyboard layout.
    ///
    /// Cancels any previous injection first and releases held keys so the
    /// layout job starts from a clean report. The job is driven by
    /// [`HostInput::pump_injection`] / [`HostInput::pump_paste`].
    pub fn inject_type_text(&mut self, text: &str, now: Instant) -> Result<InjectedText, String> {
        if text.is_empty() {
            return Err("text is empty".to_string());
        }
        if text.chars().count() > MAX_TEXT_CHARS {
            return Err(format!("text exceeds {MAX_TEXT_CHARS} characters"));
        }
        let flags = self.router.keyboard_flags();
        let plan = plan_text(text, self.router.layout(), flags, now);
        let progress = plan.job.progress();
        if progress.total_chars == 0 {
            return Err(if progress.skipped_chars > 0 {
                format!(
                    "text has no typeable characters on layout '{}' ({} skipped)",
                    self.keyboard_layout_id(),
                    progress.skipped_chars
                )
            } else {
                "text is empty".to_string()
            });
        }
        let _ = self.cancel_paste();
        self.injected_holds.clear();
        if let Ok(released) = self.router.release_all() {
            let _ = self.emit(released);
        }
        self.serial_error = None;
        self.send_error = None;
        self.paste = Some(plan.job);
        Ok(InjectedText {
            total_chars: progress.total_chars,
            skipped_chars: progress.skipped_chars,
            unsupported: plan.unsupported,
        })
    }

    pub fn serial_error(&self) -> Option<&str> {
        self.serial_error.as_deref()
    }

    #[allow(dead_code)]
    pub fn capture_state(&self) -> PointerCaptureState {
        self.capture.state()
    }

    pub fn relative_supported(&self) -> bool {
        self.capture.policy().supported
    }

    pub fn policy_reason(&self) -> &'static str {
        self.capture.policy().reason
    }

    pub fn stats(&self) -> InputStats {
        self.router.stats()
    }

    #[cfg(test)]
    pub fn router(&self) -> &InputRouter {
        &self.router
    }

    pub fn sent_packets(&self) -> u64 {
        self.sent_packets
    }

    pub fn snapshot(&self) -> InputSnapshot {
        InputSnapshot {
            connected: self.connected(),
            serial_error: self.serial_error().map(str::to_string),
            send_error: self.send_error.clone(),
            capture: self.capture.state(),
            relative_supported: self.relative_supported(),
            policy_reason: self.policy_reason(),
            stats: self.stats(),
            sent_packets: self.sent_packets(),
        }
    }

    /// Enable or disable input capture; releases the old mode before switching.
    pub fn set_capture(&mut self, active: bool) -> Vec<InputPacket> {
        if active {
            self.capture.activate();
        } else {
            self.capture.deactivate();
        }
        self.sync_router_mode()
    }

    pub fn toggle_capture(&mut self) -> Vec<InputPacket> {
        let active = self.capture.is_active();
        self.set_capture(!active)
    }

    /// Swallow pointer events for the next [`HostInput::handle_frame`] call.
    ///
    /// Toolbar buttons that toggle capture or mouse mode are activated by a
    /// pointer click; the same frame's `PointerButton`/`MouseMoved` events
    /// must not be forwarded to the target (otherwise enabling capture sends
    /// a stray click and the click that switches mode to relative starts
    /// moving the target cursor).
    pub fn suppress_next_pointer_frame(&mut self) {
        self.suppress_pointer_frame = true;
    }

    /// Toggle the absolute/relative preference (matches the capture state).
    pub fn toggle_relative(&mut self) -> Vec<InputPacket> {
        let want = self.capture.state().want_relative;
        self.set_relative(!want)
    }

    pub fn set_relative(&mut self, relative: bool) -> Vec<InputPacket> {
        self.capture.set_relative(relative);
        self.sync_router_mode()
    }

    fn sync_router_mode(&mut self) -> Vec<InputPacket> {
        let target = self.capture.state().mouse_mode;
        if self.router.mode() == target {
            return Vec::new();
        }
        match self.router.switch_mode(target) {
            Ok(packets) => self.emit(packets),
            Err(_) => {
                self.router.set_mode(target);
                Vec::new()
            }
        }
    }

    /// Release everything and drop capture (focus loss / window shutdown).
    pub fn focus_lost(&mut self) -> Vec<InputPacket> {
        let mut produced = self.take_cancelled_paste_packets().unwrap_or_default();
        self.injected_holds.clear();
        self.capture.focus_lost();
        if let Ok(packets) = self.router.release_all() {
            produced.extend(self.emit(packets));
        }
        // Everything was just released in the old mode; align silently.
        self.router.set_mode(self.capture.state().mouse_mode);
        self.wheel.reset();
        produced
    }

    fn emit(&mut self, packets: Vec<InputPacket>) -> Vec<InputPacket> {
        if let Some(serial) = self.serial.as_mut() {
            if !packets.is_empty() {
                self.send_error = None;
            }
            for packet in &packets {
                match serial.send_packet(packet.as_bytes()) {
                    Ok(()) => {
                        self.sent_packets += 1;
                    }
                    Err(error) => {
                        self.send_error
                            .get_or_insert_with(|| format!("input send failed: {error}"));
                    }
                }
            }
        }
        packets
    }

    #[allow(clippy::too_many_arguments)]
    fn route_key(
        &mut self,
        key: PhysicalKey,
        logical_key: Option<&str>,
        text: Option<char>,
        pressed: bool,
        repeat: bool,
        host_modifiers: HostModifiers,
    ) -> Vec<InputPacket> {
        let input = LayoutKeyInput {
            key,
            logical_key,
            text,
            pressed,
            repeat,
            host_modifiers,
        };
        match self.router.handle_layout_key(input) {
            Ok(Some(packet)) => self.emit(vec![packet]),
            Ok(None) => Vec::new(),
            Err(_) => Vec::new(),
        }
    }

    /// Process one frame of egui events and return all packets produced.
    ///
    /// UI hotkeys (`F9` capture toggle, `F10`/`F11` fullscreen, `Esc` while
    /// fullscreen or capturing) are consumed here and never forwarded. Call
    /// [`HostInput::sync_viewport`] afterwards to apply grab/cursor changes.
    pub fn handle_frame(
        &mut self,
        events: &[egui::Event],
        modifiers: egui::Modifiers,
        focused: bool,
        fullscreen: bool,
        geometry: Option<VideoGeometry>,
        pointer_fallback: Option<egui::Pos2>,
    ) -> Vec<InputPacket> {
        self.focused = focused;
        if !focused {
            if self.was_focused {
                self.was_focused = false;
                return self.focus_lost();
            }
            return Vec::new();
        }
        self.was_focused = true;
        self.events_seen += events.len() as u64;
        let suppress_pointer = std::mem::take(&mut self.suppress_pointer_frame);
        if self.pointer.is_none() {
            self.pointer = pointer_fallback;
        }
        let mut produced = Vec::new();
        let mut pending_abs_move: Option<Viewport> = None;

        let pasting = self.paste.is_some();
        // Logical modifier state (egui reports modifiers separately from key
        // events; modifiers have no Event::Key of their own). Host Paste owns
        // the keyboard reports while running, so host modifiers are ignored.
        if !pasting {
            if let Ok(Some(packet)) = self.router.sync_modifiers(modifier_snapshot(modifiers)) {
                produced.extend(self.emit(vec![packet]));
            }
        }

        let mut index = 0usize;
        while index < events.len() {
            let event = &events[index];
            index += 1;
            if suppress_pointer
                && matches!(
                    event,
                    egui::Event::PointerMoved(_)
                        | egui::Event::PointerButton { .. }
                        | egui::Event::MouseMoved(_)
                        | egui::Event::MouseWheel { .. }
                )
            {
                continue;
            }
            match event {
                egui::Event::Key {
                    key,
                    physical_key,
                    pressed,
                    repeat,
                    modifiers: event_modifiers,
                } => {
                    if *pressed && key.name().starts_with("Browser") {
                        self.browser_keys += 1;
                    }
                    if matches!(key, egui::Key::F10 | egui::Key::F11) {
                        continue;
                    }
                    if *key == CAPTURE_HOTKEY {
                        if *pressed && !*repeat {
                            produced.extend(self.toggle_capture());
                        }
                        continue;
                    }
                    if *key == egui::Key::Escape && (fullscreen || self.capture.is_active()) {
                        if *pressed && !*repeat && self.capture.is_active() {
                            produced.extend(self.set_capture(false));
                        }
                        continue;
                    }
                    if pasting {
                        continue;
                    }
                    let mapped = physical_key
                        .and_then(physical_key_from_egui)
                        .or_else(|| physical_key_from_egui(*key));
                    if let Some(physical) = mapped {
                        // egui-winit emits `Event::Key` (press) immediately
                        // followed by `Event::Text` for printable characters.
                        // Pair the character with this press so the target
                        // layout can resolve non-ASCII/dead-key/AltGr input;
                        // the paired `Event::Text` is consumed here.
                        let mut text = None;
                        if *pressed && !*repeat {
                            if let Some(egui::Event::Text(raw)) = events.get(index) {
                                text = single_text_char(raw);
                                index += 1;
                            }
                        }
                        let host = host_modifiers(*event_modifiers);
                        produced.extend(self.route_key(
                            physical,
                            Some(key.name()),
                            text,
                            *pressed,
                            *repeat,
                            host,
                        ));
                    }
                }
                // Paired `Event::Text` events were consumed alongside their
                // key press above; unpaired text (IME commits, multi-character
                // graphemes) is not forwarded as target key reports.
                egui::Event::Text(_) => {}
                egui::Event::PointerMoved(pos) => {
                    self.pointer = Some(*pos);
                    if self.router.mode() == MouseMode::Absolute {
                        if let Some(viewport) =
                            geometry.and_then(|geometry| geometry.viewport([pos.x, pos.y]))
                        {
                            // Coalesce bursts of cursor events into one absolute
                            // report carrying the latest position for this frame.
                            self.last_viewport = Some(viewport);
                            pending_abs_move = Some(viewport);
                        }
                    }
                }
                egui::Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    ..
                } => {
                    self.button_events += 1;
                    self.pointer = Some(*pos);
                    let Some(button) = mouse_button_from_egui(*button) else {
                        continue;
                    };
                    let mut forwarded = false;
                    match self.router.mode() {
                        MouseMode::Absolute => {
                            pending_abs_move = None;
                            let viewport = geometry
                                .and_then(|geometry| geometry.viewport([pos.x, pos.y]))
                                .or_else(|| {
                                    // A drag that leaves the video panel (e.g. over the
                                    // toolbar) must still release the held button on the
                                    // target at its last mapped position.
                                    if !*pressed && self.router.mouse().is_button_down(button) {
                                        self.last_viewport
                                    } else {
                                        None
                                    }
                                });
                            if let Some(viewport) = viewport {
                                if *pressed {
                                    self.last_viewport = Some(viewport);
                                }
                                if let Ok(Some(packet)) =
                                    self.router
                                        .pointer_button(Some(&viewport), button, *pressed)
                                {
                                    produced.extend(self.emit(vec![packet]));
                                    forwarded = true;
                                }
                            }
                        }
                        MouseMode::Relative => {
                            if let Ok(Some(packet)) =
                                self.router.pointer_button(None, button, *pressed)
                            {
                                produced.extend(self.emit(vec![packet]));
                                forwarded = true;
                            }
                        }
                    }
                    if button.requires_mouse_extension() {
                        if *pressed {
                            match button {
                                MouseButton::Back => self.back_presses += 1,
                                MouseButton::Forward => self.forward_presses += 1,
                                _ => {}
                            }
                        }
                        if !forwarded {
                            self.side_button_drops += 1;
                        }
                    }
                }
                egui::Event::MouseMoved(delta) => {
                    self.motion_events += 1;
                    if self.router.mode() == MouseMode::Relative {
                        self.router.motion_relative(delta.x, delta.y);
                    }
                }
                egui::Event::MouseWheel { unit, delta, .. } => {
                    let lines = self.wheel.lines(*unit, *delta);
                    let pan = self.wheel.pan_lines(*unit, *delta);
                    if lines == 0 && pan == 0 {
                        continue;
                    }
                    match self.router.mode() {
                        MouseMode::Relative => {
                            if let Ok(packets) = self.router.wheel_pan(lines, pan) {
                                produced.extend(self.emit(packets));
                            }
                        }
                        MouseMode::Absolute => {
                            let inside = geometry
                                .and_then(|geometry| {
                                    self.pointer.and_then(|pointer| {
                                        geometry.viewport([pointer.x, pointer.y])
                                    })
                                })
                                .is_some();
                            if inside {
                                if let Ok(packets) = self.router.wheel_pan(lines, pan) {
                                    produced.extend(self.emit(packets));
                                }
                            }
                        }
                    }
                }
                egui::Event::PointerGone => {
                    self.pointer = None;
                    pending_abs_move = None;
                }
                // egui-winit converts Cmd/Ctrl+C/X/V into Copy/Cut/Paste
                // events instead of `Event::Key`; forward the physical key so
                // the target still receives the shortcut. The matching release
                // still arrives as `Event::Key` and clears the key. These
                // events are always shortcuts, so the target layout `key_map`
                // resolves them without character Shift/AltGr.
                egui::Event::Copy => {
                    if !pasting {
                        let shortcut = HostModifiers {
                            ctrl: true,
                            ..host_modifiers(modifiers)
                        };
                        produced.extend(self.route_key(
                            PhysicalKey::KeyC,
                            Some("Key_C"),
                            None,
                            true,
                            false,
                            shortcut,
                        ));
                    }
                }
                egui::Event::Cut => {
                    if !pasting {
                        let shortcut = HostModifiers {
                            ctrl: true,
                            ..host_modifiers(modifiers)
                        };
                        produced.extend(self.route_key(
                            PhysicalKey::KeyX,
                            Some("Key_X"),
                            None,
                            true,
                            false,
                            shortcut,
                        ));
                    }
                }
                egui::Event::Paste(_) => {
                    if !pasting {
                        let shortcut = HostModifiers {
                            ctrl: true,
                            ..host_modifiers(modifiers)
                        };
                        produced.extend(self.route_key(
                            PhysicalKey::KeyV,
                            Some("Key_V"),
                            None,
                            true,
                            false,
                            shortcut,
                        ));
                    }
                }
                egui::Event::WindowFocused(false) if self.was_focused => {
                    self.was_focused = false;
                    produced.extend(self.focus_lost());
                }
                _ => {}
            }
        }

        if self.router.mode() == MouseMode::Absolute {
            if let Some(viewport) = pending_abs_move {
                if let Ok(Some(packet)) = self.router.pointer_move(Some(&viewport)) {
                    produced.extend(self.emit(vec![packet]));
                }
            }
        } else if self.router.mode() == MouseMode::Relative {
            if let Ok(packets) = self.router.flush_relative() {
                if !packets.is_empty() {
                    produced.extend(self.emit(packets));
                }
            }
        }
        produced
    }

    /// Apply cursor grab / visibility commands only when they changed.
    pub fn sync_viewport(&mut self, ctx: &egui::Context) {
        let state = self.capture.state();
        let (grab, visible) = cursor_commands(&state);
        if self.applied_grab != Some(grab) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorGrab(grab));
            self.applied_grab = Some(grab);
        }
        if self.cursor_visible != visible {
            ctx.send_viewport_cmd(egui::ViewportCommand::CursorVisible(visible));
            self.cursor_visible = visible;
        }
    }

    /// Release all inputs and close the serial session (legacy helper used by
    /// tests; the orchestrator drives `release_input`/`close_serial` directly).
    #[allow(dead_code)]
    pub fn shutdown(&mut self) {
        self.release_input();
        self.close_serial();
    }

    /// Compact state line for the `--log` start line.
    pub fn summary(&self) -> String {
        let state = self.capture.state();
        format!(
            "connected={} serial_baudrate={} capture={} want_relative={} mouse_mode={} grab={} fallback={} focused={} sent_packets={} serial_error={} send_error={} keyboard_layout={} mouse_ext={}",
            self.connected(),
            self.serial_baudrate()
                .map(|baudrate| baudrate.to_string())
                .unwrap_or_else(|| "-".to_string()),
            state.active,
            state.want_relative,
            state.mouse_mode.label(),
            state.grab.label(),
            state.fallback_active,
            self.focused,
            self.sent_packets,
            self.serial_error.as_deref().unwrap_or("-"),
            self.send_error.as_deref().unwrap_or("-"),
            self.keyboard_layout_id(),
            self.mouse_extension_supported(),
        )
    }

    /// Per-second diagnostic fields appended to the `--log` status line.
    pub fn log_fields(&self) -> String {
        let stats = self.router.stats();
        let state = self.capture.state();
        let paste = self.paste_progress();
        format!(
            "input_connected={} input_serial_baudrate={} input_capture={} input_mode={} input_grab={} input_focused={} input_events={} input_motion_events={} input_button_events={} input_back_presses={} input_forward_presses={} input_side_button_drops={} input_browser_keys={} input_packets_sent={} input_keyboard_packets={} input_mouse_abs_packets={} input_mouse_rel_packets={} input_keys={} input_repeats_ignored={} input_dropped_pixels={} input_release_all={} input_pasting={} input_paste_total={} input_paste_typed={} input_paste_skipped={} input_paste_steps_sent={} input_paste_total_steps={} input_error={} keyboard_layout={} input_mouse_ext={}",
            self.connected(),
            self.serial_baudrate()
                .map(|baudrate| baudrate.to_string())
                .unwrap_or_else(|| "-".to_string()),
            state.active,
            state.mouse_mode.label(),
            state.grab.label(),
            self.focused,
            self.events_seen,
            self.motion_events,
            self.button_events,
            self.back_presses,
            self.forward_presses,
            self.side_button_drops,
            self.browser_keys,
            self.sent_packets,
            stats.keyboard_packets,
            stats.mouse_absolute_packets,
            stats.mouse_relative_packets,
            stats.keys_pressed,
            stats.repeats_ignored,
            stats.relative_dropped_pixels,
            stats.release_all_count,
            paste.is_some(),
            paste.map(|progress| progress.total_chars).unwrap_or(0),
            paste.map(|progress| progress.typed_chars).unwrap_or(0),
            paste.map(|progress| progress.skipped_chars).unwrap_or(0),
            paste.map(|progress| progress.steps_sent).unwrap_or(0),
            paste.map(|progress| progress.total_steps).unwrap_or(0),
            if self.serial_error.is_some() || self.send_error.is_some() {
                "true"
            } else {
                "false"
            },
            self.keyboard_layout_id(),
            self.mouse_extension_supported(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use openterface_kvm_essential_core::input::modifiers;
    use openterface_kvm_essential_input::{InputPacket, MouseMode};

    /// Serializes tests that replace the process-wide Core mock backends.
    static BACKEND_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_backends() -> std::sync::MutexGuard<'static, ()> {
        BACKEND_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn key_event(key: egui::Key, physical: Option<egui::Key>, pressed: bool) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: physical,
            pressed,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn frame(
        host: &mut HostInput,
        events: &[egui::Event],
        geometry: Option<VideoGeometry>,
    ) -> Vec<InputPacket> {
        host.handle_frame(events, egui::Modifiers::NONE, true, false, geometry, None)
    }

    fn wheel_event(unit: egui::MouseWheelUnit, dy: f32) -> egui::Event {
        egui::Event::MouseWheel {
            unit,
            delta: egui::vec2(0.0, dy),
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn keyboard_bytes(packet: &InputPacket) -> &[u8] {
        match packet {
            InputPacket::Keyboard(bytes) => bytes.as_slice(),
            other => panic!("expected keyboard packet, got {}", other.kind()),
        }
    }

    fn panel_geometry() -> VideoGeometry {
        // 1000x700 panel with 1920x1080 video: letterbox bars top/bottom
        // (displayed video is 1000x562.5 at y offset 68.75).
        VideoGeometry::new([100.0, 50.0], [1000.0, 700.0], [1920, 1080])
    }

    #[test]
    fn physical_key_mapping_covers_common_keys_and_rejects_non_keys() {
        use egui::Key;
        assert_eq!(physical_key_from_egui(Key::A), Some(PhysicalKey::KeyA));
        assert_eq!(physical_key_from_egui(Key::Z), Some(PhysicalKey::KeyZ));
        assert_eq!(physical_key_from_egui(Key::Num0), Some(PhysicalKey::Digit0));
        assert_eq!(physical_key_from_egui(Key::Num1), Some(PhysicalKey::Digit1));
        assert_eq!(
            physical_key_from_egui(Key::Exclamationmark),
            Some(PhysicalKey::Digit1)
        );
        assert_eq!(
            physical_key_from_egui(Key::Semicolon),
            Some(PhysicalKey::Semicolon)
        );
        assert_eq!(
            physical_key_from_egui(Key::Colon),
            Some(PhysicalKey::Semicolon)
        );
        assert_eq!(
            physical_key_from_egui(Key::OpenBracket),
            Some(PhysicalKey::BracketLeft)
        );
        assert_eq!(
            physical_key_from_egui(Key::CloseCurlyBracket),
            Some(PhysicalKey::BracketRight)
        );
        assert_eq!(physical_key_from_egui(Key::Plus), Some(PhysicalKey::Equal));
        assert_eq!(
            physical_key_from_egui(Key::Questionmark),
            Some(PhysicalKey::Slash)
        );
        assert_eq!(
            physical_key_from_egui(Key::Backtick),
            Some(PhysicalKey::Backquote)
        );
        assert_eq!(physical_key_from_egui(Key::Enter), Some(PhysicalKey::Enter));
        assert_eq!(physical_key_from_egui(Key::Space), Some(PhysicalKey::Space));
        assert_eq!(
            physical_key_from_egui(Key::ArrowLeft),
            Some(PhysicalKey::ArrowLeft)
        );
        assert_eq!(
            physical_key_from_egui(Key::PageDown),
            Some(PhysicalKey::PageDown)
        );
        assert_eq!(physical_key_from_egui(Key::F1), Some(PhysicalKey::F1));
        assert_eq!(physical_key_from_egui(Key::F12), Some(PhysicalKey::F12));
        assert_eq!(physical_key_from_egui(Key::F24), Some(PhysicalKey::F24));
        assert_eq!(physical_key_from_egui(Key::F25), None);
        assert_eq!(physical_key_from_egui(Key::Copy), None);
        assert_eq!(physical_key_from_egui(Key::Paste), None);
        assert_eq!(physical_key_from_egui(Key::BrowserBack), None);
    }

    #[test]
    fn modifier_snapshot_maps_command_to_gui() {
        let snapshot = modifier_snapshot(egui::Modifiers {
            alt: true,
            ctrl: false,
            shift: true,
            mac_cmd: true,
            command: true,
        });
        assert!(snapshot.alt && snapshot.shift && snapshot.gui && !snapshot.ctrl);
        #[cfg(target_os = "macos")]
        assert_eq!(
            snapshot.bits(),
            modifiers::LALT | modifiers::LSHIFT | modifiers::LGUI
        );
        // Command-only (the egui-winit macOS state) must set GUI.
        let command_only = modifier_snapshot(egui::Modifiers {
            command: true,
            mac_cmd: true,
            ..Default::default()
        });
        assert!(command_only.gui);
        assert_eq!(
            modifier_snapshot(egui::Modifiers::NONE),
            ModifierSnapshot::default()
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_modifier_mapping_separates_ctrl_and_gui() {
        // egui-winit on Windows reports Ctrl as `command` (and not `mac_cmd`);
        // the Windows key is reported as `mac_cmd`.
        let ctrl = modifier_snapshot(egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        });
        assert!(ctrl.ctrl && !ctrl.gui);
        assert_eq!(ctrl.bits(), modifiers::LCTRL);

        let win = modifier_snapshot(egui::Modifiers {
            mac_cmd: true,
            ..Default::default()
        });
        assert!(win.gui && !win.ctrl);
        assert_eq!(win.bits(), modifiers::LGUI);

        let combo = modifier_snapshot(egui::Modifiers {
            ctrl: true,
            shift: true,
            command: true,
            ..Default::default()
        });
        assert_eq!(combo.bits(), modifiers::LCTRL | modifiers::LSHIFT);
    }

    #[test]
    fn absolute_pointer_moves_are_coalesced_per_frame() {
        let geometry = panel_geometry();
        let mut host = HostInput::detached(HostPlatform::Windows);
        let packets = frame(
            &mut host,
            &[
                egui::Event::PointerMoved(egui::pos2(600.0, 400.0)),
                egui::Event::PointerMoved(egui::pos2(900.0, 300.0)),
                egui::Event::PointerMoved(egui::pos2(1099.0, 400.0)),
            ],
            Some(geometry),
        );
        // Only one absolute report is emitted, carrying the final position.
        assert_eq!(packets.len(), 1);
        match &packets[0] {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(u16::from_le_bytes([bytes[7], bytes[8]]), 4092);
                assert_eq!(u16::from_le_bytes([bytes[9], bytes[10]]), 2048);
            }
            other => panic!("expected absolute packet, got {}", other.kind()),
        }
        assert_eq!(host.stats().mouse_absolute_packets, 1);

        // A button press at the moved position consumes the pending move and
        // emits only the button packet; a later move is coalesced separately.
        let packets = frame(
            &mut host,
            &[
                egui::Event::PointerMoved(egui::pos2(600.0, 400.0)),
                egui::Event::PointerButton {
                    pos: egui::pos2(700.0, 300.0),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerMoved(egui::pos2(900.0, 300.0)),
            ],
            Some(geometry),
        );
        assert_eq!(packets.len(), 2);
        let moved_expected = geometry.viewport([900.0, 300.0]).unwrap().map();
        match (&packets[0], &packets[1]) {
            (InputPacket::MouseAbsolute(press), InputPacket::MouseAbsolute(moved)) => {
                assert_eq!(press[6], 0x01);
                assert_eq!(u16::from_le_bytes([moved[7], moved[8]]), moved_expected.0);
                assert_eq!(u16::from_le_bytes([moved[9], moved[10]]), moved_expected.1);
                assert_eq!(moved[6], 0x01);
            }
            other => panic!("unexpected coalesced packets: {:?}", other),
        }
    }

    #[test]
    fn wheel_accumulator_handles_lines_pages_and_fractional_points() {
        let mut wheel = WheelAccumulator::new();
        assert_eq!(
            wheel.lines(egui::MouseWheelUnit::Line, egui::vec2(0.0, 2.0)),
            2
        );
        assert_eq!(
            wheel.lines(egui::MouseWheelUnit::Line, egui::vec2(0.0, -1.0)),
            -1
        );
        assert_eq!(
            wheel.lines(egui::MouseWheelUnit::Page, egui::vec2(0.0, 1.0)),
            PAGE_WHEEL_LINES
        );

        // Trackpad points: 20 + 20 points = one line, remainder keeps accumulating.
        assert_eq!(
            wheel.lines(egui::MouseWheelUnit::Point, egui::vec2(0.0, 20.0)),
            0
        );
        assert_eq!(
            wheel.lines(egui::MouseWheelUnit::Point, egui::vec2(0.0, 20.0)),
            1
        );
        assert_eq!(wheel.pending_points(), 0.0);
        // Negative scroll crosses zero with a fractional remainder.
        assert_eq!(
            wheel.lines(egui::MouseWheelUnit::Point, egui::vec2(0.0, -50.0)),
            -1
        );
        assert!((wheel.pending_points() + 10.0).abs() < 1e-4);
        // Non-finite deltas are ignored.
        assert_eq!(
            wheel.lines(egui::MouseWheelUnit::Point, egui::vec2(0.0, f32::NAN)),
            0
        );
        wheel.reset();
        assert_eq!(wheel.pending_points(), 0.0);
    }

    #[test]
    fn geometry_maps_letterboxed_pointer_and_clamps_bars() {
        let geometry = panel_geometry();
        // Center of the panel is the center of the video.
        let center = geometry.viewport([600.0, 400.0]).expect("center");
        assert_eq!(center.map(), (2048, 2048));
        // Displayed video runs from y=118.75 to y=681.25 in window coords.
        let inside_top = geometry.viewport([600.0, 118.75]).expect("top edge");
        assert_eq!(inside_top.map(), (2048, 0));
        let inside_bottom = geometry.viewport([600.0, 681.25]).expect("bottom edge");
        assert_eq!(inside_bottom.map(), (2048, 4096));
        // Points in the letterbox bars clamp to the video top/bottom.
        assert_eq!(geometry.viewport([600.0, 60.0]).unwrap().map(), (2048, 0));
        assert_eq!(
            geometry.viewport([600.0, 740.0]).unwrap().map(),
            (2048, 4096)
        );
        // Horizontal edges (continuous panel coordinates: 1 px before the
        // right edge maps to 4096 * 999/1000 ≈ 4092).
        assert_eq!(geometry.viewport([100.0, 400.0]).unwrap().map(), (0, 2048));
        assert_eq!(
            geometry.viewport([1099.0, 400.0]).unwrap().map(),
            (4092, 2048)
        );
        // Pillarbox bars clamp to the video left/right edges.
        let pillarbox = VideoGeometry::new([0.0, 0.0], [1400.0, 700.0], [1920, 1080]);
        assert_eq!(
            pillarbox.viewport([700.0, 350.0]).unwrap().map(),
            (2048, 2048)
        );
        assert_eq!(pillarbox.viewport([20.0, 350.0]).unwrap().map(), (0, 2048));
        assert_eq!(
            pillarbox.viewport([1390.0, 350.0]).unwrap().map(),
            (4096, 2048)
        );
        // Outside the panel (toolbar/footer) or degenerate geometry yields None.
        assert!(geometry.viewport([50.0, 400.0]).is_none());
        assert!(geometry.viewport([600.0, 50.0 - 1.0]).is_none());
        let empty = VideoGeometry::new([0.0, 0.0], [100.0, 100.0], [0, 0]);
        assert!(empty.viewport([50.0, 50.0]).is_none());
    }

    #[test]
    fn cursor_commands_track_grab_and_visibility() {
        let capture = PointerCapture::new(HostPlatform::MacOs);
        let (grab, visible) = cursor_commands(&capture.state());
        assert_eq!(grab, egui::viewport::CursorGrab::None);
        assert!(visible);

        let mut capture = PointerCapture::new(HostPlatform::MacOs);
        capture.activate();
        let (grab, visible) = cursor_commands(&capture.state());
        assert_eq!(grab, egui::viewport::CursorGrab::Locked);
        assert!(!visible);

        // Absolute mode with capture active keeps the cursor visible.
        capture.set_relative(false);
        let (grab, visible) = cursor_commands(&capture.state());
        assert_eq!(grab, egui::viewport::CursorGrab::None);
        assert!(visible);

        // Wayland falls back to absolute with no grab.
        let mut wayland = PointerCapture::new(HostPlatform::LinuxWayland);
        wayland.activate();
        let state = wayland.state();
        assert!(state.fallback_active);
        let (grab, visible) = cursor_commands(&state);
        assert_eq!(grab, egui::viewport::CursorGrab::None);
        assert!(visible);
    }

    #[test]
    fn key_events_route_and_hotkeys_are_consumed() {
        let mut host = HostInput::detached(HostPlatform::MacOs);

        // 'a' press/release → keyboard packets with usage 0x04.
        let packets = frame(
            &mut host,
            &[
                key_event(egui::Key::A, Some(egui::Key::A), true),
                key_event(egui::Key::A, Some(egui::Key::A), false),
            ],
            None,
        );
        assert_eq!(packets.len(), 2);
        assert_eq!(keyboard_bytes(&packets[0])[7], 0x04);
        assert_eq!(&keyboard_bytes(&packets[1])[7..13], &[0u8; 6]);

        // F10/F11 fullscreen keys are never forwarded.
        let packets = frame(
            &mut host,
            &[
                key_event(egui::Key::F10, Some(egui::Key::F10), true),
                key_event(egui::Key::F11, Some(egui::Key::F11), true),
                key_event(egui::Key::F10, Some(egui::Key::F10), false),
            ],
            None,
        );
        assert!(packets.is_empty());

        // Escape is a normal target key when neither fullscreen nor captured.
        let packets = frame(
            &mut host,
            &[key_event(egui::Key::Escape, Some(egui::Key::Escape), true)],
            None,
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(keyboard_bytes(&packets[0])[7], 0x29);
        frame(
            &mut host,
            &[key_event(egui::Key::Escape, Some(egui::Key::Escape), false)],
            None,
        );

        // F9 activates capture: switches Absolute→Relative, releases old mode.
        let packets = frame(
            &mut host,
            &[key_event(egui::Key::F9, Some(egui::Key::F9), true)],
            None,
        );
        assert!(host.capture_state().active);
        assert_eq!(host.router().mode(), MouseMode::Relative);
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[1].kind(), "mouse_abs"); // release in old mode
                                                    // F9 release does nothing.
        let packets = frame(
            &mut host,
            &[key_event(egui::Key::F9, Some(egui::Key::F9), false)],
            None,
        );
        assert!(packets.is_empty());

        // Esc releases capture instead of reaching the target.
        let packets = frame(
            &mut host,
            &[key_event(egui::Key::Escape, Some(egui::Key::Escape), true)],
            None,
        );
        assert!(!host.capture_state().active);
        assert_eq!(host.router().mode(), MouseMode::Absolute);
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[1].kind(), "mouse_rel"); // release in relative mode
        let packets = frame(
            &mut host,
            &[key_event(egui::Key::Escape, Some(egui::Key::Escape), false)],
            None,
        );
        assert!(packets.is_empty());
    }

    #[test]
    fn layout_text_pairing_and_logical_names_route_through_target_layout() {
        let mut host = HostInput::detached(HostPlatform::MacOs);
        assert_eq!(host.keyboard_layout_id(), "qwerty_us");
        assert!(host
            .set_keyboard_layout("does_not_exist")
            .unwrap_err()
            .contains("unknown keyboard layout"));
        assert_eq!(host.keyboard_layout_id(), "qwerty_us");

        // Switching starts with a full release (keyboard + mouse).
        let packets = host
            .set_keyboard_layout("qwertz_de")
            .expect("switch to German layout");
        assert_eq!(packets.len(), 2);
        assert_eq!(keyboard_bytes(&packets[0])[5], 0);
        assert!(keyboard_bytes(&packets[0])[7..13]
            .iter()
            .all(|byte| *byte == 0));
        assert_eq!(packets[1].kind(), "mouse_abs");
        assert_eq!(host.keyboard_layout_id(), "qwertz_de");

        // Event::Key press paired with the immediately following Event::Text:
        // '@' on a German target is Key_Q (0x14) + AltGr (RALT), one packet.
        let q_press = egui::Event::Key {
            key: egui::Key::Q,
            physical_key: Some(egui::Key::Q),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let packets = frame(
            &mut host,
            &[q_press, egui::Event::Text("@".to_string())],
            None,
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(keyboard_bytes(&packets[0])[5], modifiers::RALT);
        assert_eq!(keyboard_bytes(&packets[0])[7], 0x14);
        // Release arrives without a Text event and clears RALT + the key.
        let packets = frame(
            &mut host,
            &[key_event(egui::Key::Q, Some(egui::Key::Q), false)],
            None,
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(keyboard_bytes(&packets[0])[5], 0);
        assert!(keyboard_bytes(&packets[0])[7..13]
            .iter()
            .all(|byte| *byte == 0));

        // Multiple presses in one frame each consume their own Text event.
        let packets = frame(
            &mut host,
            &[
                key_event(egui::Key::A, Some(egui::Key::A), true),
                egui::Event::Text("ä".to_string()),
                key_event(egui::Key::B, Some(egui::Key::B), true),
                egui::Event::Text("ß".to_string()),
            ],
            None,
        );
        assert_eq!(packets.len(), 2);
        assert_eq!(&keyboard_bytes(&packets[0])[5..8], &[0, 0, 0x34]);
        assert_eq!(&keyboard_bytes(&packets[1])[7..9], &[0x34, 0x2D]);
        let packets = frame(
            &mut host,
            &[
                key_event(egui::Key::A, Some(egui::Key::A), false),
                key_event(egui::Key::B, Some(egui::Key::B), false),
            ],
            None,
        );
        assert_eq!(packets.len(), 2);
        assert_eq!(keyboard_bytes(&packets[0])[7], 0x2D);
        assert!(keyboard_bytes(&packets[1])[7..13]
            .iter()
            .all(|byte| *byte == 0));

        // Logical key name alone (no Text) also maps through the layout:
        // logical Y on a German target lives on the US Z position (usage 0x1D).
        let packets = frame(
            &mut host,
            &[key_event(egui::Key::Y, Some(egui::Key::Y), true)],
            None,
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(keyboard_bytes(&packets[0])[7], 0x1D);
        frame(
            &mut host,
            &[key_event(egui::Key::Y, Some(egui::Key::Y), false)],
            None,
        );

        // Unpaired Text events (IME commit / control text) are ignored.
        let packets = frame(&mut host, &[egui::Event::Text("中".to_string())], None);
        assert!(packets.is_empty());

        // UI hotkeys stay consumed under a non-US layout.
        let packets = frame(
            &mut host,
            &[key_event(egui::Key::F9, Some(egui::Key::F9), true)],
            None,
        );
        assert!(host.capture_state().active);
        assert_eq!(packets.len(), 2);
        assert!(packets.iter().all(|packet| packet.kind() != "keyboard"
            || keyboard_bytes(packet)[7..13].iter().all(|byte| *byte == 0)));
        let packets = frame(
            &mut host,
            &[
                key_event(egui::Key::F10, Some(egui::Key::F10), true),
                key_event(egui::Key::F11, Some(egui::Key::F11), true),
            ],
            None,
        );
        assert!(packets.is_empty());
        let packets = frame(
            &mut host,
            &[key_event(egui::Key::Escape, Some(egui::Key::Escape), true)],
            None,
        );
        assert!(!host.capture_state().active);
        assert_eq!(packets.len(), 2);
        assert!(packets.iter().all(|packet| packet.kind() != "keyboard"
            || keyboard_bytes(packet)[7..13].iter().all(|byte| *byte == 0)));

        assert!(host.summary().contains("keyboard_layout=qwertz_de"));
        assert!(host.log_fields().contains("keyboard_layout=qwertz_de"));
    }

    #[test]
    fn capture_switches_pointer_events_between_absolute_and_relative() {
        let mut host = HostInput::detached(HostPlatform::MacOs);
        let geometry = panel_geometry();

        // Absolute move in the video panel center.
        let packets = frame(
            &mut host,
            &[egui::Event::PointerMoved(egui::pos2(600.0, 400.0))],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].kind(), "mouse_abs");
        // Same coordinate again is deduplicated.
        let packets = frame(
            &mut host,
            &[egui::Event::PointerMoved(egui::pos2(600.0, 400.0))],
            Some(geometry),
        );
        assert!(packets.is_empty());
        // Move outside the video panel (toolbar) is ignored.
        let packets = frame(
            &mut host,
            &[egui::Event::PointerMoved(egui::pos2(20.0, 20.0))],
            Some(geometry),
        );
        assert!(packets.is_empty());

        // Left button press/release inside the panel keeps the position.
        let packets = frame(
            &mut host,
            &[
                egui::Event::PointerButton {
                    pos: egui::pos2(600.0, 400.0),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: egui::pos2(600.0, 400.0),
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            Some(geometry),
        );
        assert_eq!(packets.len(), 2);
        match &packets[0] {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(bytes[6], 0x01);
                assert_eq!(u16::from_le_bytes([bytes[7], bytes[8]]), 2048);
                assert_eq!(u16::from_le_bytes([bytes[9], bytes[10]]), 2048);
            }
            other => panic!("expected absolute packet, got {}", other.kind()),
        }
        match &packets[1] {
            InputPacket::MouseAbsolute(bytes) => assert_eq!(bytes[6], 0),
            other => panic!("expected absolute packet, got {}", other.kind()),
        }

        // Enter relative mode with F9.
        frame(
            &mut host,
            &[key_event(egui::Key::F9, Some(egui::Key::F9), true)],
            Some(geometry),
        );
        assert_eq!(host.router().mode(), MouseMode::Relative);
        let rel_before = host.stats().mouse_relative_packets;

        // Absolute pointer movement is ignored in relative mode.
        let packets = frame(
            &mut host,
            &[egui::Event::PointerMoved(egui::pos2(700.0, 300.0))],
            Some(geometry),
        );
        assert!(packets.is_empty());
        // Raw motion is accumulated then flushed at frame end.
        let packets = frame(
            &mut host,
            &[egui::Event::MouseMoved(egui::vec2(30.0, -10.0))],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        match &packets[0] {
            InputPacket::MouseRelative(bytes) => {
                assert_eq!(bytes[7] as i8, 30);
                assert_eq!(bytes[8] as i8, -10);
            }
            other => panic!("expected relative packet, got {}", other.kind()),
        }

        // Large motion is split into ±127 chunks.
        frame(
            &mut host,
            &[egui::Event::MouseMoved(egui::vec2(300.0, 0.0))],
            Some(geometry),
        );
        assert_eq!(host.stats().mouse_relative_packets, rel_before + 4);

        // Wheel in relative mode sends a relative wheel report (byte 9).
        let packets = frame(
            &mut host,
            &[wheel_event(egui::MouseWheelUnit::Line, 1.0)],
            None,
        );
        assert_eq!(packets.len(), 1);
        match &packets[0] {
            InputPacket::MouseRelative(bytes) => assert_eq!(bytes[9] as i8, 1),
            other => panic!("expected relative wheel packet, got {}", other.kind()),
        }

        // Buttons work in relative mode even outside the panel rect.
        let packets = frame(
            &mut host,
            &[egui::Event::PointerButton {
                pos: egui::pos2(10.0, 10.0),
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        match &packets[0] {
            // Relative report: [hdr(2), 0, 5, 5, report_id=1, buttons, dx, dy, wheel, checksum]
            InputPacket::MouseRelative(bytes) => assert_eq!(bytes[6], 0x02),
            other => panic!("expected relative button packet, got {}", other.kind()),
        }

        // F9 again leaves relative mode after releasing in the old mode.
        let packets = frame(
            &mut host,
            &[key_event(egui::Key::F9, Some(egui::Key::F9), true)],
            Some(geometry),
        );
        assert!(!host.capture_state().active);
        assert_eq!(host.router().mode(), MouseMode::Absolute);
        assert_eq!(packets.len(), 2);
        assert_eq!(packets[1].kind(), "mouse_rel");
        // A drag that leaves the video panel still releases the target button.
        let mut drag = HostInput::detached(HostPlatform::MacOs);
        frame(
            &mut drag,
            &[egui::Event::PointerButton {
                pos: egui::pos2(600.0, 400.0),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            Some(geometry),
        );
        frame(
            &mut drag,
            &[egui::Event::PointerMoved(egui::pos2(20.0, 20.0))],
            Some(geometry),
        );
        let packets = frame(
            &mut drag,
            &[egui::Event::PointerButton {
                pos: egui::pos2(20.0, 20.0),
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            }],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        match &packets[0] {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(bytes[6], 0);
                assert_eq!(u16::from_le_bytes([bytes[7], bytes[8]]), 2048);
                assert_eq!(u16::from_le_bytes([bytes[9], bytes[10]]), 2048);
            }
            other => panic!("expected absolute release packet, got {}", other.kind()),
        }
        assert!(!drag.router().mouse().is_button_down(MouseButton::Left));

        // Absolute pointer tracking resumes (a new coordinate emits a report).
        let packets = frame(
            &mut host,
            &[egui::Event::PointerMoved(egui::pos2(500.0, 300.0))],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].kind(), "mouse_abs");
        // Returning to the previous coordinate re-emits it after the mode switch.
        let packets = frame(
            &mut host,
            &[egui::Event::PointerMoved(egui::pos2(600.0, 400.0))],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].kind(), "mouse_abs");
    }

    #[test]
    fn focus_loss_releases_all_keys_and_capture_once() {
        let mut host = HostInput::detached(HostPlatform::MacOs);
        let geometry = panel_geometry();

        // Hold A, capture relative, hold B.
        frame(
            &mut host,
            &[key_event(egui::Key::A, Some(egui::Key::A), true)],
            Some(geometry),
        );
        frame(
            &mut host,
            &[key_event(egui::Key::F9, Some(egui::Key::F9), true)],
            Some(geometry),
        );
        frame(
            &mut host,
            &[key_event(egui::Key::B, Some(egui::Key::B), true)],
            Some(geometry),
        );
        assert!(host.capture_state().active);
        assert_eq!(host.router().mode(), MouseMode::Relative);
        let release_before = host.stats().release_all_count;

        // Focus lost: capture dropped, all keys released, relative mouse up.
        let packets = host.handle_frame(
            &[],
            egui::Modifiers::NONE,
            false,
            false,
            Some(geometry),
            None,
        );
        assert_eq!(packets.len(), 2);
        assert_eq!(keyboard_bytes(&packets[0])[5], 0);
        assert!(keyboard_bytes(&packets[0])[7..13]
            .iter()
            .all(|byte| *byte == 0));
        assert_eq!(packets[1].kind(), "mouse_rel");
        assert!(!host.capture_state().active);
        assert_eq!(host.router().mode(), MouseMode::Absolute);
        assert_eq!(host.stats().release_all_count, release_before + 1);

        // Repeated unfocused frames do not resend release packets.
        let packets = host.handle_frame(
            &[],
            egui::Modifiers::NONE,
            false,
            false,
            Some(geometry),
            None,
        );
        assert!(packets.is_empty());

        // A WindowFocused(false) event while the snapshot was still focused
        // behaves the same and is not duplicated on the next frame.
        let mut host = HostInput::detached(HostPlatform::MacOs);
        frame(
            &mut host,
            &[key_event(egui::Key::C, Some(egui::Key::C), true)],
            Some(geometry),
        );
        let packets = frame(
            &mut host,
            &[egui::Event::WindowFocused(false)],
            Some(geometry),
        );
        assert_eq!(packets.len(), 2);
        let packets = host.handle_frame(
            &[],
            egui::Modifiers::NONE,
            false,
            false,
            Some(geometry),
            None,
        );
        assert!(packets.is_empty());
    }

    #[test]
    fn absolute_wheel_requires_pointer_in_panel_and_splits() {
        let mut host = HostInput::detached(HostPlatform::MacOs);
        let geometry = panel_geometry();

        frame(
            &mut host,
            &[egui::Event::PointerMoved(egui::pos2(600.0, 400.0))],
            Some(geometry),
        );
        let packets = frame(
            &mut host,
            &[wheel_event(egui::MouseWheelUnit::Line, 3.0)],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        match &packets[0] {
            InputPacket::MouseAbsolute(bytes) => assert_eq!(bytes[11] as i8, 3),
            other => panic!("expected absolute wheel packet, got {}", other.kind()),
        }
        // Negative scroll (wheel down) sends negative wheel values.
        let packets = frame(
            &mut host,
            &[wheel_event(egui::MouseWheelUnit::Line, -2.0)],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        match &packets[0] {
            InputPacket::MouseAbsolute(bytes) => assert_eq!(bytes[11] as i8, -2),
            other => panic!("expected absolute wheel packet, got {}", other.kind()),
        }
        // Wheel beyond ±127 splits into multiple reports.
        let packets = frame(
            &mut host,
            &[wheel_event(egui::MouseWheelUnit::Line, 300.0)],
            Some(geometry),
        );
        assert_eq!(packets.len(), 3);
        let wheels: Vec<i8> = packets
            .iter()
            .map(|packet| match packet {
                InputPacket::MouseAbsolute(bytes) => bytes[11] as i8,
                other => panic!("expected absolute wheel packet, got {}", other.kind()),
            })
            .collect();
        assert_eq!(wheels, vec![127, 127, 46]);

        // Pointer over the toolbar: wheel is ignored.
        frame(
            &mut host,
            &[egui::Event::PointerMoved(egui::pos2(20.0, 20.0))],
            Some(geometry),
        );
        let packets = frame(
            &mut host,
            &[wheel_event(egui::MouseWheelUnit::Line, 1.0)],
            Some(geometry),
        );
        assert!(packets.is_empty());

        // Precise point deltas accumulate across frames and clamp to the bar.
        frame(
            &mut host,
            &[egui::Event::PointerMoved(egui::pos2(600.0, 60.0))],
            Some(geometry),
        );
        let packets = frame(
            &mut host,
            &[wheel_event(egui::MouseWheelUnit::Point, 20.0)],
            Some(geometry),
        );
        assert!(packets.is_empty());
        let packets = frame(
            &mut host,
            &[wheel_event(egui::MouseWheelUnit::Point, 20.0)],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        match &packets[0] {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(bytes[11] as i8, 1);
                assert_eq!(u16::from_le_bytes([bytes[9], bytes[10]]), 0);
            }
            other => panic!("expected absolute wheel packet, got {}", other.kind()),
        }
    }

    #[test]
    fn send_error_survives_a_failed_batch_until_a_successful_nonempty_batch() {
        use openterface_kvm_essential_core::mock::{MockHidBackend, MockSerialBackend};
        use openterface_kvm_essential_core::{DeviceInfo, SerialBackend, Status};
        use openterface_kvm_essential_kvm::serial::SerialError;
        use std::collections::VecDeque;
        use std::sync::{Arc, Mutex};

        struct ScriptedSerial {
            inner: MockSerialBackend,
            outcomes: Arc<Mutex<VecDeque<Status>>>,
        }

        impl SerialBackend for ScriptedSerial {
            type Context = <MockSerialBackend as SerialBackend>::Context;

            fn create_context(&self, device: &DeviceInfo) -> Option<Self::Context> {
                self.inner.create_context(device)
            }

            fn destroy_context(&self, context: Self::Context) {
                self.inner.destroy_context(context);
            }

            fn open(&self, context: &mut Self::Context) -> Status {
                self.inner.open(context)
            }

            fn close(&self, context: &mut Self::Context) -> Status {
                self.inner.close(context)
            }

            fn read(&self, context: &mut Self::Context, data: &mut [u8]) -> Result<usize, Status> {
                self.inner.read(context, data)
            }

            fn write(&self, context: &mut Self::Context, data: &[u8]) -> Status {
                let status = self.inner.write(context, data);
                self.outcomes.lock().unwrap().pop_front().unwrap_or(status)
            }
        }

        let _backends = lock_backends();
        let serial = MockSerialBackend::new();
        let state = serial.state();
        let outcomes = Arc::new(Mutex::new(VecDeque::new()));
        let _registration = openterface_kvm_essential_core::register_backends(
            MockHidBackend::new(),
            ScriptedSerial {
                inner: serial,
                outcomes: Arc::clone(&outcomes),
            },
        )
        .expect("register scripted serial backend");
        let mut device = DeviceInfo::new();
        device
            .set_vendor_product(0x1A86, 0xFE0C)
            .set_serial_path("mock://serial")
            .set_profile_id("mock")
            .set_interface_flags(openterface_kvm_essential_core::interface::SERIAL)
            .set_default_baudrate(115200);
        let mut host = HostInput::detached(HostPlatform::MacOs);
        host.serial = Some(SerialSession::open(&device).expect("open mock serial"));
        let chord = KeyChord::parse("a").unwrap();

        for statuses in [
            [Status::Io, Status::Ok],
            [Status::Ok, Status::Io],
            [Status::Io, Status::Timeout],
        ] {
            let before_writes = state.lock().unwrap().writes.len();
            let before_sent = host.sent_packets();
            outcomes.lock().unwrap().extend(statuses);
            let packets = host.inject_key_chord(&chord).unwrap();
            assert_eq!(packets.len(), 2);
            assert!(outcomes.lock().unwrap().is_empty());
            assert_eq!(
                &state.lock().unwrap().writes[before_writes..],
                packets
                    .iter()
                    .map(|packet| packet.as_bytes().to_vec())
                    .collect::<Vec<_>>()
            );
            assert_eq!(
                host.sent_packets() - before_sent,
                statuses
                    .iter()
                    .filter(|status| **status == Status::Ok)
                    .count() as u64
            );
            let error = format!(
                "input send failed: {}",
                SerialError::from_status(Status::Io)
            );
            assert_eq!(host.snapshot().send_error.as_deref(), Some(error.as_str()));

            host.emit(Vec::new());
            assert_eq!(host.snapshot().send_error.as_deref(), Some(error.as_str()));
            let session = host.serial.take();
            host.emit(packets);
            assert_eq!(host.snapshot().send_error.as_deref(), Some(error.as_str()));
            host.serial = session;

            let releases = host.inject_release_all();
            assert_eq!(releases.len(), 2);
            assert_eq!(host.snapshot().send_error, None);
        }
    }

    #[test]
    fn routed_events_write_exact_packets_to_mock_serial() {
        use openterface_kvm_essential_core::mock::{MockHidBackend, MockSerialBackend};
        use openterface_kvm_essential_core::DeviceInfo;

        let _backends = lock_backends();
        let serial = MockSerialBackend::new();
        let state = serial.state();
        state.lock().unwrap().device_baudrate = Some(115200);
        let _registration =
            openterface_kvm_essential_core::register_backends(MockHidBackend::new(), serial)
                .expect("register mock backends");
        let mut device = DeviceInfo::new();
        device
            .set_vendor_product(0x1A86, 0xFE0C)
            .set_serial_path("mock://serial")
            .set_profile_id("mock")
            .set_interface_flags(openterface_kvm_essential_core::interface::SERIAL)
            .set_default_baudrate(115200);
        let session = SerialSession::open(&device).expect("open mock serial session");
        let start = state.lock().unwrap().written.len();
        assert!(start > 0, "session handshake should write before input");

        let mut host = HostInput::detached(HostPlatform::MacOs);
        host.serial = Some(session);
        let geometry = panel_geometry();
        let mut expected = Vec::new();
        let mut expected_packets = 0u64;

        // Key press/release bytes are written verbatim.
        let packets = frame(
            &mut host,
            &[
                key_event(egui::Key::A, Some(egui::Key::A), true),
                key_event(egui::Key::A, Some(egui::Key::A), false),
            ],
            Some(geometry),
        );
        assert_eq!(packets.len(), 2);
        for packet in &packets {
            expected.extend_from_slice(packet.as_bytes());
            expected_packets += 1;
        }

        // Capture switches modes; old-mode release packets are written.
        let packets = frame(
            &mut host,
            &[key_event(egui::Key::F9, Some(egui::Key::F9), true)],
            Some(geometry),
        );
        assert_eq!(packets.len(), 2);
        for packet in &packets {
            expected.extend_from_slice(packet.as_bytes());
            expected_packets += 1;
        }

        // Relative motion and button reports are written in relative format.
        let packets = frame(
            &mut host,
            &[
                egui::Event::MouseMoved(egui::vec2(30.0, -10.0)),
                egui::Event::PointerButton {
                    pos: egui::pos2(10.0, 10.0),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            Some(geometry),
        );
        assert!(!packets.is_empty());
        for packet in &packets {
            expected.extend_from_slice(packet.as_bytes());
            expected_packets += 1;
        }

        // Focus loss releases everything.
        let packets = host.handle_frame(
            &[],
            egui::Modifiers::NONE,
            false,
            false,
            Some(geometry),
            None,
        );
        assert_eq!(packets.len(), 2);
        for packet in &packets {
            expected.extend_from_slice(packet.as_bytes());
            expected_packets += 1;
        }

        host.shutdown();
        expected_packets += 2; // shutdown release_all
        assert_eq!(host.sent_packets(), expected_packets);
        let written = state.lock().unwrap().written.clone();
        let tail = &written[start..];
        assert!(tail.starts_with(&expected));
        // shutdown() aligns the router back to Absolute and sends a keyboard
        // release (14 bytes) plus an absolute mouse release (13 bytes).
        assert_eq!(tail.len(), expected.len() + 14 + 13);
        let frames = split_serial_frames(tail);
        assert_eq!(frames.len() as u64, expected_packets);
        for frame in &frames {
            openterface_kvm_essential_core::protocol::parse_ch9329_packet(frame)
                .unwrap_or_else(|error| panic!("invalid ch9329 frame: {error}"));
        }

        // Host Paste: "A中\n" queues A, Enter and skips the unsupported char.
        let session = SerialSession::open(&device).expect("reopen mock serial session");
        let mut paste_host = HostInput::detached(HostPlatform::MacOs);
        paste_host.serial = Some(session);
        let t0 = Instant::now();
        paste_host.start_paste("A中\n", t0).expect("start paste");
        let paste_start = state.lock().unwrap().written.len();
        let progress = paste_host.paste_progress().expect("paste active");
        assert_eq!(progress.total_chars, 2);
        assert_eq!(progress.skipped_chars, 1);

        assert!(paste_host.pump_paste(t0)); // press A (shift)
        assert_eq!(paste_host.paste_progress().unwrap().typed_chars, 0);
        assert!(!paste_host.pump_paste(t0 + Duration::from_millis(29)));
        assert!(paste_host.pump_paste(t0 + Duration::from_millis(30))); // release A
        assert_eq!(paste_host.paste_progress().unwrap().typed_chars, 1);
        assert!(paste_host.pump_paste(t0 + Duration::from_millis(60))); // press Enter
        assert!(paste_host.pump_paste(t0 + Duration::from_millis(90))); // release Enter
        assert!(paste_host.paste_progress().is_none());

        let written = state.lock().unwrap().written.clone();
        let paste_frames = split_serial_frames(&written[paste_start..]);
        assert_eq!(paste_frames.len(), 4);
        let parsed: Vec<_> = paste_frames
            .iter()
            .map(|frame| {
                openterface_kvm_essential_core::protocol::parse_ch9329_packet(frame)
                    .unwrap_or_else(|error| panic!("invalid paste frame: {error}"))
            })
            .collect();
        assert_eq!(parsed[0].header[3], 0x02);
        assert_eq!(parsed[0].data[0], 0x02); // LSHIFT
        assert_eq!(parsed[0].data[2], 0x04); // A
        assert_eq!(&parsed[1].data[..], &[0u8; 8]);
        assert_eq!(parsed[2].data[2], 0x28); // Enter
        assert_eq!(&parsed[3].data[..], &[0u8; 8]);

        // Keyboard layout switching: the switch writes a full release, '@'
        // maps to Key_Q + AltGr on the German target, and switching layouts
        // during Host Paste cancels the paste and releases everything.
        let session = SerialSession::open(&device).expect("reopen mock serial for layout");
        let mut layout_host = HostInput::detached(HostPlatform::MacOs);
        layout_host.serial = Some(session);
        let layout_start = state.lock().unwrap().written.len();
        assert_eq!(layout_host.keyboard_layout_id(), "qwerty_us");

        let packets = layout_host
            .set_keyboard_layout("qwertz_de")
            .expect("switch to German layout");
        assert_eq!(packets.len(), 2);
        assert_eq!(keyboard_bytes(&packets[0])[5], 0);
        assert_eq!(packets[1].kind(), "mouse_abs");
        assert_eq!(packets[1].as_bytes().len(), 13);
        assert_eq!(layout_host.keyboard_layout_id(), "qwertz_de");

        let packets = frame(
            &mut layout_host,
            &[
                egui::Event::Key {
                    key: egui::Key::Q,
                    physical_key: Some(egui::Key::Q),
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Text("@".to_string()),
            ],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(keyboard_bytes(&packets[0])[5], modifiers::RALT);
        assert_eq!(keyboard_bytes(&packets[0])[7], 0x14);
        let packets = frame(
            &mut layout_host,
            &[key_event(egui::Key::Q, Some(egui::Key::Q), false)],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        assert!(keyboard_bytes(&packets[0])[7..13]
            .iter()
            .all(|byte| *byte == 0));

        // Start a paste (its start emits a full release), then switch layout:
        // cancel_paste + set_layout must clear the job and write release packets.
        let t0 = Instant::now();
        layout_host
            .start_paste("abc", t0)
            .expect("start paste before layout switch");
        assert!(layout_host.paste_progress().is_some());
        let packets = layout_host
            .set_keyboard_layout("qwerty_us")
            .expect("switch back to US");
        assert!(layout_host.paste_progress().is_none());
        assert_eq!(packets.len(), 3); // cancel_paste + set_layout release_all
        assert_eq!(layout_host.keyboard_layout_id(), "qwerty_us");

        let written = state.lock().unwrap().written.clone();
        let layout_frames = split_serial_frames(&written[layout_start..]);
        let parsed: Vec<_> = layout_frames
            .iter()
            .map(|frame| {
                openterface_kvm_essential_core::protocol::parse_ch9329_packet(frame)
                    .unwrap_or_else(|error| panic!("invalid layout frame: {error}"))
            })
            .collect();
        assert_eq!(parsed.len(), 9);
        // switch to DE: keyboard all-release + absolute mouse release
        assert_eq!(&parsed[0].data[..], &[0u8; 8]);
        assert_eq!(parsed[1].data.len(), 7);
        // '@' press: RALT + Key_Q, then all-release on release
        assert_eq!(parsed[2].header[3], 0x02);
        assert_eq!(parsed[2].data[0], modifiers::RALT);
        assert_eq!(parsed[2].data[2], 0x14);
        assert_eq!(&parsed[3].data[..], &[0u8; 8]);
        // start_paste release (2 frames) + cancel_paste (1) + set_layout (2)
        for frame in &parsed[4..] {
            if frame.header[3] == 0x02 {
                assert_eq!(&frame.data[..], &[0u8; 8]);
            }
        }
        assert_eq!(parsed[6].header[3], 0x02);
        assert_eq!(parsed[7].header[3], 0x02);

        // Layout-aware Host Paste on the German target: "ä@中" types
        // Key_Adiaeresis (0x34), AltGr+Key_Q (RALT 0x40 / 0x14) and skips the
        // CJK character, with per-step press/hold/release/gap timing.
        let packets = layout_host
            .set_keyboard_layout("qwertz_de")
            .expect("switch back to German");
        assert_eq!(packets.len(), 2);
        let t0 = Instant::now();
        layout_host
            .start_paste("ä@中", t0)
            .expect("start layout paste");
        let paste_start = state.lock().unwrap().written.len();
        let progress = layout_host.paste_progress().expect("layout paste active");
        assert_eq!(progress.total_chars, 2);
        assert_eq!(progress.skipped_chars, 1);
        assert_eq!(progress.total_steps, 2);
        assert_eq!(progress.steps_sent, 0);
        assert_eq!(progress.typed_chars, 0);
        let log = layout_host.log_fields();
        assert!(log.contains("keyboard_layout=qwertz_de"));
        assert!(log.contains("input_pasting=true"));
        assert!(log.contains("input_paste_total=2"));
        assert!(log.contains("input_paste_skipped=1"));
        assert!(log.contains("input_paste_total_steps=2"));
        assert!(log.contains("input_paste_steps_sent=0"));

        // Host key events are gated while Host Paste owns the keyboard.
        let packets = frame(
            &mut layout_host,
            &[key_event(egui::Key::A, Some(egui::Key::A), true)],
            Some(geometry),
        );
        assert!(packets.is_empty());
        assert_eq!(layout_host.paste_progress().unwrap().total_steps, 2);

        assert!(layout_host.pump_paste(t0)); // press ä
        assert_eq!(layout_host.paste_progress().unwrap().typed_chars, 0);
        assert!(!layout_host.pump_paste(t0 + Duration::from_millis(29)));
        assert!(layout_host.pump_paste(t0 + Duration::from_millis(30))); // release ä
        let progress = layout_host.paste_progress().unwrap();
        assert_eq!(progress.typed_chars, 1);
        assert_eq!(progress.steps_sent, 1);
        assert!(layout_host
            .log_fields()
            .contains("input_paste_steps_sent=1"));
        assert!(!layout_host.pump_paste(t0 + Duration::from_millis(59)));
        assert!(layout_host.pump_paste(t0 + Duration::from_millis(60))); // press @
        assert!(layout_host.pump_paste(t0 + Duration::from_millis(90))); // release @
        assert!(layout_host.paste_progress().is_none());

        let written = state.lock().unwrap().written.clone();
        let paste_frames = split_serial_frames(&written[paste_start..]);
        assert_eq!(paste_frames.len(), 4);
        let parsed: Vec<_> = paste_frames
            .iter()
            .map(|frame| {
                openterface_kvm_essential_core::protocol::parse_ch9329_packet(frame)
                    .unwrap_or_else(|error| panic!("invalid paste frame: {error}"))
            })
            .collect();
        assert_eq!(parsed[0].header[3], 0x02);
        assert_eq!(parsed[0].data[0], 0);
        assert_eq!(parsed[0].data[2], 0x34); // ä
        assert_eq!(&parsed[1].data[..], &[0u8; 8]);
        assert_eq!(parsed[2].data[0], modifiers::RALT);
        assert_eq!(parsed[2].data[2], 0x14); // @
        assert_eq!(&parsed[3].data[..], &[0u8; 8]);

        // After paste ends, host modifier synchronization resumes: pressing
        // host Shift emits one LSHIFT report, and releasing clears it.
        let packets = layout_host.handle_frame(
            &[],
            egui::Modifiers {
                shift: true,
                ..Default::default()
            },
            true,
            false,
            Some(geometry),
            None,
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(keyboard_bytes(&packets[0])[5], modifiers::LSHIFT);
        let packets = frame(&mut layout_host, &[], Some(geometry));
        assert_eq!(packets.len(), 1);
        assert!(keyboard_bytes(&packets[0])[5..13].iter().all(|b| *b == 0));

        // Focus loss cancels an active paste and releases everything: the
        // cancel report (zero keyboard) plus release_all (keyboard + mouse).
        layout_host
            .start_paste("ä", t0)
            .expect("start paste before focus loss");
        assert!(layout_host.paste_progress().is_some());
        let packets = layout_host.focus_lost();
        assert!(layout_host.paste_progress().is_none());
        assert_eq!(packets.len(), 3);
        assert_eq!(keyboard_bytes(&packets[0])[5], 0);
        assert!(keyboard_bytes(&packets[0])[7..13].iter().all(|b| *b == 0));
        assert!(keyboard_bytes(&packets[1])[7..13].iter().all(|b| *b == 0));
        assert_eq!(packets[2].kind(), "mouse_abs");

        // Closing the serial link drops an active paste job.
        let session = SerialSession::open(&device).expect("reopen mock serial for close");
        layout_host.serial = Some(session);
        layout_host
            .start_paste("ä", t0)
            .expect("start paste before close");
        assert!(layout_host.paste_progress().is_some());
        layout_host.close_serial();
        assert!(layout_host.paste_progress().is_none());
    }

    fn split_serial_frames(bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut frames = Vec::new();
        let mut index = 0usize;
        while index < bytes.len() {
            assert_eq!(bytes[index], 0x57, "frame header at {index}");
            assert_eq!(bytes[index + 1], 0xAB, "frame header at {index}");
            let data_len = usize::from(bytes[index + 4]);
            let frame_len = 5 + data_len + 1;
            frames.push(bytes[index..index + frame_len].to_vec());
            index += frame_len;
        }
        frames
    }

    #[test]
    fn modifiers_sync_and_snapshot_fields() {
        let mut host = HostInput::detached(HostPlatform::MacOs);
        let packets = host.handle_frame(
            &[],
            egui::Modifiers {
                shift: true,
                ..Default::default()
            },
            true,
            false,
            None,
            None,
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(keyboard_bytes(&packets[0])[5], modifiers::LSHIFT);
        // Same modifiers next frame do not resend.
        let packets = host.handle_frame(
            &[],
            egui::Modifiers {
                shift: true,
                ..Default::default()
            },
            true,
            false,
            None,
            None,
        );
        assert!(packets.is_empty());

        let snapshot = host.snapshot();
        assert!(!snapshot.connected);
        assert!(!snapshot.capture.active);
        assert!(snapshot.relative_supported);
        assert_eq!(snapshot.stats.keyboard_packets, 1);
        assert_eq!(snapshot.sent_packets, 0);

        let log = host.log_fields();
        assert!(log.contains("input_connected=false"));
        assert!(log.contains("input_mode=absolute"));
        assert!(log.contains("input_focused=true"));
        assert!(log.contains("input_keyboard_packets=1"));
        assert!(host.summary().contains("connected=false"));
        assert!(host.summary().contains("focused=true"));
    }

    #[test]
    fn clipboard_shortcut_events_forward_physical_keys() {
        let mut host = HostInput::detached(HostPlatform::MacOs);
        let command = egui::Modifiers {
            command: true,
            mac_cmd: true,
            ..Default::default()
        };

        // Cmd/Ctrl+C arrives as Event::Copy without an Event::Key press.
        let packets = host.handle_frame(&[egui::Event::Copy], command, true, false, None, None);
        assert_eq!(packets.len(), 2);
        assert_eq!(keyboard_bytes(&packets[0])[5], modifiers::LGUI);
        assert_eq!(keyboard_bytes(&packets[1])[5], modifiers::LGUI);
        assert_eq!(keyboard_bytes(&packets[1])[7], 0x06); // HID usage for C
                                                          // The release still arrives as a normal key release and clears the key.
        let packets = host.handle_frame(
            &[key_event(egui::Key::C, Some(egui::Key::C), false)],
            command,
            true,
            false,
            None,
            None,
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(&keyboard_bytes(&packets[0])[7..13], &[0u8; 6]);

        for (event, release, usage) in [
            (egui::Event::Cut, egui::Key::X, 0x1B),
            (egui::Event::Paste("clip".to_string()), egui::Key::V, 0x19),
        ] {
            let packets =
                host.handle_frame(&[event], egui::Modifiers::NONE, true, false, None, None);
            // The first frame also clears the GUI modifier; the last packet is
            // always the shortcut key press.
            let press = packets.last().expect("shortcut key press packet");
            assert_eq!(keyboard_bytes(press)[5], 0);
            assert_eq!(keyboard_bytes(press)[7], usage);
            let packets = host.handle_frame(
                &[key_event(release, Some(release), false)],
                egui::Modifiers::NONE,
                true,
                false,
                None,
                None,
            );
            assert_eq!(packets.len(), 1);
            assert_eq!(&keyboard_bytes(&packets[0])[7..13], &[0u8; 6]);
        }
    }

    #[test]
    fn toolbar_toggle_suppresses_pointer_events_for_one_frame() {
        let mut host = HostInput::detached(HostPlatform::MacOs);
        let geometry = panel_geometry();

        // A toolbar click enables capture; F9 in the same frame models the
        // mode switch while the click/motion belonging to the UI must be
        // swallowed.
        host.suppress_next_pointer_frame();
        let packets = frame(
            &mut host,
            &[
                key_event(egui::Key::F9, Some(egui::Key::F9), true),
                egui::Event::PointerButton {
                    pos: egui::pos2(20.0, 20.0),
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::MouseMoved(egui::vec2(10.0, 0.0)),
            ],
            Some(geometry),
        );
        assert_eq!(host.router().mode(), MouseMode::Relative);
        // Only the old-mode release packets are emitted, never relative
        // motion or the stray click.
        assert_eq!(host.stats().mouse_relative_packets, 0);
        assert!(packets.iter().all(|packet| packet.kind() != "mouse_rel"));
        let log = host.log_fields();
        assert!(log.contains("input_motion_events=0"));
        assert!(log.contains("input_button_events=0"));

        // The very next frame forwards relative motion and buttons again.
        let packets = frame(
            &mut host,
            &[egui::Event::MouseMoved(egui::vec2(10.0, 0.0))],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].kind(), "mouse_rel");
        let packets = frame(
            &mut host,
            &[egui::Event::PointerButton {
                pos: egui::pos2(20.0, 20.0),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            }],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].kind(), "mouse_rel");
        let log = host.log_fields();
        assert!(log.contains("input_motion_events=1"));
        assert!(log.contains("input_button_events=1"));
    }

    #[test]
    fn log_fields_count_motion_and_button_events() {
        let mut host = HostInput::detached(HostPlatform::MacOs);
        let geometry = panel_geometry();
        frame(
            &mut host,
            &[key_event(egui::Key::F9, Some(egui::Key::F9), true)],
            Some(geometry),
        );
        frame(
            &mut host,
            &[
                egui::Event::MouseMoved(egui::vec2(5.0, 2.0)),
                egui::Event::PointerButton {
                    pos: egui::pos2(30.0, 30.0),
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos: egui::pos2(30.0, 30.0),
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            Some(geometry),
        );
        let log = host.log_fields();
        assert!(log.contains("input_motion_events=1"));
        assert!(log.contains("input_button_events=2"));
    }

    #[test]
    fn custom_layout_directory_overrides_builtin_and_routes_events() {
        let dir = std::env::temp_dir().join(format!(
            "openterface-custom-layouts-{}-override",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let keyboards = dir.join("keyboards");
        std::fs::create_dir_all(&keyboards).expect("create keyboards dir");
        // Same file stem as the built-in default layout overrides it; invalid
        // files are reported but do not prevent loading the rest.
        std::fs::write(
            keyboards.join("qwerty_us.json"),
            r#"{
                "name": "Custom US",
                "key_map": { "Key_A": "0x05" },
                "char_mapping": { "a": "Key_A" },
                "need_shift_keys": [],
                "need_altgr_keys": []
            }"#,
        )
        .expect("write custom layout");
        std::fs::write(keyboards.join("broken.json"), "not json").expect("write broken layout");

        let mut host = HostInput::detached(HostPlatform::MacOs);
        assert_eq!(host.keyboard_layout().name, "US QWERTY");
        assert_eq!(host.layout_catalog().len(), 14);

        let report = host.load_custom_layouts(&keyboards);
        assert_eq!(report.loaded_ids, vec!["qwerty_us".to_string()]);
        assert_eq!(report.errors.len(), 1);
        assert_eq!(host.keyboard_layout_id(), "qwerty_us");
        assert_eq!(host.keyboard_layout().name, "US QWERTY");

        // Re-applying the active id picks up the user override and emits a
        // full release first (keyboard + mouse).
        let packets = host
            .set_keyboard_layout("qwerty_us")
            .expect("apply custom override");
        assert_eq!(packets.len(), 2);
        assert_eq!(keyboard_bytes(&packets[0])[5], 0);
        assert!(keyboard_bytes(&packets[0])[7..13].iter().all(|b| *b == 0));
        assert_eq!(packets[1].kind(), "mouse_abs");
        assert_eq!(host.keyboard_layout().name, "Custom US");

        // 'a' now maps through the custom key_map to usage 0x05 (Key_B).
        let packets = frame(
            &mut host,
            &[
                key_event(egui::Key::A, Some(egui::Key::A), true),
                egui::Event::Text("a".to_string()),
            ],
            None,
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(keyboard_bytes(&packets[0])[5], 0);
        assert_eq!(keyboard_bytes(&packets[0])[7], 0x05);
        let packets = frame(
            &mut host,
            &[key_event(egui::Key::A, Some(egui::Key::A), false)],
            None,
        );
        assert_eq!(packets.len(), 1);
        assert!(keyboard_bytes(&packets[0])[7..13].iter().all(|b| *b == 0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reset_serial_recovers_wedged_ch9329() {
        use openterface_kvm_essential_core::mock::{MockHidBackend, MockSerialBackend};
        use openterface_kvm_essential_core::DeviceInfo;

        let _backends = lock_backends();
        let serial = MockSerialBackend::new();
        let state = serial.state();
        {
            let mut state = state.lock().unwrap();
            state.device_baudrate = Some(115200);
            state.target_connected = true;
        }
        let _registration =
            openterface_kvm_essential_core::register_backends(MockHidBackend::new(), serial)
                .expect("register mock backends");
        let mut device = DeviceInfo::new();
        device
            .set_vendor_product(0x1A86, 0x7523)
            .set_serial_path("mock://serial")
            .set_profile_id("mock")
            .set_interface_flags(openterface_kvm_essential_core::interface::SERIAL)
            .set_default_baudrate(115200);

        let mut host = HostInput::detached(HostPlatform::MacOs);
        assert_eq!(
            host.reset_serial(),
            Err("serial session is not open".to_string())
        );

        let session = SerialSession::open(&device).expect("open mock ch9329 session");
        host.serial = Some(session);
        {
            let mut state = state.lock().unwrap();
            state.pending_response.clear();
            state.unresponsive = true;
        }
        let writes_before = state.lock().unwrap().writes.len();
        let bytes_before = state.lock().unwrap().written.len();

        host.reset_serial().expect("reset recovers wedged ch9329");
        assert!(host.connected());
        {
            let state = state.lock().unwrap();
            assert!(!state.unresponsive, "CMD_RESET un-wedges the chip");
            assert!(state.writes[writes_before..]
                .iter()
                .any(|write| write == &openterface_kvm_essential_kvm::serial::CMD_RESET.to_vec()));
        }
        // Reset resynchronizes target input with a full release.
        let written = state.lock().unwrap().written.clone();
        let frames = split_serial_frames(&written[bytes_before..]);
        assert!(frames
            .iter()
            .any(|frame| frame.len() >= 4 && frame[3] == 0x0F));
        assert!(
            frames.iter().any(|frame| frame[3] == 0x02),
            "keyboard release"
        );
        assert!(host.reset_serial().is_ok(), "link stays usable after reset");
    }

    #[test]
    fn reset_serial_reopens_port_when_chip_ignores_commands() {
        use openterface_kvm_essential_core::mock::{MockHidBackend, MockSerialBackend};
        use openterface_kvm_essential_core::DeviceInfo;

        let _backends = lock_backends();
        let serial = MockSerialBackend::new();
        let state = serial.state();
        {
            let mut state = state.lock().unwrap();
            state.device_baudrate = Some(115200);
            state.target_connected = true;
        }
        let _registration =
            openterface_kvm_essential_core::register_backends(MockHidBackend::new(), serial)
                .expect("register mock backends");
        let mut device = DeviceInfo::new();
        device
            .set_vendor_product(0x1A86, 0x7523)
            .set_serial_path("mock://serial")
            .set_profile_id("mock")
            .set_interface_flags(openterface_kvm_essential_core::interface::SERIAL)
            .set_default_baudrate(115200);

        let session = SerialSession::open(&device).expect("open mock ch9329 session");
        let mut host = HostInput::detached(HostPlatform::MacOs);
        host.serial = Some(session);
        {
            let mut state = state.lock().unwrap();
            state.pending_response.clear();
            state.requires_reopen = true;
        }

        host.reset_serial()
            .expect("port reopen recovers an unresponsive endpoint");
        assert!(host.connected());
        {
            let state = state.lock().unwrap();
            assert!(!state.requires_reopen);
            assert!(state.opened);
        }
        assert!(
            host.reset_serial().is_ok(),
            "link stays usable after reopen"
        );
    }

    #[test]
    fn reset_serial_rejects_ch32v208() {
        use openterface_kvm_essential_core::mock::{MockHidBackend, MockSerialBackend};
        use openterface_kvm_essential_core::DeviceInfo;

        let _backends = lock_backends();
        let serial = MockSerialBackend::new();
        let state = serial.state();
        state.lock().unwrap().device_baudrate = Some(115200);
        let _registration =
            openterface_kvm_essential_core::register_backends(MockHidBackend::new(), serial)
                .expect("register mock backends");
        let mut device = DeviceInfo::new();
        device
            .set_vendor_product(0x1A86, 0xFE0C)
            .set_serial_path("mock://serial")
            .set_profile_id("mock")
            .set_interface_flags(openterface_kvm_essential_core::interface::SERIAL)
            .set_default_baudrate(9600);

        let session = SerialSession::open(&device).expect("open mock ch32v208 session");
        let mut host = HostInput::detached(HostPlatform::MacOs);
        host.serial = Some(session);
        assert_eq!(
            host.reset_serial(),
            Err("serial reset is only supported on CH9329".to_string())
        );
    }

    #[test]
    fn injected_chord_writes_golden_packets_to_mock_serial() {
        use openterface_kvm_essential_core::input::{build_keyboard, keyboard_flags};
        use openterface_kvm_essential_core::mock::{MockHidBackend, MockSerialBackend};
        use openterface_kvm_essential_core::DeviceInfo;

        let _backends = lock_backends();
        let serial = MockSerialBackend::new();
        let state = serial.state();
        state.lock().unwrap().device_baudrate = Some(115200);
        let _registration =
            openterface_kvm_essential_core::register_backends(MockHidBackend::new(), serial)
                .expect("register mock backends");
        let mut device = DeviceInfo::new();
        device
            .set_vendor_product(0x1A86, 0xFE0C)
            .set_serial_path("mock://serial")
            .set_profile_id("mock")
            .set_interface_flags(openterface_kvm_essential_core::interface::SERIAL)
            .set_default_baudrate(115200);
        let session = SerialSession::open(&device).expect("open mock serial session");
        let start = state.lock().unwrap().written.len();
        let mut host = HostInput::detached(HostPlatform::MacOs);
        host.serial = Some(session);

        let chord = KeyChord::parse("ctrl+c").unwrap();
        let packets = host.inject_key_chord(&chord).expect("ctrl+c injected");
        let expected = [
            build_keyboard(modifiers::LCTRL, &[], keyboard_flags::NONE).unwrap(),
            build_keyboard(modifiers::LCTRL, &[0x06], keyboard_flags::NONE).unwrap(),
            build_keyboard(modifiers::LCTRL, &[], keyboard_flags::NONE).unwrap(),
            build_keyboard(0, &[], keyboard_flags::NONE).unwrap(),
        ];
        assert_eq!(packets.len(), 4);
        let mut expected_bytes = Vec::new();
        for (packet, expected) in packets.iter().zip(&expected) {
            assert_eq!(packet.as_bytes(), expected.as_slice());
            expected_bytes.extend_from_slice(expected);
        }

        let alt_f4 = KeyChord::parse("alt+F4").unwrap();
        let f4_packets = host.inject_key_chord(&alt_f4).expect("alt+F4 injected");
        assert_eq!(f4_packets.len(), 4);
        assert_eq!(
            f4_packets[1].as_bytes(),
            build_keyboard(modifiers::LALT, &[0x3D], keyboard_flags::NONE)
                .unwrap()
                .as_slice()
        );
        assert_eq!(
            f4_packets[3].as_bytes(),
            build_keyboard(0, &[], keyboard_flags::NONE)
                .unwrap()
                .as_slice()
        );

        // The chord packets were written verbatim to the mock serial link.
        let written = state.lock().unwrap().written.clone();
        let tail = &written[start..];
        assert!(tail.starts_with(&expected_bytes));
        // Disconnect releases every held key/button through the same path.
        host.shutdown();
        assert_eq!(host.sent_packets(), 8 + 2);
    }

    #[test]
    fn injected_key_down_auto_releases_and_release_all_cancels_text() {
        let mut host = HostInput::detached(HostPlatform::MacOs);
        let t0 = Instant::now();
        let shift = openterface_kvm_essential_input::parse_key_name("shift").unwrap();
        let packets = host.inject_key_down(shift, t0).expect("shift down");
        assert_eq!(packets.len(), 1);
        assert_eq!(keyboard_bytes(&packets[0])[5], modifiers::LSHIFT);

        // Before the 5 s deadline nothing is released.
        assert!(!host.pump_injection(t0 + Duration::from_millis(4_999)));
        // At the deadline the held key is auto-released.
        assert!(host.pump_injection(t0 + Duration::from_millis(5_000)));
        assert_eq!(host.router().keyboard().modifiers(), 0);
        assert!(host.router().keyboard().pressed_keys().is_empty());

        // Explicit down/up and duplicate down refresh the hold deadline.
        let key_a = openterface_kvm_essential_input::parse_key_name("a").unwrap();
        let _ = host.inject_key_down(key_a, t0).unwrap();
        let _ = host
            .inject_key_down(key_a, t0 + Duration::from_secs(1))
            .unwrap();
        assert!(!host.pump_injection(t0 + Duration::from_secs(5)));
        let up = host.inject_key_up(key_a).expect("key up");
        assert_eq!(up.len(), 1);
        assert!(host.router().keyboard().pressed_keys().is_empty());

        // Text injection is cancelled by release_all and releases modifiers.
        let started = host
            .inject_type_text("abc", t0)
            .expect("text injection queued");
        assert_eq!(started.total_chars, 3);
        assert!(host.paste_progress().is_some());
        let _ = host.inject_key_down(shift, t0).unwrap();
        let released = host.inject_release_all();
        assert!(host.paste_progress().is_none());
        assert_eq!(host.router().keyboard().modifiers(), 0);
        assert!(released.iter().any(|packet| packet.kind() == "keyboard"));
        // The last release packet is a full zero keyboard report.
        let last_keyboard = released
            .iter()
            .rev()
            .find(|packet| packet.kind() == "keyboard")
            .expect("keyboard release packet");
        assert_eq!(&keyboard_bytes(last_keyboard)[5..13], &[0u8; 8]);
    }

    #[test]
    fn injected_text_uses_target_layout_and_reports_skipped_chars() {
        let mut host = HostInput::detached(HostPlatform::MacOs);
        let t0 = Instant::now();
        host.set_keyboard_layout("qwertz_de")
            .expect("german layout");

        let started = host
            .inject_type_text("@ä中", t0)
            .expect("german text queued");
        assert_eq!(started.total_chars, 2, "@ and ä are typeable");
        assert_eq!(started.skipped_chars, 1);
        assert_eq!(started.unsupported, vec!['中']);
        assert_eq!(host.paste_progress().map(|p| p.total_chars), Some(2));

        // Drive the job to completion with pump_injection.
        let mut now = t0;
        let mut guard = 0;
        while host.paste_progress().is_some() && guard < 200 {
            guard += 1;
            host.pump_injection(now);
            now += Duration::from_millis(15);
        }
        assert!(host.paste_progress().is_none(), "job should finish");

        // Text with no typeable characters is rejected with a clear error.
        let error = host.inject_type_text("中", t0).unwrap_err();
        assert!(error.contains("no typeable characters"), "{error}");
        assert!(error.contains("qwertz_de"), "{error}");
        assert!(host.inject_type_text("", t0).is_err());
        let too_long = "a".repeat(openterface_kvm_essential_input::MAX_TEXT_CHARS + 1);
        assert!(host
            .inject_type_text(&too_long, t0)
            .unwrap_err()
            .contains("exceeds"));

        // Switching layouts cancels any in-flight text job.
        assert!(host.inject_type_text("hello", t0).is_ok());
        host.set_keyboard_layout("qwerty_us").expect("us layout");
        assert!(host.paste_progress().is_none());
    }

    #[test]
    fn injected_mouse_move_click_scroll_and_drag_emit_absolute_packets() {
        let mut host = HostInput::detached(HostPlatform::MacOs);
        let moved = host.inject_mouse_move_absolute(1024, 2048).unwrap();
        assert_eq!(moved.len(), 1);
        match &moved[0] {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(bytes[6], 0);
                assert_eq!(u16::from_le_bytes([bytes[7], bytes[8]]), 1024);
                assert_eq!(u16::from_le_bytes([bytes[9], bytes[10]]), 2048);
            }
            other => panic!("expected abs packet, got {}", other.kind()),
        }
        let click = host
            .inject_mouse_button(openterface_kvm_essential_input::MouseButton::Left, true)
            .unwrap();
        match &click[0] {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(
                    bytes[6],
                    openterface_kvm_essential_input::MouseButton::Left.bit()
                )
            }
            other => panic!("expected abs packet, got {}", other.kind()),
        }
        let _ = host
            .inject_mouse_button(openterface_kvm_essential_input::MouseButton::Left, false)
            .unwrap();
        let scroll = host.inject_mouse_scroll(3).unwrap();
        assert_eq!(scroll.len(), 1);
        match &scroll[0] {
            InputPacket::MouseAbsolute(bytes) => assert_eq!(bytes[11] as i8, 3),
            other => panic!("expected abs packet, got {}", other.kind()),
        }

        let drag = host
            .inject_mouse_drag(
                (0, 0),
                (200, 100),
                openterface_kvm_essential_input::MouseButton::Left,
                2,
            )
            .unwrap();
        // move to from, press, 2 interpolated moves, release == 5 packets.
        assert_eq!(drag.len(), 5);
        let decode = |packet: &InputPacket| match packet {
            InputPacket::MouseAbsolute(bytes) => (
                bytes[6],
                u16::from_le_bytes([bytes[7], bytes[8]]),
                u16::from_le_bytes([bytes[9], bytes[10]]),
            ),
            other => panic!("expected abs packet, got {}", other.kind()),
        };
        let left = openterface_kvm_essential_input::MouseButton::Left.bit();
        assert_eq!(decode(&drag[0]), (0, 0, 0));
        assert_eq!(decode(&drag[1]), (left, 0, 0));
        assert_eq!(decode(&drag[2]), (left, 100, 50));
        assert_eq!(decode(&drag[3]), (left, 200, 100));
        assert_eq!(decode(&drag[4]), (0, 200, 100));

        // Relative motion only emits in relative (captured) mode.
        assert!(host.inject_mouse_move_relative(50, -20).unwrap().is_empty());
        let _ = host.set_capture(true);
        let _ = host.set_relative(true);
        let rel = host.inject_mouse_move_relative(50, -20).unwrap();
        assert!(!rel.is_empty());
        assert!(rel.iter().all(|packet| packet.kind() == "mouse_rel"));
        assert!(host
            .inject_mouse_drag(
                (0, 0),
                (10, 10),
                openterface_kvm_essential_input::MouseButton::Left,
                2
            )
            .unwrap_err()
            .contains("requires absolute"));
    }

    #[test]
    fn mouse_button_mapping_includes_side_buttons() {
        assert_eq!(
            mouse_button_from_egui(egui::PointerButton::Primary),
            Some(MouseButton::Left)
        );
        assert_eq!(
            mouse_button_from_egui(egui::PointerButton::Secondary),
            Some(MouseButton::Right)
        );
        assert_eq!(
            mouse_button_from_egui(egui::PointerButton::Middle),
            Some(MouseButton::Middle)
        );
        assert_eq!(
            mouse_button_from_egui(egui::PointerButton::Extra1),
            Some(MouseButton::Back)
        );
        assert_eq!(
            mouse_button_from_egui(egui::PointerButton::Extra2),
            Some(MouseButton::Forward)
        );
        assert!(MouseButton::Back.requires_mouse_extension());
        assert!(MouseButton::Forward.requires_mouse_extension());
        assert!(!MouseButton::Left.requires_mouse_extension());
        assert!(!MouseButton::Middle.requires_mouse_extension());
    }

    #[test]
    fn wheel_accumulator_maps_horizontal_delta_to_ac_pan_lines() {
        let mut wheel = WheelAccumulator::new();
        // egui positive x moves content right (= pan left), while AC Pan
        // positive `hpan` pans right, so the sign is flipped.
        assert_eq!(
            wheel.pan_lines(egui::MouseWheelUnit::Line, egui::vec2(2.0, 0.0)),
            -2
        );
        assert_eq!(
            wheel.pan_lines(egui::MouseWheelUnit::Line, egui::vec2(-1.0, 0.0)),
            1
        );
        assert_eq!(
            wheel.pan_lines(egui::MouseWheelUnit::Page, egui::vec2(1.0, 0.0)),
            -PAGE_WHEEL_LINES
        );

        // Precise trackpad points accumulate on the horizontal axis
        // independently of the vertical wheel accumulator.
        assert_eq!(
            wheel.pan_lines(egui::MouseWheelUnit::Point, egui::vec2(20.0, 0.0)),
            0
        );
        assert!((wheel.pending_pan_points() - 20.0).abs() < 1e-4);
        assert_eq!(
            wheel.lines(egui::MouseWheelUnit::Point, egui::vec2(0.0, 20.0)),
            0
        );
        assert!((wheel.pending_points() - 20.0).abs() < 1e-4);
        assert_eq!(
            wheel.pan_lines(egui::MouseWheelUnit::Point, egui::vec2(20.0, 0.0)),
            -1
        );
        assert_eq!(wheel.pending_pan_points(), 0.0);
        assert!((wheel.pending_points() - 20.0).abs() < 1e-4);

        // Negative pan points leave a fractional remainder and flip sign.
        assert_eq!(
            wheel.pan_lines(egui::MouseWheelUnit::Point, egui::vec2(-50.0, 0.0)),
            1
        );
        assert!((wheel.pending_pan_points() + 10.0).abs() < 1e-4);

        // Non-finite horizontal deltas are ignored without corrupting state.
        assert_eq!(
            wheel.pan_lines(egui::MouseWheelUnit::Point, egui::vec2(f32::NAN, 0.0)),
            0
        );
        assert_eq!(
            wheel.pan_lines(egui::MouseWheelUnit::Point, egui::vec2(f32::INFINITY, 0.0)),
            0
        );
        assert!((wheel.pending_pan_points() + 10.0).abs() < 1e-4);
        assert_eq!(
            wheel.lines(egui::MouseWheelUnit::Line, egui::vec2(5.0, 1.0)),
            1
        );

        wheel.reset();
        assert_eq!(wheel.pending_pan_points(), 0.0);
        assert_eq!(wheel.pending_points(), 0.0);
        // Reset clears decimals so the next line starts from zero.
        assert_eq!(
            wheel.pan_lines(egui::MouseWheelUnit::Point, egui::vec2(20.0, 0.0)),
            0
        );
    }

    #[test]
    fn ui_captures_side_buttons_and_pan_only_with_firmware_extension() {
        let mut host = HostInput::detached(HostPlatform::MacOs);
        let geometry = panel_geometry();
        assert!(!host.mouse_extension_supported());

        let pointer = egui::pos2(600.0, 400.0);
        frame(
            &mut host,
            &[egui::Event::PointerMoved(pointer)],
            Some(geometry),
        );

        // Legacy firmware / stock CH9329: Back/Forward and horizontal pan are
        // ignored and vertical wheel keeps the legacy mode byte.
        let packets = frame(
            &mut host,
            &[pointer_button_event(
                egui::PointerButton::Extra1,
                pointer,
                true,
            )],
            Some(geometry),
        );
        assert!(packets.is_empty());
        assert!(!host.router().mouse().is_button_down(MouseButton::Back));
        let packets = frame(
            &mut host,
            &[wheel_pan_event(egui::MouseWheelUnit::Line, -2.0, 0.0)],
            Some(geometry),
        );
        assert!(packets.is_empty());
        let packets = frame(
            &mut host,
            &[wheel_event(egui::MouseWheelUnit::Line, 2.0)],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        match &packets[0] {
            InputPacket::MouseAbsolute(bytes) => {
                assert_eq!(bytes[5], 0x02);
                assert_eq!(bytes[6], 0);
                assert_eq!(bytes[11] as i8, 2);
            }
            other => panic!("expected legacy absolute packet, got {}", other.kind()),
        }

        // Advertised extension: side buttons use bits 3/4 and data[0] is hpan.
        host.router.set_mouse_extension(true);
        assert!(host.mouse_extension_supported());
        let packets = frame(
            &mut host,
            &[
                pointer_button_event(egui::PointerButton::Extra1, pointer, true),
                pointer_button_event(egui::PointerButton::Extra2, pointer, true),
                pointer_button_event(egui::PointerButton::Extra1, pointer, false),
                pointer_button_event(egui::PointerButton::Extra2, pointer, false),
            ],
            Some(geometry),
        );
        assert_eq!(packets.len(), 4);
        let back_press = abs_mouse(&packets[0]);
        let back_forward = abs_mouse(&packets[1]);
        let forward_only = abs_mouse(&packets[2]);
        let released = abs_mouse(&packets[3]);
        assert_eq!((back_press[5], back_press[6]), (0, MouseButton::Back.bit()));
        assert_eq!(
            (back_forward[5], back_forward[6]),
            (0, MouseButton::Back.bit() | MouseButton::Forward.bit())
        );
        assert_eq!(
            (forward_only[5], forward_only[6]),
            (0, MouseButton::Forward.bit())
        );
        assert_eq!((released[5], released[6]), (0, 0));

        // Combined horizontal + vertical scroll shares one report; the
        // horizontal sign is flipped and large pan splits into ±127 chunks.
        let packets = frame(
            &mut host,
            &[wheel_pan_event(egui::MouseWheelUnit::Line, -2.0, 2.0)],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        let scroll = abs_mouse(&packets[0]);
        assert_eq!(scroll[5] as i8, 2);
        assert_eq!(scroll[11] as i8, 2);

        let packets = frame(
            &mut host,
            &[wheel_pan_event(egui::MouseWheelUnit::Line, -300.0, 0.0)],
            Some(geometry),
        );
        assert_eq!(packets.len(), 3);
        let hpans = packets
            .iter()
            .map(|packet| abs_mouse(packet)[5] as i8)
            .collect::<Vec<_>>();
        let wheels = packets
            .iter()
            .map(|packet| abs_mouse(packet)[11] as i8)
            .collect::<Vec<_>>();
        assert_eq!(hpans, vec![127, 127, 46]);
        assert_eq!(wheels, vec![0, 0, 0]);

        // Relative capture mode: extended relative frames carry hpan and
        // side button bits; horizontal point deltas accumulate across frames.
        let packets = frame(
            &mut host,
            &[key_event(egui::Key::F9, Some(egui::Key::F9), true)],
            Some(geometry),
        );
        assert!(!packets.is_empty());
        assert_eq!(host.router().mode(), MouseMode::Relative);

        let packets = frame(
            &mut host,
            &[pointer_button_event(
                egui::PointerButton::Extra2,
                egui::pos2(10.0, 10.0),
                true,
            )],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        let rel_press = rel_mouse(&packets[0]);
        assert_eq!(
            (rel_press[5], rel_press[6]),
            (0, MouseButton::Forward.bit())
        );

        let packets = frame(
            &mut host,
            &[wheel_pan_event(egui::MouseWheelUnit::Line, 1.0, 0.0)],
            None,
        );
        assert_eq!(packets.len(), 1);
        let rel_pan = rel_mouse(&packets[0]);
        assert_eq!(rel_pan[5] as i8, -1);
        assert_eq!(rel_pan[6], MouseButton::Forward.bit());
        assert_eq!(rel_pan[9] as i8, 0);

        let packets = frame(
            &mut host,
            &[pointer_button_event(
                egui::PointerButton::Extra2,
                egui::pos2(10.0, 10.0),
                false,
            )],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(rel_mouse(&packets[0])[6], 0);

        // Trackpad horizontal points: 20 + 20 points emit one relative pan
        // report in the opposite direction of the delta.
        assert!(frame(
            &mut host,
            &[wheel_pan_event(egui::MouseWheelUnit::Point, 20.0, 0.0)],
            None
        )
        .is_empty());
        let packets = frame(
            &mut host,
            &[wheel_pan_event(egui::MouseWheelUnit::Point, 20.0, 0.0)],
            None,
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(rel_mouse(&packets[0])[5] as i8, -1);

        // Disabling the capability while a side button is held releases it,
        // and subsequent side-button events are ignored.
        let packets = frame(
            &mut host,
            &[pointer_button_event(
                egui::PointerButton::Extra1,
                egui::pos2(10.0, 10.0),
                true,
            )],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        host.router.set_mouse_extension(false);
        assert!(!host.mouse_extension_supported());
        assert_eq!(
            host.router().mouse().buttons()
                & (MouseButton::Back.bit() | MouseButton::Forward.bit()),
            0
        );
        assert!(frame(
            &mut host,
            &[pointer_button_event(
                egui::PointerButton::Extra1,
                egui::pos2(10.0, 10.0),
                false,
            )],
            Some(geometry)
        )
        .is_empty());
    }

    #[test]
    fn serial_firmware_capability_controls_ui_mouse_extension_frames() {
        use openterface_kvm_essential_core::mock::{MockHidBackend, MockSerialBackend};
        use openterface_kvm_essential_core::DeviceInfo;

        let _backends = lock_backends();
        let serial = MockSerialBackend::new();
        let state = serial.state();
        {
            let mut guard = state.lock().unwrap();
            guard.device_baudrate = Some(115200);
            guard.firmware_version = 0x06;
            guard.capabilities = 0x01;
        }
        let _registration =
            openterface_kvm_essential_core::register_backends(MockHidBackend::new(), serial)
                .expect("register mock backends");
        let mut device = DeviceInfo::new();
        device
            .set_vendor_product(0x1A86, 0xFE0C)
            .set_serial_path("mock://serial")
            .set_profile_id("mock")
            .set_interface_flags(openterface_kvm_essential_core::interface::SERIAL)
            .set_default_baudrate(115200);

        // New firmware: GET_INFO advertises CAP_MOUSE_EXT.
        let session = SerialSession::open(&device).expect("open extended mock session");
        let info = session.info().expect("GET_INFO parsed on open");
        assert_eq!(info.firmware_version, 0x06);
        assert_eq!(info.capabilities, 0x01);
        assert!(info.has_mouse_ext());

        let geometry = panel_geometry();
        let mut host = HostInput::detached(HostPlatform::MacOs);
        host.attach_serial(session);
        assert!(host.mouse_extension_supported());
        assert!(host.summary().contains("mouse_ext=true"));
        assert!(host.log_fields().contains("input_mouse_ext=true"));
        let sent_before = host.sent_packets();
        let start = state.lock().unwrap().written.len();

        let mut expected = Vec::new();
        let mut expected_packets = 0u64;
        let record =
            |packets: Vec<InputPacket>, expected: &mut Vec<u8>, expected_packets: &mut u64| {
                for packet in &packets {
                    expected.extend_from_slice(packet.as_bytes());
                    *expected_packets += 1;
                }
            };

        let pointer = egui::pos2(600.0, 400.0);
        let packets = frame(
            &mut host,
            &[egui::Event::PointerMoved(pointer)],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(abs_mouse(&packets[0])[5], 0);
        record(packets, &mut expected, &mut expected_packets);

        let packets = frame(
            &mut host,
            &[
                pointer_button_event(egui::PointerButton::Extra1, pointer, true),
                pointer_button_event(egui::PointerButton::Extra1, pointer, false),
            ],
            Some(geometry),
        );
        assert_eq!(packets.len(), 2);
        assert_eq!(abs_mouse(&packets[0])[6], MouseButton::Back.bit());
        assert_eq!(abs_mouse(&packets[1])[6], 0);
        record(packets, &mut expected, &mut expected_packets);

        let packets = frame(
            &mut host,
            &[wheel_pan_event(egui::MouseWheelUnit::Line, -2.0, 0.0)],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(abs_mouse(&packets[0])[5] as i8, 2);
        record(packets, &mut expected, &mut expected_packets);

        // F9 switches to relative mode and releases in the old mode.
        let packets = frame(
            &mut host,
            &[key_event(egui::Key::F9, Some(egui::Key::F9), true)],
            Some(geometry),
        );
        assert_eq!(packets.len(), 2);
        assert_eq!(host.router().mode(), MouseMode::Relative);
        record(packets, &mut expected, &mut expected_packets);

        let packets = frame(
            &mut host,
            &[pointer_button_event(
                egui::PointerButton::Extra2,
                egui::pos2(10.0, 10.0),
                true,
            )],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(rel_mouse(&packets[0])[6], MouseButton::Forward.bit());
        record(packets, &mut expected, &mut expected_packets);

        let packets = frame(
            &mut host,
            &[wheel_pan_event(egui::MouseWheelUnit::Line, 1.0, 0.0)],
            None,
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(rel_mouse(&packets[0])[5] as i8, -1);
        assert_eq!(rel_mouse(&packets[0])[6], MouseButton::Forward.bit());
        record(packets, &mut expected, &mut expected_packets);

        let packets = frame(
            &mut host,
            &[pointer_button_event(
                egui::PointerButton::Extra2,
                egui::pos2(10.0, 10.0),
                false,
            )],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(rel_mouse(&packets[0])[6], 0);
        record(packets, &mut expected, &mut expected_packets);

        let written = state.lock().unwrap().written.clone();
        let tail = &written[start..];
        assert!(tail.starts_with(&expected));
        assert_eq!(tail.len(), expected.len());
        assert_eq!(host.sent_packets(), sent_before + expected_packets);
        let frames = split_serial_frames(tail);
        assert_eq!(frames.len() as u64, expected_packets);
        let parsed: Vec<_> = frames
            .iter()
            .map(|frame| {
                openterface_kvm_essential_core::protocol::parse_ch9329_packet(frame)
                    .unwrap_or_else(|error| panic!("invalid ch9329 frame: {error}"))
            })
            .collect();
        // Frame 0: absolute move with hpan=0 and buttons=0.
        assert_eq!(parsed[0].header[3], 0x04);
        assert_eq!(&parsed[0].data[..], &[0, 0, 0x00, 0x08, 0x00, 0x08, 0]);
        // Frame 1/2: Back press/release carry bit 3.
        assert_eq!(parsed[1].header[3], 0x04);
        assert_eq!(parsed[1].data[0], 0);
        assert_eq!(parsed[1].data[1], MouseButton::Back.bit());
        assert_eq!(parsed[2].data[1], 0);
        // Frame 3: horizontal pan in data[0].
        assert_eq!(parsed[3].header[3], 0x04);
        assert_eq!(parsed[3].data[0] as i8, 2);
        assert_eq!(parsed[3].data[1], 0);
        assert_eq!(parsed[3].data[6] as i8, 0);
        // Frames 4/5: keyboard + mouse releases on mode switch.
        assert_eq!(parsed[4].data.len(), 8);
        assert_eq!(parsed[5].data[0], 0);
        assert_eq!(parsed[5].data[1], 0);
        // Frame 6: relative Forward press.
        assert_eq!(parsed[6].header[3], 0x05);
        assert_eq!(parsed[6].data[0], 0);
        assert_eq!(parsed[6].data[1], MouseButton::Forward.bit());
        // Frame 7: relative horizontal pan flush.
        assert_eq!(parsed[7].header[3], 0x05);
        assert_eq!(parsed[7].data[0] as i8, -1);
        assert_eq!(parsed[7].data[1], MouseButton::Forward.bit());
        assert_eq!(parsed[7].data[4] as i8, 0);
        // Frame 8: relative Forward release.
        assert_eq!(parsed[8].header[3], 0x05);
        assert_eq!(parsed[8].data[0], 0);
        assert_eq!(parsed[8].data[1], 0);

        // Closing the link clears the capability flag.
        host.close_serial();
        assert!(!host.mouse_extension_supported());
        assert!(host.summary().contains("mouse_ext=false"));
        assert!(host.log_fields().contains("input_mouse_ext=false"));

        // Legacy firmware / stock CH9329: capabilities 0 keeps legacy frames
        // and drops side buttons and horizontal pan at the UI boundary.
        {
            let mut guard = state.lock().unwrap();
            guard.firmware_version = 0;
            guard.capabilities = 0;
        }
        let session = SerialSession::open(&device).expect("reopen legacy mock session");
        assert!(!session.info().unwrap().has_mouse_ext());
        let mut legacy_host = HostInput::detached(HostPlatform::MacOs);
        legacy_host.attach_serial(session);
        assert!(!legacy_host.mouse_extension_supported());
        assert!(legacy_host.summary().contains("mouse_ext=false"));
        assert!(legacy_host.log_fields().contains("input_mouse_ext=false"));
        let legacy_start = state.lock().unwrap().written.len();
        let sent_before = legacy_host.sent_packets();

        let packets = frame(
            &mut legacy_host,
            &[egui::Event::PointerMoved(pointer)],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        assert_eq!(abs_mouse(&packets[0])[5], 0x02);
        let packets = frame(
            &mut legacy_host,
            &[pointer_button_event(
                egui::PointerButton::Extra1,
                pointer,
                true,
            )],
            Some(geometry),
        );
        assert!(packets.is_empty());
        let packets = frame(
            &mut legacy_host,
            &[pointer_button_event(
                egui::PointerButton::Extra1,
                pointer,
                false,
            )],
            Some(geometry),
        );
        assert!(packets.is_empty());
        let packets = frame(
            &mut legacy_host,
            &[wheel_pan_event(egui::MouseWheelUnit::Line, -2.0, 0.0)],
            Some(geometry),
        );
        assert!(packets.is_empty());
        let packets = frame(
            &mut legacy_host,
            &[wheel_event(egui::MouseWheelUnit::Line, 3.0)],
            Some(geometry),
        );
        assert_eq!(packets.len(), 1);
        let wheel = abs_mouse(&packets[0]);
        assert_eq!(wheel[5], 0x02);
        assert_eq!(wheel[6], 0);
        assert_eq!(wheel[11] as i8, 3);

        let written = state.lock().unwrap().written.clone();
        let legacy_tail = &written[legacy_start..];
        let frames = split_serial_frames(legacy_tail);
        assert_eq!(frames.len(), 2);
        for frame in &frames {
            let parsed = openterface_kvm_essential_core::protocol::parse_ch9329_packet(frame)
                .unwrap_or_else(|error| panic!("invalid legacy ch9329 frame: {error}"));
            assert_eq!(parsed.header[3], 0x04);
            assert_eq!(parsed.data[0], 0x02);
            assert_eq!(parsed.data[1], 0);
        }
        assert_eq!(legacy_host.sent_packets(), sent_before + 2);
    }

    fn pointer_button_event(
        button: egui::PointerButton,
        pos: egui::Pos2,
        pressed: bool,
    ) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn wheel_pan_event(unit: egui::MouseWheelUnit, dx: f32, dy: f32) -> egui::Event {
        egui::Event::MouseWheel {
            unit,
            delta: egui::vec2(dx, dy),
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn abs_mouse(packet: &InputPacket) -> &[u8] {
        match packet {
            InputPacket::MouseAbsolute(bytes) => bytes,
            other => panic!("expected absolute packet, got {}", other.kind()),
        }
    }

    fn rel_mouse(packet: &InputPacket) -> &[u8] {
        match packet {
            InputPacket::MouseRelative(bytes) => bytes,
            other => panic!("expected relative packet, got {}", other.kind()),
        }
    }
}
