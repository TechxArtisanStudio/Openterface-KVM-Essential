//! Mouse state, absolute coordinate mapping and relative delta splitting.

use openterface_kvm_essential_core::input::{
    build_mouse_abs, build_mouse_abs_ext, build_mouse_rel, build_mouse_rel_ext, mouse_buttons,
    PKT_MOUSE_ABS_SIZE, PKT_MOUSE_REL_SIZE,
};
use openterface_kvm_essential_core::CoreResult;

/// CH9329 absolute coordinate space is 0..=4096.
pub const ABS_MAX: u16 = 4096;
/// Maximum delta magnitude per relative HID report (i8 positive range).
pub const REL_STEP: i32 = 127;
/// Default upper bound of relative packets emitted by one flush (rate limit).
///
/// At 60-125 Hz flushes this bounds bandwidth to the KVM target while still
/// coalescing bursts: 8 packets × ±127 = ±1016 counts per axis per flush.
pub const DEFAULT_MAX_REL_PACKETS: usize = 8;

/// Host mouse buttons mapped to [`mouse_buttons`] bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    /// Button 4 / Back (requires firmware mouse extension).
    Back,
    /// Button 5 / Forward (requires firmware mouse extension).
    Forward,
}

impl MouseButton {
    /// CH9329 button bitmap bit.
    pub fn bit(self) -> u8 {
        match self {
            MouseButton::Left => mouse_buttons::LEFT,
            MouseButton::Right => mouse_buttons::RIGHT,
            MouseButton::Middle => mouse_buttons::MIDDLE,
            MouseButton::Back => mouse_buttons::BACK,
            MouseButton::Forward => mouse_buttons::FORWARD,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            MouseButton::Left => "left",
            MouseButton::Right => "right",
            MouseButton::Middle => "middle",
            MouseButton::Back => "back",
            MouseButton::Forward => "forward",
        }
    }

    /// True for Button 4/5, which only exist in the extended mouse frame.
    pub fn requires_mouse_extension(self) -> bool {
        matches!(self, MouseButton::Back | MouseButton::Forward)
    }
}

/// Pointer position in window space plus the displayed video dimensions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewport {
    pub window_x: f32,
    pub window_y: f32,
    pub window_w: f32,
    pub window_h: f32,
    pub video_w: f32,
    pub video_h: f32,
}

impl Viewport {
    pub fn new(
        window_x: f32,
        window_y: f32,
        window_w: f32,
        window_h: f32,
        video_w: f32,
        video_h: f32,
    ) -> Self {
        Self {
            window_x,
            window_y,
            window_w,
            window_h,
            video_w,
            video_h,
        }
    }

    /// Map this pointer position into the 0..=4096 absolute range.
    pub fn map(&self) -> (u16, u16) {
        map_absolute_to_range(
            self.window_x,
            self.window_y,
            self.window_w,
            self.window_h,
            self.video_w,
            self.video_h,
        )
    }
}

/// Map a window-space pointer position into the 0..=4096 absolute range of
/// the video area, preserving aspect ratio (letterbox/pillarbox aware).
///
/// `video_*` is the captured frame size, `window_*` is the client area. Points
/// outside the displayed video rectangle are clamped to its edges.
pub fn map_absolute_to_range(
    window_x: f32,
    window_y: f32,
    window_w: f32,
    window_h: f32,
    video_w: f32,
    video_h: f32,
) -> (u16, u16) {
    if window_w <= 0.0 || window_h <= 0.0 || video_w <= 0.0 || video_h <= 0.0 {
        return (0, 0);
    }
    let window_aspect = window_w / window_h;
    let video_aspect = video_w / video_h;
    let (display_w, display_h, offset_x, offset_y) = if window_aspect > video_aspect {
        // Pillarbox: full height, bars left/right.
        let display_h = window_h;
        let display_w = window_h * video_aspect;
        (display_w, display_h, (window_w - display_w) / 2.0, 0.0)
    } else {
        // Letterbox: full width, bars top/bottom.
        let display_w = window_w;
        let display_h = window_w / video_aspect;
        (display_w, display_h, 0.0, (window_h - display_h) / 2.0)
    };

    let norm_x = ((window_x - offset_x) / display_w).clamp(0.0, 1.0);
    let norm_y = ((window_y - offset_y) / display_h).clamp(0.0, 1.0);
    let x = (norm_x * f32::from(ABS_MAX)).round() as u16;
    let y = (norm_y * f32::from(ABS_MAX)).round() as u16;
    (x, y)
}

