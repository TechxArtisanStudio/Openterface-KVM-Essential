//! Aspect-ratio preserving layout for displaying video frames.

/// Axis-aligned rectangle in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, width: f32, height: f32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(&self) -> f32 {
        self.x + self.width
    }

    pub fn bottom(&self) -> f32 {
        self.y + self.height
    }
}

/// Fit a `source_width x source_height` frame inside the viewport, preserving
/// aspect ratio and centering it; the remaining area is black bars
/// (letterbox for wide frames, pillarbox for tall frames).
///
/// Returns `None` when a source dimension is zero or the viewport size is not
/// finite/positive.
pub fn letterbox(
    source_width: u32,
    source_height: u32,
    viewport_width: f32,
    viewport_height: f32,
) -> Option<Rect> {
    if source_width == 0 || source_height == 0 {
        return None;
    }
    if !viewport_width.is_finite()
        || !viewport_height.is_finite()
        || viewport_width <= 0.0
        || viewport_height <= 0.0
    {
        return None;
    }
    let source_width = source_width as f32;
    let source_height = source_height as f32;
    let scale = (viewport_width / source_width).min(viewport_height / source_height);
    let width = source_width * scale;
    let height = source_height * scale;
    Some(Rect {
        x: (viewport_width - width) * 0.5,
        y: (viewport_height - height) * 0.5,
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_rect(actual: Rect, expected: Rect) {
        let eps = 1e-3;
        assert!(
            (actual.x - expected.x).abs() < eps
                && (actual.y - expected.y).abs() < eps
                && (actual.width - expected.width).abs() < eps
                && (actual.height - expected.height).abs() < eps,
            "expected {expected:?}, got {actual:?}"
        );
    }

    #[test]
    fn matching_aspect_ratio_fills_the_viewport() {
        assert_rect(
            letterbox(1920, 1080, 1280.0, 720.0).unwrap(),
            Rect::new(0.0, 0.0, 1280.0, 720.0),
        );
        assert_rect(
            letterbox(1920, 1080, 320.0, 180.0).unwrap(),
            Rect::new(0.0, 0.0, 320.0, 180.0),
        );
    }

    #[test]
    fn wide_frame_gets_letterbox_bars_top_and_bottom() {
        assert_rect(
            letterbox(1920, 1080, 800.0, 800.0).unwrap(),
            Rect::new(0.0, 175.0, 800.0, 450.0),
        );
    }

    #[test]
    fn tall_frame_gets_pillarbox_bars_left_and_right() {
        assert_rect(
            letterbox(1080, 1920, 1000.0, 500.0).unwrap(),
            Rect::new(359.375, 0.0, 281.25, 500.0),
        );
    }

    #[test]
    fn small_viewport_scales_down_without_overflow() {
        let rect = letterbox(1920, 1080, 400.0, 100.0).unwrap();
        assert_rect(rect, Rect::new(111.111, 0.0, 177.778, 100.0));
        assert!(rect.x >= 0.0 && rect.y >= 0.0);
        assert!(rect.right() <= 400.0 + 1e-3);
        assert!(rect.bottom() <= 100.0 + 1e-3);
    }

    #[test]
    fn invalid_sizes_return_none() {
        assert_eq!(letterbox(0, 1080, 800.0, 600.0), None);
        assert_eq!(letterbox(1920, 0, 800.0, 600.0), None);
        assert_eq!(letterbox(1920, 1080, 0.0, 600.0), None);
        assert_eq!(letterbox(1920, 1080, 800.0, -1.0), None);
        assert_eq!(letterbox(1920, 1080, f32::NAN, 600.0), None);
        assert_eq!(letterbox(1920, 1080, 800.0, f32::INFINITY), None);
    }
}
