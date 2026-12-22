//! Screenshot encoding from decoded video frames.
//!
//! A [`SnapshotRequest`] describes the output format (PNG/JPEG), JPEG quality,
//! optional video-pixel crop region and an optional maximum width. Encoding
//! converts any [`FrameFormat`] (RGBA8, BGRA8 or RGB24), crops, scales down
//! proportionally and writes a complete image file into memory.

use std::time::Duration;

use image::codecs::jpeg::JpegEncoder;
use image::codecs::png::PngEncoder;
use image::imageops::FilterType;
use image::{ExtendedColorType, ImageEncoder};

use crate::convert::frame_to_rgba_into;
use crate::format::{Frame, VideoError};

/// Default JPEG quality used when callers do not specify one.
pub const DEFAULT_JPEG_QUALITY: u8 = 85;
/// Upper bound for `max_width` to guard against nonsense requests.
pub const MAX_SNAPSHOT_MAX_WIDTH: u32 = 16_384;

/// Output image format for screenshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SnapshotFormat {
    #[default]
    Png,
    Jpeg,
}

impl SnapshotFormat {
    /// MIME type reported in MCP `image` content.
    pub fn mime(self) -> &'static str {
        match self {
            SnapshotFormat::Png => "image/png",
            SnapshotFormat::Jpeg => "image/jpeg",
        }
    }

    /// File extension without the leading dot.
    pub fn extension(self) -> &'static str {
        match self {
            SnapshotFormat::Png => "png",
            SnapshotFormat::Jpeg => "jpg",
        }
    }

    /// Lower-case format name used in JSON metadata.
    pub fn label(self) -> &'static str {
        match self {
            SnapshotFormat::Png => "png",
            SnapshotFormat::Jpeg => "jpeg",
        }
    }

    /// Parse `png` / `jpeg` / `jpg` case-insensitively.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "png" => Some(SnapshotFormat::Png),
            "jpeg" | "jpg" => Some(SnapshotFormat::Jpeg),
            _ => None,
        }
    }
}

/// Rectangle in source video pixels (`x`, `y` from the top-left corner).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SnapshotRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Parameters for [`encode_snapshot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRequest {
    pub format: SnapshotFormat,
    /// JPEG quality (1-100); ignored for PNG.
    pub quality: u8,
    /// Optional crop rectangle in source video pixels.
    pub region: Option<SnapshotRegion>,
    /// Optional maximum output width; never upscales.
    pub max_width: Option<u32>,
}

impl Default for SnapshotRequest {
    fn default() -> Self {
        Self {
            format: SnapshotFormat::Png,
            quality: DEFAULT_JPEG_QUALITY,
            region: None,
            max_width: None,
        }
    }
}

impl SnapshotRequest {
    pub fn png() -> Self {
        Self::default()
    }

    pub fn jpeg(quality: u8) -> Self {
        Self {
            format: SnapshotFormat::Jpeg,
            quality,
            ..Self::default()
        }
    }

    pub fn with_region(mut self, region: SnapshotRegion) -> Self {
        self.region = Some(region);
        self
    }

    pub fn with_max_width(mut self, max_width: u32) -> Self {
        self.max_width = Some(max_width);
        self
    }
}

/// Encoded screenshot plus metadata about the source frame and output size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub bytes: Vec<u8>,
    pub format: SnapshotFormat,
    pub mime: &'static str,
    /// Output image width in pixels.
    pub width: u32,
    /// Output image height in pixels.
    pub height: u32,
    /// Width of the source video frame (before crop/scale).
    pub source_width: u32,
    /// Height of the source video frame (before crop/scale).
    pub source_height: u32,
    /// Sequence number of the captured frame.
    pub sequence: u64,
    /// Age of the frame when it was captured, when known.
    pub age_ms: Option<u64>,
}

impl Snapshot {
    /// Horizontal output scale relative to the full video frame.
    pub fn scale(&self) -> f32 {
        if self.source_width == 0 {
            0.0
        } else {
            self.width as f32 / self.source_width as f32
        }
    }
}