pub(crate) fn split_axis(delta: i32) -> Vec<i8> {
    let mut chunks = Vec::new();
    let mut remaining = delta;
    while remaining != 0 {
        let step = remaining.clamp(-REL_STEP, REL_STEP);
        chunks.push(step as i8);
        remaining -= step;
    }
    chunks
}

/// Button mask and packet builders for one mouse.
#[derive(Debug, Clone, Default)]
pub struct MouseState {
    buttons: u8,
}

impl MouseState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn buttons(&self) -> u8 {
        self.buttons
    }

    /// Press or release a button (bit from [`mouse_buttons`]).
    pub fn set_button(&mut self, button: u8, down: bool) {
        if down {
            self.buttons |= button;
        } else {
            self.buttons &= !button;
        }
    }

    /// Press or release a [`MouseButton`].
    pub fn set_mouse_button(&mut self, button: MouseButton, down: bool) {
        self.set_button(button.bit(), down);
    }

    /// True when the button's bit is set.
    pub fn is_button_down(&self, button: MouseButton) -> bool {
        self.buttons & button.bit() != 0
    }

    pub fn release_all(&mut self) {
        self.buttons = mouse_buttons::NONE;
    }

    /// Absolute packet from window coordinates (letterbox aware).
    pub fn absolute_packet(
        &self,
        viewport: &Viewport,
        wheel: i8,
    ) -> CoreResult<[u8; PKT_MOUSE_ABS_SIZE]> {
        let (x, y) = viewport.map();
        build_mouse_abs(self.buttons, x, y, wheel)
    }

    /// Absolute packet using the firmware mouse extension (`hpan` + Back/Forward).
    pub fn absolute_packet_ext(
        &self,
        viewport: &Viewport,
        wheel: i8,
        hpan: i8,
    ) -> CoreResult<[u8; PKT_MOUSE_ABS_SIZE]> {
        let (x, y) = viewport.map();
        build_mouse_abs_ext(self.buttons, x, y, wheel, hpan)
    }

    /// Relative packets for a delta, split into i8 chunks (max ±127 per axis).
    ///
    /// The wheel value is carried on the first packet only. A zero delta with
    /// a non-zero wheel produces a single packet so scroll works without motion.
    pub fn relative_packets(
        &self,
        dx: i32,
        dy: i32,
        wheel: i8,
    ) -> CoreResult<Vec<[u8; PKT_MOUSE_REL_SIZE]>> {
        self.relative_packets_impl(dx, dy, wheel, 0, false)
    }

    /// Relative packets using the firmware mouse extension (`hpan` + Back/Forward).
    ///
    /// The wheel and horizontal pan values are carried on the first packet only.
    pub fn relative_packets_ext(
        &self,
        dx: i32,
        dy: i32,
        wheel: i8,
        hpan: i8,
    ) -> CoreResult<Vec<[u8; PKT_MOUSE_REL_SIZE]>> {
        self.relative_packets_impl(dx, dy, wheel, hpan, true)
    }

    fn relative_packets_impl(
        &self,
        dx: i32,
        dy: i32,
        wheel: i8,
        hpan: i8,
        mouse_ext: bool,
    ) -> CoreResult<Vec<[u8; PKT_MOUSE_REL_SIZE]>> {
        let xs = split_axis(dx);
        let ys = split_axis(dy);
        let count = xs.len().max(ys.len()).max(1);
        let mut packets = Vec::with_capacity(count);
        for index in 0..count {
            let step_x = xs.get(index).copied().unwrap_or(0);
            let step_y = ys.get(index).copied().unwrap_or(0);
            let step_wheel = if index == 0 { wheel } else { 0 };
            let step_hpan = if index == 0 { hpan } else { 0 };
            packets.push(if mouse_ext {
                build_mouse_rel_ext(self.buttons, step_x, step_y, step_wheel, step_hpan)?
            } else {
                build_mouse_rel(self.buttons, step_x, step_y, step_wheel)?
            });
        }
        Ok(packets)
    }
}

