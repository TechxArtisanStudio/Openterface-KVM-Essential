//! Safe wrappers for Core input/HID code lookup and CH9329 packet builders.

use std::ffi::{c_char, c_int, CString};

use openterface_kvm_essential_core_sys as sys;

use crate::device::cstr_to_string;
use crate::status::{CoreError, CoreResult, Status};

/// CH9329 keyboard packet size (14 bytes).
pub const PKT_KEYBOARD_SIZE: usize = 14;
/// CH9329 relative-mouse packet size (11 bytes).
pub const PKT_MOUSE_REL_SIZE: usize = 11;
/// CH9329 absolute-mouse packet size (13 bytes).
pub const PKT_MOUSE_ABS_SIZE: usize = 13;
/// CH9329 media key packet size (10 bytes).
pub const PKT_MEDIA_SIZE: usize = 10;
/// CH9329 Apple function-row packet size (8 bytes).
pub const PKT_APPLE_FN_SIZE: usize = 8;

/// Modifier bitmask (`OP_INPUT_MOD_*`).
pub mod modifiers {
    pub const NONE: u8 = 0x00;
    pub const LCTRL: u8 = 0x01;
    pub const LSHIFT: u8 = 0x02;
    pub const LALT: u8 = 0x04;
    pub const LGUI: u8 = 0x08;
    pub const RCTRL: u8 = 0x10;
    pub const RSHIFT: u8 = 0x20;
    pub const RALT: u8 = 0x40;
    pub const RGUI: u8 = 0x80;
    pub const CTRL_SHIFT_MASK: u8 = 0x33;
}

/// Keyboard builder flags (`OP_INPUT_KB_FLAG_*`).
pub mod keyboard_flags {
    pub const NONE: u8 = 0x00;
    pub const CH9329_WORKAROUND: u8 = 0x01;
}

/// Mouse button bits (`OP_INPUT_MS_BTN_*`).
pub mod mouse_buttons {
    pub const NONE: u8 = 0x00;
    pub const LEFT: u8 = 0x01;
    pub const RIGHT: u8 = 0x02;
    pub const MIDDLE: u8 = 0x04;
    /// Button 4 / Back (mouse extension, requires [`super::build_mouse_rel_ext`] /
    /// [`super::build_mouse_abs_ext`] plus firmware capability `CAP_MOUSE_EXT`).
    pub const BACK: u8 = 0x08;
    /// Button 5 / Forward (mouse extension).
    pub const FORWARD: u8 = 0x10;
    pub const BUTTON4: u8 = BACK;
    pub const BUTTON5: u8 = FORWARD;
    /// Valid button bits accepted by the extended mouse frames.
    pub const MASK: u8 = 0x1F;
}

/// Look up a HID usage code by key name (e.g. `"Enter"`, `"A"`, `"F1"`).
pub fn hid_code_from_name(name: &str) -> Option<u8> {
    let name = CString::new(name).ok()?;
    let code = unsafe { sys::op_input_hid_code_from_name(name.as_ptr()) };
    if code < 0 {
        None
    } else {
        u8::try_from(code).ok()
    }
}

/// Map a printable ASCII character to `(hid_usage, needs_shift)` (US layout).
pub fn hid_code_from_char(c: char) -> Option<(u8, bool)> {
    if !c.is_ascii() {
        return None;
    }
    let mut needs_shift: c_int = 0;
    let code = unsafe { sys::op_input_hid_code_from_char(c as c_char, &mut needs_shift) };
    if code < 0 {
        None
    } else {
        Some((u8::try_from(code).ok()?, needs_shift != 0))
    }
}

/// Human-readable label for a HID usage code.
pub fn hid_code_label(code: u8) -> String {
    let ptr = unsafe { sys::op_input_hid_code_label(i32::from(code)) };
    unsafe { cstr_to_string(ptr) }
}

fn check_len(returned: c_int, expected: usize) -> CoreResult<()> {
    if returned as usize == expected {
        Ok(())
    } else {
        Err(CoreError::Status(Status::InvalidArgument))
    }
}

/// Build a complete CH9329 keyboard packet (header + data + checksum).
///
/// The returned bytes are ready to send as-is; never append a checksum again.
pub fn build_keyboard(
    modifiers: u8,
    keys: &[u8],
    flags: u8,
) -> CoreResult<[u8; PKT_KEYBOARD_SIZE]> {
    let mut out = [0u8; PKT_KEYBOARD_SIZE];
    let keys_input = if keys.is_empty() { &[0u8; 6][..] } else { keys };
    let count = keys_input.len().min(6) as c_int;
    let returned = unsafe {
        sys::op_input_build_keyboard(
            out.as_mut_ptr(),
            modifiers,
            keys_input.as_ptr(),
            count,
            flags,
        )
    };
    check_len(returned, PKT_KEYBOARD_SIZE)?;
    Ok(out)
}