/// Screenshot encoding failures.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SnapshotError {
    #[error("invalid frame: {0}")]
    InvalidFrame(String),
    #[error("invalid region: {0}")]
    InvalidRegion(String),
    #[error("invalid JPEG quality {0}: expected 1-100")]
    InvalidQuality(u8),
    #[error("invalid max_width {0}: expected 1-{MAX_SNAPSHOT_MAX_WIDTH}")]
    InvalidMaxWidth(u32),
    #[error("encode error: {0}")]
    Encode(String),
}

impl From<VideoError> for SnapshotError {
    fn from(error: VideoError) -> Self {
        match error {
            VideoError::InvalidFrame(message) => SnapshotError::InvalidFrame(message),
            other => SnapshotError::Encode(other.to_string()),
        }
    }
}

/// Encode `frame` into a PNG or JPEG image according to `request`.
pub fn encode_snapshot(
    frame: &Frame,
    request: &SnapshotRequest,
) -> Result<Snapshot, SnapshotError> {
    let source_width = frame.width;
    let source_height = frame.height;
    if source_width == 0 || source_height == 0 {
        return Err(SnapshotError::InvalidFrame(format!(
            "frame dimensions must be non-zero, got {source_width}x{source_height}"
        )));
    }
    if request.format == SnapshotFormat::Jpeg && !(1..=100).contains(&request.quality) {
        return Err(SnapshotError::InvalidQuality(request.quality));
    }
    if let Some(max_width) = request.max_width {
        if max_width == 0 || max_width > MAX_SNAPSHOT_MAX_WIDTH {
            return Err(SnapshotError::InvalidMaxWidth(max_width));
        }
    }
    let region = resolve_region(source_width, source_height, request.region)?;

    let mut full_rgba = Vec::new();
    frame_to_rgba_into(
        frame.format,
        &frame.data,
        source_width,
        source_height,
        &mut full_rgba,
    )?;

    let full_frame = region.x == 0
        && region.y == 0
        && region.width == source_width
        && region.height == source_height;
    let cropped = if full_frame {
        full_rgba
    } else {
        crop_rgba(&full_rgba, source_width, region)
    };

    let (out_width, out_height) = target_dimensions(region.width, region.height, request.max_width);
    let rgba = if (out_width, out_height) != (region.width, region.height) {
        let image =
            image::RgbaImage::from_raw(region.width, region.height, cropped).ok_or_else(|| {
                SnapshotError::InvalidFrame("cropped buffer size mismatch".to_string())
            })?;
        image::imageops::resize(&image, out_width, out_height, FilterType::Triangle).into_raw()
    } else {
        cropped
    };

    let bytes = match request.format {
        SnapshotFormat::Png => encode_png(&rgba, out_width, out_height)?,
        SnapshotFormat::Jpeg => encode_jpeg(&rgba, out_width, out_height, request.quality)?,
    };

    Ok(Snapshot {
        bytes,
        format: request.format,
        mime: request.format.mime(),
        width: out_width,
        height: out_height,
        source_width,
        source_height,
        sequence: frame.sequence,
        age_ms: None,
    })
}

/// Encode `frame` and record how old the frame was when requested.
pub fn encode_snapshot_with_age(
    frame: &Frame,
    age: Option<Duration>,
    request: &SnapshotRequest,
) -> Result<Snapshot, SnapshotError> {
    let mut snapshot = encode_snapshot(frame, request)?;
    snapshot.age_ms = age.map(|age| age.as_millis() as u64);
    Ok(snapshot)
}