/// Accumulates raw relative mouse motion between flushes.
///
/// Pointer-locked hosts (especially trackpads) report many small fractional
/// deltas per frame. This accumulator keeps the fractional remainder, coalesces
/// motion into as few relative packets as possible, splits each axis into i8
/// chunks (±127) and applies a per-flush packet budget so a burst cannot flood
/// the serial link.
#[derive(Debug, Clone, Default)]
pub struct RelativeMotion {
    pending_x: i32,
    pending_y: i32,
    frac_x: f32,
    frac_y: f32,
    pending_wheel: i32,
    pending_hpan: i32,
    dropped_pixels: u64,
    dropped_wheel: u64,
    dropped_hpan: u64,
}

impl RelativeMotion {
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop pending motion/wheel without sending it.
    pub fn clear(&mut self) {
        self.pending_x = 0;
        self.pending_y = 0;
        self.frac_x = 0.0;
        self.frac_y = 0.0;
        self.pending_wheel = 0;
        self.pending_hpan = 0;
    }

    /// True when there is no pending motion, wheel or horizontal pan.
    pub fn is_empty(&self) -> bool {
        self.pending_x == 0
            && self.pending_y == 0
            && self.pending_wheel == 0
            && self.pending_hpan == 0
    }

    /// Pending integer motion (excluding fractional remainder).
    pub fn pending(&self) -> (i32, i32) {
        (self.pending_x, self.pending_y)
    }

    pub fn pending_wheel(&self) -> i32 {
        self.pending_wheel
    }

    /// Pending horizontal pan lines (positive = pan right).
    pub fn pending_hpan(&self) -> i32 {
        self.pending_hpan
    }

    /// Total pixel counts discarded because of the per-flush packet budget.
    pub fn dropped_pixels(&self) -> u64 {
        self.dropped_pixels
    }

    /// Total wheel lines discarded because of the per-flush packet budget.
    pub fn dropped_wheel(&self) -> u64 {
        self.dropped_wheel
    }

    /// Total horizontal pan lines discarded because of the per-flush packet budget.
    pub fn dropped_hpan(&self) -> u64 {
        self.dropped_hpan
    }

    /// Accumulate a raw relative motion delta (host units).
    pub fn accumulate(&mut self, dx: f32, dy: f32) {
        let (whole_x, frac_x) = split_fraction(self.frac_x, dx);
        let (whole_y, frac_y) = split_fraction(self.frac_y, dy);
        self.frac_x = frac_x;
        self.frac_y = frac_y;
        self.pending_x = self.pending_x.saturating_add(whole_x);
        self.pending_y = self.pending_y.saturating_add(whole_y);
    }

    /// Accumulate wheel lines (positive = wheel up in HID terms).
    pub fn accumulate_wheel(&mut self, lines: i32) {
        self.pending_wheel = self.pending_wheel.saturating_add(lines);
    }

    /// Accumulate horizontal pan lines (positive = pan right / AC Pan).
    pub fn accumulate_hpan(&mut self, lines: i32) {
        self.pending_hpan = self.pending_hpan.saturating_add(lines);
    }

    /// Turn pending motion/wheel into legacy relative packets.
    ///
    /// Returns an empty list when nothing is pending. Each axis is clamped to
    /// `max_packets * 127`; the excess is counted in [`Self::dropped_pixels`]
    /// and [`Self::dropped_wheel`] instead of building up latency.
    pub fn flush(
        &mut self,
        mouse: &MouseState,
        max_packets: usize,
    ) -> CoreResult<Vec<[u8; PKT_MOUSE_REL_SIZE]>> {
        self.flush_mode(mouse, max_packets, false)
    }

