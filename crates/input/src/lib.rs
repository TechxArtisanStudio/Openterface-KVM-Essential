//! Keyboard/mouse/media state and event → Core packet mapping.
//!
//! - [`KeyboardState`]: modifier bitmask, up to 6 pressed HID usages, release
//!   all on focus loss, US layout char lookup through Core, optional CH9329
//!   workaround flags
//! - [`physical`]: host physical key (`KeyA`, `ControlLeft`, ...) → US-layout
//!   HID usage table and left/right modifier bits (macOS Command → GUI)
//! - [`MouseState`]: absolute coordinates mapped into the displayed video rect
//!   (letterbox aware, 0..=4096), relative delta splitting into i8 chunks
//! - [`RelativeMotion`]: relative motion accumulator with fractional carry,
//!   coalescing and per-flush packet rate limiting
//! - [`capture`]: pointer capture state machine and host pointer-grab policy
//!   (macOS/Windows Locked, X11 Confined, Wayland auto-fallback to absolute)
//! - [`InputRouter`]: routes physical keys, modifiers, mouse buttons, wheel
//!   and relative motion to complete [`InputPacket`]s for the serial link
//! - [`MediaState`] / [`AppleFnState`]: media bitmap and Apple function-row
//!   packets
//! - [`layout`]: multi-language target keyboard layouts (Qt-JSON-compatible
//!   assets embedded in the binary + user directory overrides), logical key
//!   and character → target HID usage/Shift/AltGr resolution
//! - [`PasteJob`]: Host Paste queue that types clipboard text as keyboard HID
//!   reports with hold/gap timing
//! - [`command`]: direct-control helpers for MCP/non-window callers (key chord
//!   parsing, pixel → 0..=4096 mapping, drag interpolation, layout-aware text
//!   plans)

pub mod capture;
pub mod command;
pub mod keymap;
pub mod layout;
pub mod media;
pub mod mouse;
pub mod paste;
pub mod physical;
pub mod router;

pub use capture::{
    detect_linux_session, relative_pointer_policy, GrabMode, HostPlatform, MouseMode,
    PointerCapture, PointerCaptureState, RelativePointerPolicy,
};
pub use command::{
    abs_from_normalized, abs_from_pixels, clamp_abs, drag_points, is_modifier_name, parse_key_name,
    parse_modifier_name, plan_text, ChordError, KeyChord, TextPlan, MAX_DRAG_STEPS, MAX_TEXT_CHARS,
};
pub use keymap::KeyboardState;
pub use layout::{
    builtin_default_layout, load_layouts_from_dir, parse_layout_json, HostModifiers, KeyStep,
    KeyboardLayout, LayoutCatalog, LayoutError, LayoutFileError, LayoutLoadReport, ResolvedStep,
    ResolvedSteps, DEFAULT_LAYOUT_ID,
};
pub use media::{
    apple_fn_bits, apple_fn_packet, consumer_media_packet, media_packet, media_report,
    AppleFnState, MediaState,
};
pub use mouse::{
    map_absolute_to_range, MouseButton, MouseState, RelativeMotion, Viewport, ABS_MAX,
    DEFAULT_MAX_REL_PACKETS, REL_STEP,
};
pub use paste::{PasteJob, PasteProgress, PASTE_KEY_GAP, PASTE_KEY_HOLD};
pub use physical::{hid_usage, is_modifier, modifier_bit, PhysicalKey, MODIFIER_KEYS};
pub use router::{InputPacket, InputRouter, InputStats, LayoutKeyInput, ModifierSnapshot};
