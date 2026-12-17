//! Mouse state, absolute coordinate mapping and relative delta splitting.

use openterface_core::input::{
    build_mouse_abs, build_mouse_rel, mouse_buttons, PKT_MOUSE_ABS_SIZE, PKT_MOUSE_REL_SIZE,
};
use openterface_core::CoreResult;

/// CH9329 absolute coordinate space is 0..=4096.
pub const ABS_MAX: u16 = 4096;
/// Maximum delta magnitude per relative HID report (i8 positive range).
pub const REL_STEP: i32 = 127;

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

fn split_axis(delta: i32) -> Vec<i8> {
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
        let xs = split_axis(dx);
        let ys = split_axis(dy);
        let count = xs.len().max(ys.len()).max(1);
        let mut packets = Vec::with_capacity(count);
        for index in 0..count {
            let step_x = xs.get(index).copied().unwrap_or(0);
            let step_y = ys.get(index).copied().unwrap_or(0);
            let step_wheel = if index == 0 { wheel } else { 0 };
            packets.push(build_mouse_rel(self.buttons, step_x, step_y, step_wheel)?);
        }
        Ok(packets)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openterface_core::input::checksum;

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
}