fn resolve_region(
    source_width: u32,
    source_height: u32,
    region: Option<SnapshotRegion>,
) -> Result<SnapshotRegion, SnapshotError> {
    let Some(region) = region else {
        return Ok(SnapshotRegion {
            x: 0,
            y: 0,
            width: source_width,
            height: source_height,
        });
    };
    if region.width == 0 || region.height == 0 {
        return Err(SnapshotError::InvalidRegion(format!(
            "region width and height must be non-zero, got {}x{}",
            region.width, region.height
        )));
    }
    let x_end = region
        .x
        .checked_add(region.width)
        .ok_or_else(|| SnapshotError::InvalidRegion("region x + width overflows".to_string()))?;
    let y_end = region
        .y
        .checked_add(region.height)
        .ok_or_else(|| SnapshotError::InvalidRegion("region y + height overflows".to_string()))?;
    if x_end > source_width || y_end > source_height {
        return Err(SnapshotError::InvalidRegion(format!(
            "region {}x{}+{}+{} exceeds frame {}x{}",
            region.width, region.height, region.x, region.y, source_width, source_height
        )));
    }
    Ok(region)
}

fn crop_rgba(rgba: &[u8], source_width: u32, region: SnapshotRegion) -> Vec<u8> {
    let src_w = source_width as usize;
    let w = region.width as usize;
    let h = region.height as usize;
    let mut out = vec![0u8; w * h * 4];
    for row in 0..h {
        let src_start = ((region.y as usize + row) * src_w + region.x as usize) * 4;
        let dst_start = row * w * 4;
        out[dst_start..dst_start + w * 4].copy_from_slice(&rgba[src_start..src_start + w * 4]);
    }
    out
}

fn target_dimensions(width: u32, height: u32, max_width: Option<u32>) -> (u32, u32) {
    match max_width {
        Some(max) if width > max => {
            let scaled = ((u64::from(height) * u64::from(max) + u64::from(width) / 2)
                / u64::from(width))
            .max(1) as u32;
            (max, scaled.min(height))
        }
        _ => (width, height),
    }
}

fn encode_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>, SnapshotError> {
    let mut bytes = Vec::new();
    PngEncoder::new(&mut bytes)
        .write_image(rgba, width, height, ExtendedColorType::Rgba8)
        .map_err(|error| SnapshotError::Encode(error.to_string()))?;
    Ok(bytes)
}

