//! MJPEG decoding into render-ready frames using `zune-jpeg`.

use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;

use crate::format::{Frame, FrameFormat, VideoError};

/// A decoded picture before it is assigned a pipeline sequence number.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub format: FrameFormat,
    pub data: Vec<u8>,
}

impl DecodedImage {
    pub fn into_frame(self, sequence: u64) -> Frame {
        Frame::new(sequence, self.width, self.height, self.format, self.data)
    }
}

/// Decode one JPEG payload (a single MJPEG frame) into `target` pixel layout.
pub fn decode_mjpeg(jpeg: &[u8], target: FrameFormat) -> Result<DecodedImage, VideoError> {
    if jpeg.is_empty() {
        return Err(VideoError::Decode("empty MJPEG payload".to_string()));
    }
    let options = DecoderOptions::default().jpeg_set_out_colorspace(color_space(target));
    let mut decoder = JpegDecoder::new_with_options(ZCursor::new(jpeg), options);
    let data = decoder
        .decode()
        .map_err(|error| VideoError::Decode(error.to_string()))?;
    let (width, height) = decoder.output_dimensions().ok_or_else(|| {
        VideoError::Decode("decoder did not report output dimensions".to_string())
    })?;
    let width = u32::try_from(width)
        .map_err(|_| VideoError::Decode(format!("invalid decoded width {width}")))?;
    let height = u32::try_from(height)
        .map_err(|_| VideoError::Decode(format!("invalid decoded height {height}")))?;
    let expected = Frame::expected_len(width, height, target);
    if data.len() != expected {
        return Err(VideoError::Decode(format!(
            "decoded payload is {} bytes, expected {expected} for {width}x{height}",
            data.len()
        )));
    }
    Ok(DecodedImage {
        width,
        height,
        format: target,
        data,
    })
}

/// Decode one JPEG payload directly into a [`Frame`] with `sequence`.
pub fn decode_mjpeg_frame(
    jpeg: &[u8],
    target: FrameFormat,
    sequence: u64,
) -> Result<Frame, VideoError> {
    Ok(decode_mjpeg(jpeg, target)?.into_frame(sequence))
}

fn color_space(target: FrameFormat) -> ColorSpace {
    match target {
        FrameFormat::Rgba8 => ColorSpace::RGBA,
        FrameFormat::Bgra8 => ColorSpace::BGRA,
        FrameFormat::Rgb24 => ColorSpace::RGB,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 24x16 four-quadrant JPEG fixture: red / green on the top row, blue /
    // white on the bottom row (see tests/fixtures/quadrants_24x16.jpg).
    const QUADRANTS: &[u8] = include_bytes!("../tests/fixtures/quadrants_24x16.jpg");

    /// Read one pixel in RGB order regardless of the frame's channel order.
    fn sample_pixel(frame: &DecodedImage, x: usize, y: usize) -> [u8; 3] {
        let bpp = frame.format.bytes_per_pixel();
        let offset = (y * frame.width as usize + x) * bpp;
        let channel_order = &frame.data[offset..offset + 3];
        match frame.format {
            FrameFormat::Bgra8 => [channel_order[2], channel_order[1], channel_order[0]],
            FrameFormat::Rgba8 | FrameFormat::Rgb24 => {
                [channel_order[0], channel_order[1], channel_order[2]]
            }
        }
    }

    fn assert_close(actual: [u8; 3], expected: [u8; 3], context: &str) {
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert!(
                (*a as i32 - *e as i32).abs() <= 24,
                "{context}: expected {expected:?}, got {actual:?}"
            );
        }
    }

    fn assert_quadrants(frame: &DecodedImage) {
        // Centres of the four 12x8 quadrants; a non-square fixture also
        // catches width/height swaps.
        assert_close(sample_pixel(frame, 6, 4), [220, 30, 30], "top-left red");
        assert_close(sample_pixel(frame, 18, 4), [30, 200, 30], "top-right green");
        assert_close(
            sample_pixel(frame, 6, 12),
            [30, 30, 220],
            "bottom-left blue",
        );
        assert_close(
            sample_pixel(frame, 18, 12),
            [230, 230, 230],
            "bottom-right white",
        );
    }

    #[test]
    fn decodes_fixture_to_rgba_with_expected_dimensions_and_colors() {
        let image = decode_mjpeg(QUADRANTS, FrameFormat::Rgba8).unwrap();
        assert_eq!((image.width, image.height), (24, 16));
        assert_eq!(image.format, FrameFormat::Rgba8);
        assert_eq!(image.data.len(), 24 * 16 * 4);
        assert!(image.data.chunks_exact(4).all(|pixel| pixel[3] == 255));
        assert_quadrants(&image);
    }

    #[test]
    fn decodes_bgra_and_rgb24_consistently() {
        let rgba = decode_mjpeg(QUADRANTS, FrameFormat::Rgba8).unwrap();
        let bgra = decode_mjpeg(QUADRANTS, FrameFormat::Bgra8).unwrap();
        assert_eq!(bgra.data.len(), 24 * 16 * 4);
        assert_quadrants(&bgra);
        assert!(bgra.data.chunks_exact(4).all(|pixel| pixel[3] == 255));
        // BGRA must be the exact channel swap of the RGBA decode.
        for (rgba_pixel, bgra_pixel) in rgba.data.chunks_exact(4).zip(bgra.data.chunks_exact(4)) {
            assert_eq!(
                bgra_pixel,
                &[rgba_pixel[2], rgba_pixel[1], rgba_pixel[0], rgba_pixel[3]]
            );
        }

        let rgb = decode_mjpeg(QUADRANTS, FrameFormat::Rgb24).unwrap();
        assert_eq!(rgb.data.len(), 24 * 16 * 3);
        assert_quadrants(&rgb);
        for (rgba_pixel, rgb_pixel) in rgba.data.chunks_exact(4).zip(rgb.data.chunks_exact(3)) {
            assert_eq!(rgb_pixel, &rgba_pixel[0..3]);
        }
    }

    #[test]
    fn into_frame_assigns_sequence() {
        let frame = decode_mjpeg_frame(QUADRANTS, FrameFormat::Rgba8, 42).unwrap();
        assert_eq!(frame.sequence, 42);
        assert_eq!((frame.width, frame.height), (24, 16));
        assert_eq!(frame.format, FrameFormat::Rgba8);
        assert_eq!(
            frame.data.len(),
            Frame::expected_len(24, 16, FrameFormat::Rgba8)
        );
    }

    #[test]
    fn invalid_payloads_map_to_decode_errors() {
        assert!(matches!(
            decode_mjpeg(&[], FrameFormat::Rgba8),
            Err(VideoError::Decode(message)) if message.contains("empty")
        ));
        assert!(matches!(
            decode_mjpeg(b"not a jpeg at all", FrameFormat::Rgba8),
            Err(VideoError::Decode(_))
        ));
        // Truncated fixture: header survives but entropy data is cut off.
        let truncated = &QUADRANTS[..QUADRANTS.len() / 2];
        assert!(matches!(
            decode_mjpeg(truncated, FrameFormat::Rgba8),
            Err(VideoError::Decode(_))
        ));
    }
}