    /// Turn pending motion/wheel/pan into relative packets.
    ///
    /// With `mouse_ext` the extended frame builders are used and a pending
    /// horizontal pan is emitted; otherwise the pan is dropped and legacy
    /// frames are produced.
    pub fn flush_mode(
        &mut self,
        mouse: &MouseState,
        max_packets: usize,
        mouse_ext: bool,
    ) -> CoreResult<Vec<[u8; PKT_MOUSE_REL_SIZE]>> {
        let max_packets = max_packets.max(1);
        let cap = REL_STEP.saturating_mul(i32::try_from(max_packets).unwrap_or(i32::MAX));
        let mut dx = std::mem::take(&mut self.pending_x);
        let mut dy = std::mem::take(&mut self.pending_y);
        let mut wheel = std::mem::take(&mut self.pending_wheel);
        let mut hpan = std::mem::take(&mut self.pending_hpan);
        if !mouse_ext {
            hpan = 0;
        }

        let clamp_axis = |value: &mut i32, dropped: &mut u64| {
            if *value > cap {
                *dropped += (*value - cap) as u64;
                *value = cap;
            } else if *value < -cap {
                *dropped += (-cap - *value) as u64;
                *value = -cap;
            }
        };
        clamp_axis(&mut dx, &mut self.dropped_pixels);
        clamp_axis(&mut dy, &mut self.dropped_pixels);
        clamp_axis(&mut wheel, &mut self.dropped_wheel);
        if mouse_ext {
            clamp_axis(&mut hpan, &mut self.dropped_hpan);
        }

        let xs = split_axis(dx);
        let ys = split_axis(dy);
        let ws = split_axis(wheel);
        let hs = split_axis(hpan);
        let count = xs.len().max(ys.len()).max(ws.len()).max(hs.len());
        if count == 0 {
            return Ok(Vec::new());
        }
        let mut packets = Vec::with_capacity(count);
        for index in 0..count {
            let step_x = xs.get(index).copied().unwrap_or(0);
            let step_y = ys.get(index).copied().unwrap_or(0);
            let step_wheel = ws.get(index).copied().unwrap_or(0);
            let step_hpan = hs.get(index).copied().unwrap_or(0);
            packets.push(if mouse_ext {
                build_mouse_rel_ext(mouse.buttons(), step_x, step_y, step_wheel, step_hpan)?
            } else {
                build_mouse_rel(mouse.buttons(), step_x, step_y, step_wheel)?
            });
        }
        Ok(packets)
    }
}