/// Build a complete CH9329 relative-mouse packet (legacy layout, `data[0]` is
/// the fixed `0x01` relative-mode byte). Only use with legacy firmware/stock
/// CH9329; use [`build_mouse_rel_ext`] when the firmware advertises the mouse
/// extension (`protocol::CAP_MOUSE_EXT`).
pub fn build_mouse_rel(
    buttons: u8,
    dx: i8,
    dy: i8,
    wheel: i8,
) -> CoreResult<[u8; PKT_MOUSE_REL_SIZE]> {
    let mut out = [0u8; PKT_MOUSE_REL_SIZE];
    let returned =
        unsafe { sys::op_input_build_mouse_rel(out.as_mut_ptr(), buttons, dx, dy, wheel) };
    check_len(returned, PKT_MOUSE_REL_SIZE)?;
    Ok(out)
}

/// Build a complete CH9329 absolute-mouse packet (legacy layout, `data[0]` is
/// the fixed `0x02` absolute-mode byte; coordinates 0..=4096).
pub fn build_mouse_abs(
    buttons: u8,
    x: u16,
    y: u16,
    wheel: i8,
) -> CoreResult<[u8; PKT_MOUSE_ABS_SIZE]> {
    let mut out = [0u8; PKT_MOUSE_ABS_SIZE];
    let returned = unsafe { sys::op_input_build_mouse_abs(out.as_mut_ptr(), buttons, x, y, wheel) };
    check_len(returned, PKT_MOUSE_ABS_SIZE)?;
    Ok(out)
}

/// Build a CH9329 relative-mouse packet using the mouse extension.
///
/// Payload becomes `[hpan | buttons | dx | dy | wheel]`: `data[0]` carries the
/// horizontal pan (AC Pan, positive = right, `0` = none) instead of the legacy
/// mode byte, and `buttons` may set [`mouse_buttons::BACK`] (bit3) /
/// [`mouse_buttons::FORWARD`] (bit4). Frame size and checksum are unchanged.
/// Gate on firmware capability [`crate::protocol::CAP_MOUSE_EXT`].
pub fn build_mouse_rel_ext(
    buttons: u8,
    dx: i8,
    dy: i8,
    wheel: i8,
    hpan: i8,
) -> CoreResult<[u8; PKT_MOUSE_REL_SIZE]> {
    let mut out = [0u8; PKT_MOUSE_REL_SIZE];
    let returned = unsafe {
        sys::op_input_build_mouse_rel_ext(out.as_mut_ptr(), buttons, dx, dy, wheel, hpan)
    };
    check_len(returned, PKT_MOUSE_REL_SIZE)?;
    Ok(out)
}

/// Build a CH9329 absolute-mouse packet using the mouse extension.
///
/// Payload becomes `[hpan | buttons | x_lo | x_hi | y_lo | y_hi | wheel]`; see
/// [`build_mouse_rel_ext`] for the capability requirement.
pub fn build_mouse_abs_ext(
    buttons: u8,
    x: u16,
    y: u16,
    wheel: i8,
    hpan: i8,
) -> CoreResult<[u8; PKT_MOUSE_ABS_SIZE]> {
    let mut out = [0u8; PKT_MOUSE_ABS_SIZE];
    let returned =
        unsafe { sys::op_input_build_mouse_abs_ext(out.as_mut_ptr(), buttons, x, y, wheel, hpan) };
    check_len(returned, PKT_MOUSE_ABS_SIZE)?;
    Ok(out)
}

/// Build a complete CH9329 media/consumer key packet.
pub fn build_media(report_id: u8, bitmap: [u8; 3]) -> CoreResult<[u8; PKT_MEDIA_SIZE]> {
    let mut out = [0u8; PKT_MEDIA_SIZE];
    let returned =
        unsafe { sys::op_input_build_media(out.as_mut_ptr(), report_id, bitmap.as_ptr()) };
    check_len(returned, PKT_MEDIA_SIZE)?;
    Ok(out)
}

/// Build a complete CH9329 Apple function-row packet.
pub fn build_apple_fn(bitmap: u8) -> CoreResult<[u8; PKT_APPLE_FN_SIZE]> {
    let mut out = [0u8; PKT_APPLE_FN_SIZE];
    let returned = unsafe { sys::op_input_build_apple_fn(out.as_mut_ptr(), bitmap) };
    check_len(returned, PKT_APPLE_FN_SIZE)?;
    Ok(out)
}

/// CH9329 checksum over `data` (sum of all bytes, truncated to u8).
pub fn checksum(data: &[u8]) -> u8 {
    data.iter().fold(0u8, |acc, &byte| acc.wrapping_add(byte))
}

/// Build press + release keyboard packet pair (2 * 14 bytes).
pub fn build_press_release(
    modifiers: u8,
    hid_code: u8,
    flags: u8,
) -> CoreResult<[u8; 2 * PKT_KEYBOARD_SIZE]> {
    let mut out = [0u8; 2 * PKT_KEYBOARD_SIZE];
    let returned =
        unsafe { sys::op_input_build_press_release(out.as_mut_ptr(), modifiers, hid_code, flags) };
    check_len(returned, 2 * PKT_KEYBOARD_SIZE)?;
    Ok(out)
}
