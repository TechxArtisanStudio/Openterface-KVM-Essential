//! Video formats, frames, errors and negotiation rules.

/// Pixel layout of a capture format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelFormat {
    Mjpeg,
    Yuy2,
    Nv12,
    Bgra,
}

impl PixelFormat {
    pub fn label(self) -> &'static str {
        match self {
            PixelFormat::Mjpeg => "MJPEG",
            PixelFormat::Yuy2 => "YUY2",
            PixelFormat::Nv12 => "NV12",
            PixelFormat::Bgra => "BGRA",
        }
    }
}

/// One capture format advertised by a video device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VideoFormat {
    pub width: u32,
    pub height: u32,
    /// Frame rate in thousandths (30000 = 30 fps).
    pub fps_milli: u32,
    pub pixel_format: PixelFormat,
}

impl VideoFormat {
    pub const fn new(width: u32, height: u32, fps_milli: u32, pixel_format: PixelFormat) -> Self {
        Self {
            width,
            height,
            fps_milli,
            pixel_format,
        }
    }

    pub fn fps(self) -> f32 {
        self.fps_milli as f32 / 1000.0
    }
}

impl std::fmt::Display for VideoFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}x{}@{:.3} {}",
            self.width,
            self.height,
            self.fps(),
            self.pixel_format.label()
        )
    }
}

/// Negotiation priority list shared by all platforms: 60/50 fps variants come
/// first for smooth pointer motion (KVM-GO HDMI input is typically 1080p60),
/// then 30 fps; MJPEG is preferred per tier for lower USB bandwidth, with
/// YUY2/NV12/BGRA fallbacks.
pub fn default_preferences() -> Vec<VideoFormat> {
    vec![
        VideoFormat::new(1920, 1080, 60_000, PixelFormat::Mjpeg),
        VideoFormat::new(1920, 1080, 50_000, PixelFormat::Mjpeg),
        VideoFormat::new(1920, 1080, 30_000, PixelFormat::Mjpeg),
        VideoFormat::new(1280, 720, 60_000, PixelFormat::Mjpeg),
        VideoFormat::new(1280, 720, 50_000, PixelFormat::Mjpeg),
        VideoFormat::new(1280, 720, 30_000, PixelFormat::Mjpeg),
        VideoFormat::new(1920, 1080, 60_000, PixelFormat::Yuy2),
        VideoFormat::new(1920, 1080, 50_000, PixelFormat::Yuy2),
        VideoFormat::new(1920, 1080, 30_000, PixelFormat::Yuy2),
        VideoFormat::new(1280, 720, 60_000, PixelFormat::Yuy2),
        VideoFormat::new(1280, 720, 50_000, PixelFormat::Yuy2),
        VideoFormat::new(1280, 720, 30_000, PixelFormat::Yuy2),
        VideoFormat::new(1920, 1080, 60_000, PixelFormat::Nv12),
        VideoFormat::new(1920, 1080, 50_000, PixelFormat::Nv12),
        VideoFormat::new(1920, 1080, 30_000, PixelFormat::Nv12),
        VideoFormat::new(1920, 1080, 60_000, PixelFormat::Bgra),
        VideoFormat::new(1920, 1080, 50_000, PixelFormat::Bgra),
        VideoFormat::new(1920, 1080, 30_000, PixelFormat::Bgra),
    ]
}

/// Pick the first preference that is present in `available`.
pub fn negotiate_format(
    available: &[VideoFormat],
    preferences: &[VideoFormat],
) -> Option<VideoFormat> {
    preferences
        .iter()
        .copied()
        .find(|preferred| available.contains(preferred))
}

/// Pick a format using the driver's preferred format when supported, otherwise
/// fall back to [`default_preferences`].
pub fn select_format(
    preferred: Option<VideoFormat>,
    available: &[VideoFormat],
) -> Option<VideoFormat> {
    if let Some(preferred) = preferred {
        if available.contains(&preferred) {
            return Some(preferred);
        }
    }
    let preferences = default_preferences();
    negotiate_format(available, &preferences)
}

/// Pixel layout of a decoded frame ready for rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FrameFormat {
    Rgba8,
    Bgra8,
    Rgb24,
}

impl FrameFormat {
    pub fn bytes_per_pixel(self) -> usize {
        match self {
            FrameFormat::Rgba8 | FrameFormat::Bgra8 => 4,
            FrameFormat::Rgb24 => 3,
        }
    }
}