fn encode_jpeg(
    rgba: &[u8],
    width: u32,
    height: u32,
    quality: u8,
) -> Result<Vec<u8>, SnapshotError> {
    let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
    for pixel in rgba.chunks_exact(4) {
        rgb.extend_from_slice(&pixel[..3]);
    }
    let mut bytes = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut bytes, quality);
    encoder
        .encode(&rgb, width, height, ExtendedColorType::Rgb8)
        .map_err(|error| SnapshotError::Encode(error.to_string()))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::FrameFormat;

    /// 4x2 BGRA frame where pixel (x, y) has R = 10 + x * 20, G = 20 + y * 30,
    /// B = 100 + x + y and alpha 255.
    fn bgra_frame() -> Frame {
        let (w, h) = (4u32, 2u32);
        let mut data = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let r = 10 + x * 20;
                let g = 20 + y * 30;
                let b = 100 + x + y;
                data.extend_from_slice(&[b as u8, g as u8, r as u8, 255]);
            }
        }
        Frame::new(7, w, h, FrameFormat::Bgra8, data)
    }

    fn rgb_frame() -> Frame {
        Frame::new(3, 2, 1, FrameFormat::Rgb24, vec![255, 0, 0, 0, 255, 0])
    }

    fn decode(bytes: &[u8]) -> image::RgbaImage {
        image::load_from_memory(bytes)
            .expect("encoded snapshot decodes")
            .into_rgba8()
    }

    #[test]
    fn png_round_trips_bgra_frame_exactly() {
        let frame = bgra_frame();
        let snapshot = encode_snapshot(&frame, &SnapshotRequest::png()).unwrap();
        assert_eq!(snapshot.format, SnapshotFormat::Png);
        assert_eq!(snapshot.mime, "image/png");
        assert_eq!((snapshot.width, snapshot.height), (4, 2));
        assert_eq!((snapshot.source_width, snapshot.source_height), (4, 2));
        assert_eq!(snapshot.sequence, 7);
        assert_eq!(snapshot.age_ms, None);
        assert_eq!(
            &snapshot.bytes[..8],
            &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
        );
        assert!((snapshot.scale() - 1.0).abs() < f32::EPSILON);

        let decoded = decode(&snapshot.bytes);
        assert_eq!(decoded.dimensions(), (4, 2));
        for y in 0..2u32 {
            for x in 0..4u32 {
                let pixel = decoded.get_pixel(x, y).0;
                assert_eq!(
                    pixel,
                    [
                        (10 + x * 20) as u8,
                        (20 + y * 30) as u8,
                        (100 + x + y) as u8,
                        255
                    ],
                    "pixel ({x},{y})"
                );
            }
        }
    }

    #[test]
    fn jpeg_encodes_rgb24_with_magic_and_quality_bounds() {
        let frame = rgb_frame();
        let snapshot = encode_snapshot(&frame, &SnapshotRequest::jpeg(90)).unwrap();
        assert_eq!(snapshot.format, SnapshotFormat::Jpeg);
        assert_eq!(snapshot.mime, "image/jpeg");
        assert_eq!((snapshot.width, snapshot.height), (2, 1));
        assert_eq!(snapshot.format.extension(), "jpg");
        assert_eq!(&snapshot.bytes[..3], &[0xFF, 0xD8, 0xFF]);
        let decoded = decode(&snapshot.bytes);
        assert_eq!(decoded.dimensions(), (2, 1));
        // Red and green survive JPEG within a reasonable tolerance.
        let red = decoded.get_pixel(0, 0).0;
        assert!(
            red[0] > 200 && red[1] < 60 && red[2] < 60,
            "red pixel {red:?}"
        );
        let green = decoded.get_pixel(1, 0).0;
        assert!(green[1] > 200 && green[0] < 60, "green pixel {green:?}");

        assert_eq!(
            encode_snapshot(&frame, &SnapshotRequest::jpeg(0)),
            Err(SnapshotError::InvalidQuality(0))
        );
        assert_eq!(
            encode_snapshot(&frame, &SnapshotRequest::jpeg(101)),
            Err(SnapshotError::InvalidQuality(101))
        );
        // Quality is ignored for PNG.
        assert!(encode_snapshot(&frame, &SnapshotRequest::png()).is_ok());
    }

    #[test]
    fn region_crop_returns_exact_source_pixels() {
        let frame = bgra_frame();
        let request = SnapshotRequest::png().with_region(SnapshotRegion {
            x: 1,
            y: 0,
            width: 2,
            height: 2,
        });
        let snapshot = encode_snapshot(&frame, &request).unwrap();
        assert_eq!((snapshot.width, snapshot.height), (2, 2));
        assert_eq!((snapshot.source_width, snapshot.source_height), (4, 2));
        assert!((snapshot.scale() - 0.5).abs() < 0.001);
        let decoded = decode(&snapshot.bytes);
        assert_eq!(decoded.dimensions(), (2, 2));
        for row in 0..2u32 {
            for col in 0..2u32 {
                let src_x = col + 1;
                let expected = [
                    (10 + src_x * 20) as u8,
                    (20 + row * 30) as u8,
                    (100 + src_x + row) as u8,
                    255,
                ];
                assert_eq!(decoded.get_pixel(col, row).0, expected);
            }
        }
    }

    #[test]
    fn max_width_scales_down_proportionally_without_upscaling() {
        let frame = bgra_frame();
        let scaled = encode_snapshot(&frame, &SnapshotRequest::png().with_max_width(2)).unwrap();
        assert_eq!((scaled.width, scaled.height), (2, 1));
        assert_eq!((scaled.source_width, scaled.source_height), (4, 2));
        assert_eq!(decode(&scaled.bytes).dimensions(), (2, 1));
        assert!((scaled.scale() - 0.5).abs() < 0.001);

        // Rounding keeps at least one pixel row for very wide crops.
        let tall = Frame::new(1, 5, 3, FrameFormat::Rgba8, vec![0u8; 5 * 3 * 4]);
        let rounded = encode_snapshot(&tall, &SnapshotRequest::png().with_max_width(3)).unwrap();
        assert_eq!((rounded.width, rounded.height), (3, 2));

        // A wider limit than the source never upscales.
        let unchanged =
            encode_snapshot(&frame, &SnapshotRequest::png().with_max_width(100)).unwrap();
        assert_eq!((unchanged.width, unchanged.height), (4, 2));

        // Scaling applies after cropping.
        let cropped = encode_snapshot(
            &frame,
            &SnapshotRequest::png()
                .with_region(SnapshotRegion {
                    x: 0,
                    y: 0,
                    width: 4,
                    height: 2,
                })
                .with_max_width(2),
        )
        .unwrap();
        assert_eq!((cropped.width, cropped.height), (2, 1));
    }

    #[test]
    fn invalid_regions_dimensions_and_limits_are_rejected() {
        let frame = bgra_frame();
        for region in [
            SnapshotRegion {
                x: 0,
                y: 0,
                width: 0,
                height: 1,
            },
            SnapshotRegion {
                x: 0,
                y: 0,
                width: 1,
                height: 0,
            },
            SnapshotRegion {
                x: 3,
                y: 0,
                width: 2,
                height: 1,
            },
            SnapshotRegion {
                x: 0,
                y: 1,
                width: 1,
                height: 2,
            },
            SnapshotRegion {
                x: u32::MAX,
                y: 0,
                width: 2,
                height: 1,
            },
        ] {
            let request = SnapshotRequest::png().with_region(region);
            assert!(
                matches!(
                    encode_snapshot(&frame, &request),
                    Err(SnapshotError::InvalidRegion(_))
                ),
                "region {region:?} should be rejected"
            );
        }
        assert_eq!(
            encode_snapshot(&frame, &SnapshotRequest::png().with_max_width(0)),
            Err(SnapshotError::InvalidMaxWidth(0))
        );
        assert_eq!(
            encode_snapshot(
                &frame,
                &SnapshotRequest::png().with_max_width(MAX_SNAPSHOT_MAX_WIDTH + 1)
            ),
            Err(SnapshotError::InvalidMaxWidth(MAX_SNAPSHOT_MAX_WIDTH + 1))
        );

        let empty = Frame::new(1, 0, 2, FrameFormat::Rgba8, Vec::new());
        assert!(matches!(
            encode_snapshot(&empty, &SnapshotRequest::png()),
            Err(SnapshotError::InvalidFrame(_))
        ));
        let truncated = Frame::new(1, 2, 2, FrameFormat::Rgba8, vec![0; 3]);
        assert!(matches!(
            encode_snapshot(&truncated, &SnapshotRequest::png()),
            Err(SnapshotError::InvalidFrame(_))
        ));
    }

    #[test]
    fn snapshot_with_age_reports_frame_age_and_format_parsing() {
        let frame = rgb_frame();
        let snapshot = encode_snapshot_with_age(
            &frame,
            Some(Duration::from_millis(42)),
            &SnapshotRequest::png(),
        )
        .unwrap();
        assert_eq!(snapshot.age_ms, Some(42));
        assert_eq!(SnapshotFormat::parse("PNG"), Some(SnapshotFormat::Png));
        assert_eq!(SnapshotFormat::parse("jpg"), Some(SnapshotFormat::Jpeg));
        assert_eq!(SnapshotFormat::parse("jpeg"), Some(SnapshotFormat::Jpeg));
        assert_eq!(SnapshotFormat::parse("webp"), None);
        assert_eq!(SnapshotFormat::Png.label(), "png");
        assert_eq!(SnapshotFormat::Jpeg.label(), "jpeg");
    }
}
