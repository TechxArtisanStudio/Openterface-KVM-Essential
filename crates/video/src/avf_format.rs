//! Pure mapping between AVFoundation raw format descriptors and [`VideoFormat`].
//!
//! Kept free of Objective-C so the decision logic can be unit tested on every
//! host.

use crate::format::{PixelFormat, VideoFormat};

/// `kCVPixelFormatType_422YpCbCr8_yuvs` ('yuvs') — packed YUY2.
pub const FOURCC_YUY2: u32 = u32::from_be_bytes(*b"yuvs");
/// `kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange` ('420v') — NV12.
pub const FOURCC_NV12_VIDEO_RANGE: u32 = u32::from_be_bytes(*b"420v");
/// `kCVPixelFormatType_420YpCbCr8BiPlanarFullRange` ('420f') — NV12.
pub const FOURCC_NV12_FULL_RANGE: u32 = u32::from_be_bytes(*b"420f");
/// `kCVPixelFormatType_32BGRA` ('BGRA').
pub const FOURCC_BGRA: u32 = u32::from_be_bytes(*b"BGRA");

/// AVFoundation reports rates like 30.00048 or 29.97 for nominal integer rates.
const FPS_TOLERANCE: f64 = 0.05;

/// Integer frame rates exposed for negotiation within each advertised range.
const CANDIDATE_FPS: &[u32] = &[15, 24, 25, 30, 48, 50, 60, 120, 144, 240];

/// One `AVFrameRateRange` exposed by an `AVCaptureDeviceFormat`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AvfFormatRange {
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub min_fps: f64,
    pub max_fps: f64,
}

impl AvfFormatRange {
    pub fn new(width: u32, height: u32, fourcc: u32, min_fps: f64, max_fps: f64) -> Self {
        Self {
            width,
            height,
            fourcc,
            min_fps,
            max_fps,
        }
    }

    fn low_high(&self) -> (f64, f64) {
        (
            self.min_fps.min(self.max_fps).max(0.0),
            self.max_fps.max(self.min_fps),
        )
    }
}

/// Map an AVFoundation media subtype to a pixel layout we can negotiate.
pub fn pixel_format_for_fourcc(fourcc: u32) -> Option<PixelFormat> {
    match fourcc {
        FOURCC_YUY2 => Some(PixelFormat::Yuy2),
        FOURCC_NV12_VIDEO_RANGE | FOURCC_NV12_FULL_RANGE => Some(PixelFormat::Nv12),
        FOURCC_BGRA => Some(PixelFormat::Bgra),
        _ => None,
    }
}

/// True when `fps` is covered by `[min_fps, max_fps]` within tolerance.
pub fn fps_supported(min_fps: f64, max_fps: f64, fps: f64) -> bool {
    if !min_fps.is_finite() || !max_fps.is_finite() || !fps.is_finite() || fps <= 0.0 {
        return false;
    }
    let low = min_fps.min(max_fps).max(0.0);
    let high = max_fps.max(min_fps);
    fps >= low - FPS_TOLERANCE && fps <= high + FPS_TOLERANCE
}

/// Expand raw AVFoundation format ranges into the deduplicated format list
/// offered to [`crate::select_format`].
///
/// Ranges are expanded into common integer frame rates (15/24/25/30/48/50/60/
/// 120/144/240) that fall inside the range; unusual ranges advertise their
/// rounded maximum rate instead. Unsupported fourcc values are skipped.
pub fn formats_from_ranges(ranges: &[AvfFormatRange]) -> Vec<VideoFormat> {
    let mut formats: Vec<VideoFormat> = Vec::new();
    for range in ranges {
        let Some(pixel_format) = pixel_format_for_fourcc(range.fourcc) else {
            continue;
        };
        if range.width == 0 || range.height == 0 {
            continue;
        }
        if !range.min_fps.is_finite() || !range.max_fps.is_finite() {
            continue;
        }
        let (low, high) = range.low_high();
        if high <= 0.0 {
            continue;
        }
        let mut added = false;
        for &candidate in CANDIDATE_FPS {
            let fps = candidate as f64;
            if fps >= low - FPS_TOLERANCE && fps <= high + FPS_TOLERANCE {
                let format =
                    VideoFormat::new(range.width, range.height, candidate * 1000, pixel_format);
                if !formats.contains(&format) {
                    formats.push(format);
                }
                added = true;
            }
        }
        if !added {
            let fps_milli = ((high * 1000.0).round() as u32).max(1);
            let format = VideoFormat::new(range.width, range.height, fps_milli, pixel_format);
            if !formats.contains(&format) {
                formats.push(format);
            }
        }
    }
    formats.sort_by(|a, b| {
        b.width
            .cmp(&a.width)
            .then_with(|| b.height.cmp(&a.height))
            .then_with(|| a.pixel_format.label().cmp(b.pixel_format.label()))
            .then_with(|| b.fps_milli.cmp(&a.fps_milli))
    });
    formats
}