/// Decoded frame passed from the capture thread to the UI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub sequence: u64,
    pub width: u32,
    pub height: u32,
    pub format: FrameFormat,
    pub data: Vec<u8>,
}

impl Frame {
    pub fn new(sequence: u64, width: u32, height: u32, format: FrameFormat, data: Vec<u8>) -> Self {
        Self {
            sequence,
            width,
            height,
            format,
            data,
        }
    }

    pub fn expected_len(width: u32, height: u32, format: FrameFormat) -> usize {
        width as usize * height as usize * format.bytes_per_pixel()
    }
}

/// Video capture errors mapped from native backends.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VideoError {
    #[error("device not found")]
    NotFound,
    #[error("permission denied")]
    PermissionDenied,
    #[error("device busy")]
    Busy,
    #[error("device disconnected")]
    Disconnected,
    #[error("frame timeout")]
    Timeout,
    #[error("unsupported format")]
    UnsupportedFormat,
    #[error("source not started")]
    NotStarted,
    #[error("decode error: {0}")]
    Decode(String),
    #[error("invalid frame: {0}")]
    InvalidFrame(String),
    #[error("backend error: {0}")]
    Backend(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mjpeg(w: u32, h: u32) -> VideoFormat {
        VideoFormat::new(w, h, 30_000, PixelFormat::Mjpeg)
    }

    fn yuy2(w: u32, h: u32) -> VideoFormat {
        VideoFormat::new(w, h, 30_000, PixelFormat::Yuy2)
    }

    fn nv12(w: u32, h: u32) -> VideoFormat {
        VideoFormat::new(w, h, 30_000, PixelFormat::Nv12)
    }

    #[test]
    fn negotiation_decision_table() {
        let preferences = default_preferences();

        // Full set selects MJPEG 1080p30.
        let available = vec![
            nv12(1920, 1080),
            mjpeg(1280, 720),
            mjpeg(1920, 1080),
            yuy2(1920, 1080),
        ];
        assert_eq!(
            negotiate_format(&available, &preferences),
            Some(mjpeg(1920, 1080))
        );

        // Without MJPEG 1080p30 falls back to MJPEG 720p30.
        let available = vec![nv12(1920, 1080), yuy2(1920, 1080), mjpeg(1280, 720)];
        assert_eq!(
            negotiate_format(&available, &preferences),
            Some(mjpeg(1280, 720))
        );

        // Without any MJPEG falls back to YUY2 1080p30.
        let available = vec![nv12(1920, 1080), yuy2(1920, 1080)];
        assert_eq!(
            negotiate_format(&available, &preferences),
            Some(yuy2(1920, 1080))
        );

        // Only NV12 1080p30 remains.
        let available = vec![nv12(1920, 1080)];
        assert_eq!(
            negotiate_format(&available, &preferences),
            Some(nv12(1920, 1080))
        );

        // 60 fps wins over 30 fps when the camera advertises both.
        let available = vec![
            VideoFormat::new(1920, 1080, 30_000, PixelFormat::Mjpeg),
            VideoFormat::new(1920, 1080, 60_000, PixelFormat::Mjpeg),
        ];
        assert_eq!(
            negotiate_format(&available, &preferences),
            Some(VideoFormat::new(1920, 1080, 60_000, PixelFormat::Mjpeg))
        );

        // Odd formats not in the preference list are rejected.
        let available = vec![mjpeg(800, 600)];
        assert_eq!(negotiate_format(&available, &preferences), None);
        assert_eq!(negotiate_format(&[], &preferences), None);
    }

    #[test]
    fn preferred_format_wins_when_supported() {
        let driver_preferred = mjpeg(1280, 720);
        let available = vec![mjpeg(1920, 1080), mjpeg(1280, 720)];
        assert_eq!(
            select_format(Some(driver_preferred), &available),
            Some(driver_preferred)
        );

        let unsupported_preferred = mjpeg(640, 480);
        assert_eq!(
            select_format(Some(unsupported_preferred), &available),
            Some(mjpeg(1920, 1080))
        );

        assert_eq!(select_format(None, &available), Some(mjpeg(1920, 1080)));
    }

    #[test]
    fn frame_sizes_match_format() {
        assert_eq!(Frame::expected_len(4, 2, FrameFormat::Rgba8), 32);
        assert_eq!(Frame::expected_len(4, 2, FrameFormat::Rgb24), 24);
        assert_eq!(
            Frame::expected_len(1920, 1080, FrameFormat::Bgra8),
            1920 * 1080 * 4
        );
    }
}