/// Add `delta` to the fractional remainder and split into whole + new fraction.
fn split_fraction(remainder: f32, delta: f32) -> (i32, f32) {
    if !delta.is_finite() {
        return (0, remainder);
    }
    let total = remainder + delta;
    let whole = total.trunc();
    let new_remainder = total - whole;
    let whole_i32 = if whole > i32::MAX as f32 {
        i32::MAX
    } else if whole < i32::MIN as f32 {
        i32::MIN
    } else {
        whole as i32
    };
    (whole_i32, new_remainder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openterface_kvm_essential_core::input::checksum;

    #[test]
    fn absolute_mapping_handles_same_aspect_and_corners() {
        assert_eq!(
            map_absolute_to_range(0.0, 0.0, 1920.0, 1080.0, 1920.0, 1080.0),
            (0, 0)
        );
        assert_eq!(
            map_absolute_to_range(960.0, 540.0, 1920.0, 1080.0, 1920.0, 1080.0),
            (2048, 2048)
        );
        assert_eq!(
            map_absolute_to_range(1920.0, 1080.0, 1920.0, 1080.0, 1920.0, 1080.0),
            (4096, 4096)
        );
    }

    #[test]
    fn absolute_mapping_clamps_into_letterbox_and_pillarbox() {
        // 4:3 window showing 16:9 video -> letterbox bars top/bottom.
        // display height = 1000 / (16/9) = 562.5, offset_y = 218.75.
        let (_, top) = map_absolute_to_range(500.0, 0.0, 1000.0, 1000.0, 1920.0, 1080.0);
        assert_eq!(top, 0);
        let (_, bottom) = map_absolute_to_range(500.0, 1000.0, 1000.0, 1000.0, 1920.0, 1080.0);
        assert_eq!(bottom, 4096);
        let (cx, cy) = map_absolute_to_range(500.0, 500.0, 1000.0, 1000.0, 1920.0, 1080.0);
        assert_eq!((cx, cy), (2048, 2048));

        // Ultra-wide window (2000x1000) showing 16:9 video -> pillarbox left/right.
        let (left, _) = map_absolute_to_range(0.0, 500.0, 2000.0, 1000.0, 1920.0, 1080.0);
        assert_eq!(left, 0);
        let (right, _) = map_absolute_to_range(2000.0, 500.0, 2000.0, 1000.0, 1920.0, 1080.0);
        assert_eq!(right, 4096);
        let (cx, cy) = map_absolute_to_range(1000.0, 500.0, 2000.0, 1000.0, 1920.0, 1080.0);
        assert_eq!((cx, cy), (2048, 2048));
    }

    #[test]
    fn invalid_dimensions_map_to_origin() {
        assert_eq!(
            map_absolute_to_range(10.0, 10.0, 0.0, 0.0, 1920.0, 1080.0),
            (0, 0)
        );
        assert_eq!(
            map_absolute_to_range(10.0, 10.0, 100.0, 100.0, 0.0, 0.0),
            (0, 0)
        );
    }

    #[test]
    fn absolute_packet_contains_mapped_coordinates_and_checksum() {
        let mut mouse = MouseState::new();
        mouse.set_button(mouse_buttons::LEFT, true);
        let viewport = Viewport::new(960.0, 540.0, 1920.0, 1080.0, 1920.0, 1080.0);
        let packet = mouse.absolute_packet(&viewport, 0).unwrap();
        // 2048 = 0x0800 -> low 0x00, high 0x08.
        assert_eq!(packet[5], 0x02);
        assert_eq!(packet[6], mouse_buttons::LEFT);
        assert_eq!(packet[7], 0x00);
        assert_eq!(packet[8], 0x08);
        assert_eq!(packet[9], 0x00);
        assert_eq!(packet[10], 0x08);
        assert_eq!(packet[12], checksum(&packet[..12]));
    }

    #[test]
    fn relative_packets_split_large_deltas() {
        let mouse = MouseState::new();
        let packets = mouse.relative_packets(300, -10, 0).unwrap();
        assert_eq!(packets.len(), 3);
        let dx: Vec<i8> = packets.iter().map(|p| p[7] as i8).collect();
        let dy: Vec<i8> = packets.iter().map(|p| p[8] as i8).collect();
        assert_eq!(dx, vec![127, 127, 46]);
        assert_eq!(dy, vec![-10, 0, 0]);
        for packet in &packets {
            assert_eq!(packet[0], 0x57);
            assert_eq!(packet[1], 0xAB);
            assert_eq!(packet[3], 0x05);
            assert_eq!(packet[10], checksum(&packet[..10]));
        }
    }

    #[test]
    fn relative_packets_carry_wheel_only_on_first_packet() {
        let mouse = MouseState::new();
        let packets = mouse.relative_packets(0, 300, -2).unwrap();
        assert_eq!(packets.len(), 3);
        assert_eq!(packets[0][9] as i8, -2);
        assert_eq!(packets[1][9] as i8, 0);
        assert_eq!(packets[2][9] as i8, 0);

        // Scroll without motion still emits one packet.
        let scroll = mouse.relative_packets(0, 0, 3).unwrap();
        assert_eq!(scroll.len(), 1);
        assert_eq!(scroll[0][9] as i8, 3);
    }

    #[test]
    fn button_state_is_encoded_in_relative_packets() {
        let mut mouse = MouseState::new();
        mouse.set_button(mouse_buttons::RIGHT | mouse_buttons::MIDDLE, true);
        let packet = &mouse.relative_packets(1, 0, 0).unwrap()[0];
        assert_eq!(packet[6], 0x06);
        mouse.set_button(mouse_buttons::RIGHT, false);
        let packet = &mouse.relative_packets(1, 0, 0).unwrap()[0];
        assert_eq!(packet[6], 0x04);
        mouse.release_all();
        assert_eq!(mouse.buttons(), 0);
    }

    #[test]
    fn relative_motion_splits_overflow_and_beyond_255() {
        let mouse = MouseState::new();
        // +128 overflows i8: one saturated step plus the remaining 1.
        let mut motion = RelativeMotion::new();
        motion.accumulate(128.0, 0.0);
        let packets = motion.flush(&mouse, DEFAULT_MAX_REL_PACKETS).unwrap();
        let dx: Vec<i32> = packets.iter().map(|p| i32::from(p[7] as i8)).collect();
        assert_eq!(dx, vec![127, 1]);

        // -300 = -127, -127, -46.
        let mut motion = RelativeMotion::new();
        motion.accumulate(-300.0, 0.0);
        let packets = motion.flush(&mouse, DEFAULT_MAX_REL_PACKETS).unwrap();
        let dx: Vec<i32> = packets.iter().map(|p| i32::from(p[7] as i8)).collect();
        assert_eq!(dx, vec![-127, -127, -46]);

        // 260 (> 255) takes three packets on x and carries y in parallel.
        let mut motion = RelativeMotion::new();
        motion.accumulate(260.0, 200.0);
        let packets = motion.flush(&mouse, DEFAULT_MAX_REL_PACKETS).unwrap();
        assert_eq!(packets.len(), 3);
        let dx: Vec<i32> = packets.iter().map(|p| i32::from(p[7] as i8)).collect();
        let dy: Vec<i32> = packets.iter().map(|p| i32::from(p[8] as i8)).collect();
        assert_eq!(dx, vec![127, 127, 6]);
        assert_eq!(dy, vec![127, 73, 0]);
        assert!(packets.iter().all(|p| p[10] == checksum(&p[..10])));
        assert!(motion.is_empty());
    }

    #[test]
    fn relative_motion_keeps_fractional_remainders() {
        let mouse = MouseState::new();
        let mut motion = RelativeMotion::new();
        motion.accumulate(0.4, -0.5);
        motion.accumulate(0.4, -0.5);
        motion.accumulate(0.4, -0.5);
        // x: 1.2 -> 1 pending, 0.2 kept; y: -1.5 -> -1 pending, -0.5 kept.
        assert_eq!(motion.pending(), (1, -1));
        let packets = motion.flush(&mouse, DEFAULT_MAX_REL_PACKETS).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0][7] as i8, 1);
        assert_eq!(packets[0][8] as i8, -1);
        assert!(motion.is_empty());

        // The kept fractions combine with the next delta to cross zero.
        motion.accumulate(0.8, -0.5);
        assert_eq!(motion.pending(), (1, -1));
        // Invalid floats are ignored.
        motion.clear();
        motion.accumulate(f32::NAN, f32::INFINITY);
        assert!(motion.is_empty());
    }

    #[test]
    fn relative_motion_rate_limits_and_counts_dropped_pixels() {
        let mouse = MouseState::new();
        let mut motion = RelativeMotion::new();
        motion.accumulate(2000.0, -100.0);
        let packets = motion.flush(&mouse, 4).unwrap();
        assert_eq!(packets.len(), 4);
        let dx: i32 = packets.iter().map(|p| i32::from(p[7] as i8)).sum();
        let dy: i32 = packets.iter().map(|p| i32::from(p[8] as i8)).sum();
        assert_eq!(dx, 4 * 127);
        assert_eq!(dy, -100);
        assert_eq!(motion.dropped_pixels(), 2000 - 4 * 127);
        assert_eq!(motion.dropped_wheel(), 0);
    }

    #[test]
    fn relative_motion_splits_wheel_and_handles_scroll_only() {
        let mouse = MouseState::new();
        let mut motion = RelativeMotion::new();
        motion.accumulate_wheel(300);
        let packets = motion.flush(&mouse, DEFAULT_MAX_REL_PACKETS).unwrap();
        assert_eq!(packets.len(), 3);
        let wheel: Vec<i32> = packets.iter().map(|p| i32::from(p[9] as i8)).collect();
        assert_eq!(wheel, vec![127, 127, 46]);
        assert!(packets.iter().all(|p| p[7] == 0 && p[8] == 0));

        // Nothing pending -> no packets.
        assert!(motion
            .flush(&mouse, DEFAULT_MAX_REL_PACKETS)
            .unwrap()
            .is_empty());

        // Button state is carried on every packet.
        let mut mouse = MouseState::new();
        mouse.set_mouse_button(MouseButton::Left, true);
        motion.accumulate(10.0, 0.0);
        motion.accumulate_wheel(-1);
        let packets = motion.flush(&mouse, DEFAULT_MAX_REL_PACKETS).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0][6], mouse_buttons::LEFT);
        assert_eq!(packets[0][7] as i8, 10);
        assert_eq!(packets[0][9] as i8, -1);
        assert!(mouse.is_button_down(MouseButton::Left));
    }

    #[test]
    fn extended_mouse_packets_carry_side_buttons_and_hpan() {
        let mut mouse = MouseState::new();
        mouse.set_mouse_button(MouseButton::Back, true);
        mouse.set_mouse_button(MouseButton::Forward, true);
        assert_eq!(
            mouse.buttons(),
            mouse_buttons::BACK | mouse_buttons::FORWARD
        );
        assert!(mouse.is_button_down(MouseButton::Back));
        assert!(mouse.is_button_down(MouseButton::Forward));
        assert!(MouseButton::Back.requires_mouse_extension());
        assert!(!MouseButton::Left.requires_mouse_extension());
        assert_eq!(MouseButton::Back.label(), "back");
        assert_eq!(MouseButton::Forward.label(), "forward");

        let viewport = Viewport::new(960.0, 540.0, 1920.0, 1080.0, 1920.0, 1080.0);
        let abs = mouse.absolute_packet_ext(&viewport, 2, -3).unwrap();
        // Payload: [hpan | buttons | x_lo | x_hi | y_lo | y_hi | wheel].
        assert_eq!(abs[5] as i8, -3);
        assert_eq!(abs[6], 0x18);
        assert_eq!(u16::from_le_bytes([abs[7], abs[8]]), 2048);
        assert_eq!(u16::from_le_bytes([abs[9], abs[10]]), 2048);
        assert_eq!(abs[11] as i8, 2);
        assert_eq!(abs[12], checksum(&abs[..12]));

        let rel = mouse.relative_packets_ext(10, -20, 1, -5).unwrap();
        assert_eq!(rel.len(), 1);
        assert_eq!(rel[0][5] as i8, -5);
        assert_eq!(rel[0][6], 0x18);
        assert_eq!(rel[0][7] as i8, 10);
        assert_eq!(rel[0][8] as i8, -20);
        assert_eq!(rel[0][9] as i8, 1);
        assert_eq!(rel[0][10], checksum(&rel[0][..10]));

        // Legacy builders keep the fixed mode byte and ignore hpan.
        mouse.release_all();
        let legacy_abs = mouse.absolute_packet(&viewport, 1).unwrap();
        assert_eq!(legacy_abs[5], 0x02);
        let legacy_rel = mouse.relative_packets(1, 2, 3).unwrap();
        assert_eq!(legacy_rel[0][5], 0x01);
    }

    #[test]
    fn relative_motion_ext_flushes_hpan_and_legacy_drops_it() {
        let mut mouse = MouseState::new();
        mouse.set_mouse_button(MouseButton::Back, true);
        let mut motion = RelativeMotion::new();
        motion.accumulate_hpan(-3);
        motion.accumulate_wheel(2);
        assert_eq!(motion.pending_hpan(), -3);
        assert!(!motion.is_empty());
        let packets = motion
            .flush_mode(&mouse, DEFAULT_MAX_REL_PACKETS, true)
            .unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0][5] as i8, -3);
        assert_eq!(packets[0][6], mouse_buttons::BACK);
        assert_eq!(packets[0][9] as i8, 2);
        assert_eq!(packets[0][10], checksum(&packets[0][..10]));
        assert!(motion.is_empty());

        // Horizontal pan alone still emits one extended packet.
        motion.accumulate_hpan(4);
        let packets = motion
            .flush_mode(&mouse, DEFAULT_MAX_REL_PACKETS, true)
            .unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0][5] as i8, 4);
        assert_eq!(packets[0][7], 0);
        assert_eq!(packets[0][8], 0);

        // Legacy flush ignores and clears pending pan.
        motion.accumulate_hpan(5);
        motion.accumulate(1.0, 0.0);
        mouse.release_all();
        let legacy = motion.flush(&mouse, DEFAULT_MAX_REL_PACKETS).unwrap();
        assert_eq!(legacy.len(), 1);
        assert_eq!(legacy[0][5], 0x01);
        assert_eq!(legacy[0][7] as i8, 1);
        assert!(motion.pending_hpan() == 0 && motion.is_empty());

        // Rate limiting splits pan into ±127 chunks and counts dropped lines.
        motion.clear();
        motion.accumulate_hpan(300);
        let packets = motion.flush_mode(&mouse, 2, true).unwrap();
        let hpan: Vec<i32> = packets.iter().map(|p| i32::from(p[5] as i8)).collect();
        assert_eq!(hpan, vec![127, 127]);
        assert_eq!(motion.dropped_hpan(), 46);
        motion.clear();
        assert!(motion.is_empty());
        assert_eq!(motion.dropped_hpan(), 46);
    }
}
