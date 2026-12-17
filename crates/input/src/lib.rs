//! Keyboard/mouse/media state and event → Core packet mapping.
//!
//! Phase 0/1 implements the host-independent state machines:
//! - [`KeyboardState`]: modifier bitmask, up to 6 pressed HID usages, release
//!   all on focus loss, US layout char lookup through Core, optional CH9329
//!   workaround flags
//! - [`MouseState`]: absolute coordinates mapped into the displayed video rect
//!   (letterbox aware, 0..=4096), relative delta splitting into i8 chunks
//! - [`MediaState`] / [`AppleFnState`]: media bitmap and Apple function-row
//!   packets

pub mod keymap;
pub mod media;
pub mod mouse;

pub use keymap::KeyboardState;
pub use media::{
    apple_fn_bits, apple_fn_packet, consumer_media_packet, media_packet, media_report,
    AppleFnState, MediaState,
};
pub use mouse::{map_absolute_to_range, MouseState, Viewport};