/// Find the raw device range that can serve `format` so it can be passed back
/// to `op_avf_capture_start`.
pub fn select_range_for_format(
    ranges: &[AvfFormatRange],
    format: VideoFormat,
) -> Option<AvfFormatRange> {
    let fps = format.fps_milli as f64 / 1000.0;
    ranges.iter().copied().find(|range| {
        range.width == format.width
            && range.height == format.height
            && pixel_format_for_fourcc(range.fourcc) == Some(format.pixel_format)
            && fps_supported(range.min_fps, range.max_fps, fps)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::{negotiate_format, select_format, PixelFormat};

    /// Ranges mirroring a KVM-GO (MS2130S) enumerated through AVFoundation:
    /// only `yuvs` (YUY2) and `420v` (NV12) are exposed, no MJPEG.
    fn kvm_go_ranges() -> Vec<AvfFormatRange> {
        vec![
            AvfFormatRange::new(1920, 1080, FOURCC_YUY2, 60.0, 60.0),
            AvfFormatRange::new(1920, 1080, FOURCC_YUY2, 50.0, 50.0),
            AvfFormatRange::new(1920, 1080, FOURCC_YUY2, 30.00048, 30.00048),
            AvfFormatRange::new(1920, 1080, FOURCC_YUY2, 25.0, 25.0),
            AvfFormatRange::new(1920, 1080, FOURCC_NV12_VIDEO_RANGE, 240.0, 240.0),
            AvfFormatRange::new(1920, 1080, FOURCC_NV12_VIDEO_RANGE, 30.0, 30.0),
            AvfFormatRange::new(1920, 1080, FOURCC_NV12_VIDEO_RANGE, 30.0, 30.0),
            AvfFormatRange::new(1280, 720, FOURCC_YUY2, 30.0, 30.0),
            // Formats the host does not consume are filtered out.
            AvfFormatRange::new(1920, 1080, u32::from_be_bytes(*b"2vuy"), 30.0, 30.0),
            AvfFormatRange::new(640, 480, u32::from_be_bytes(*b"jpeg"), 30.0, 30.0),
        ]
    }

    #[test]
    fn expands_dedups_sorts_and_filters_ranges() {
        let formats = formats_from_ranges(&kvm_go_ranges());
        let expected = vec![
            VideoFormat::new(1920, 1080, 240_000, PixelFormat::Nv12),
            VideoFormat::new(1920, 1080, 60_000, PixelFormat::Yuy2),
            VideoFormat::new(1920, 1080, 50_000, PixelFormat::Yuy2),
            VideoFormat::new(1920, 1080, 30_000, PixelFormat::Yuy2),
            VideoFormat::new(1920, 1080, 30_000, PixelFormat::Nv12),
            VideoFormat::new(1920, 1080, 25_000, PixelFormat::Yuy2),
            VideoFormat::new(1280, 720, 30_000, PixelFormat::Yuy2),
        ];
        assert_eq!(formats.len(), expected.len());
        for format in &expected {
            assert!(formats.contains(format), "missing {format}");
        }
        // No unsupported fourcc leaked in and duplicates were removed.
        assert!(formats
            .iter()
            .all(|format| matches!(format.pixel_format, PixelFormat::Yuy2 | PixelFormat::Nv12)));
        let mut deduped = formats.clone();
        deduped.dedup();
        assert_eq!(deduped, formats);
    }

    #[test]
    fn negotiation_prefers_yuy2_1080p60_on_macos_without_mjpeg() {
        let formats = formats_from_ranges(&kvm_go_ranges());
        // MJPEG preferences are unavailable on macOS, so YUY2 1080p60 wins
        // over 50/30/25 fps for smooth preview motion.
        assert_eq!(
            select_format(None, &formats),
            Some(VideoFormat::new(1920, 1080, 60_000, PixelFormat::Yuy2))
        );
        let prefs = crate::default_preferences();
        assert_eq!(
            negotiate_format(&formats, &prefs),
            Some(VideoFormat::new(1920, 1080, 60_000, PixelFormat::Yuy2))
        );

        // Without YUY2 ranges, NV12 1080p30 is chosen (the only advertised
        // NV12 rate covered by the shared preference table).
        let nv12_only: Vec<AvfFormatRange> = kvm_go_ranges()
            .into_iter()
            .filter(|range| pixel_format_for_fourcc(range.fourcc) == Some(PixelFormat::Nv12))
            .collect();
        let formats = formats_from_ranges(&nv12_only);
        assert_eq!(
            select_format(None, &formats),
            Some(VideoFormat::new(1920, 1080, 30_000, PixelFormat::Nv12))
        );
    }

    #[test]
    fn continuous_ranges_expand_to_common_rates() {
        let ranges = vec![AvfFormatRange::new(
            1280,
            720,
            FOURCC_NV12_FULL_RANGE,
            5.0,
            30.0,
        )];
        let formats = formats_from_ranges(&ranges);
        assert_eq!(
            formats,
            vec![
                VideoFormat::new(1280, 720, 30_000, PixelFormat::Nv12),
                VideoFormat::new(1280, 720, 25_000, PixelFormat::Nv12),
                VideoFormat::new(1280, 720, 24_000, PixelFormat::Nv12),
                VideoFormat::new(1280, 720, 15_000, PixelFormat::Nv12),
            ]
        );
    }

    #[test]
    fn unusual_or_inverted_ranges_are_normalized() {
        // Non-integer rate below the candidate list advertises its max rate.
        let ranges = vec![AvfFormatRange::new(640, 480, FOURCC_YUY2, 7.0, 7.5)];
        assert_eq!(
            formats_from_ranges(&ranges),
            vec![VideoFormat::new(640, 480, 7_500, PixelFormat::Yuy2)]
        );

        // Inverted min/max order is normalized to [29.97, 30.0].
        let inverted = vec![AvfFormatRange::new(640, 480, FOURCC_BGRA, 30.0, 29.97)];
        assert_eq!(
            formats_from_ranges(&inverted),
            vec![VideoFormat::new(640, 480, 30_000, PixelFormat::Bgra)]
        );

        // Degenerate rows are ignored.
        let bad = vec![
            AvfFormatRange::new(0, 480, FOURCC_YUY2, 30.0, 30.0),
            AvfFormatRange::new(640, 0, FOURCC_YUY2, 30.0, 30.0),
            AvfFormatRange::new(640, 480, FOURCC_BGRA, 0.0, 0.0),
            AvfFormatRange::new(640, 480, FOURCC_BGRA, f64::NAN, 30.0),
        ];
        assert!(formats_from_ranges(&bad).is_empty());
    }

    #[test]
    fn selects_matching_range_for_negotiated_format() {
        let ranges = kvm_go_ranges();
        let yuy2_30 = VideoFormat::new(1920, 1080, 30_000, PixelFormat::Yuy2);
        let range = select_range_for_format(&ranges, yuy2_30).expect("range");
        assert_eq!(range.fourcc, FOURCC_YUY2);
        assert!((range.max_fps - 30.00048).abs() < 1e-6);

        let nv12_30 = VideoFormat::new(1920, 1080, 30_000, PixelFormat::Nv12);
        let range = select_range_for_format(&ranges, nv12_30).expect("range");
        assert_eq!(range.fourcc, FOURCC_NV12_VIDEO_RANGE);

        // Unsupported resolution / fps / pixel format finds nothing.
        assert_eq!(
            select_range_for_format(
                &ranges,
                VideoFormat::new(1920, 1080, 29_000, PixelFormat::Yuy2)
            ),
            None
        );
        assert_eq!(
            select_range_for_format(
                &ranges,
                VideoFormat::new(1920, 1080, 30_000, PixelFormat::Mjpeg)
            ),
            None
        );
        assert_eq!(
            select_range_for_format(
                &ranges,
                VideoFormat::new(800, 600, 30_000, PixelFormat::Yuy2)
            ),
            None
        );
    }
}
