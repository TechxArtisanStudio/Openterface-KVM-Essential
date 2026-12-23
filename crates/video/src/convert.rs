//! Pure-Rust pixel conversion from capture layouts to render-ready frames.
//!
//! YCbCr conversions use the limited-range BT.601 coefficients with 8-bit
//! integer fixed-point arithmetic (matching the common libyuv "YUV to RGB"
//! constants) so the output is deterministic across platforms.

use crate::format::{Frame, FrameFormat, PixelFormat, VideoError};

/// Convert one raw capture buffer (YUY2, NV12 or BGRA) into `target`.
///
/// MJPEG frames are compressed and must go through
/// [`crate::decode::decode_mjpeg`] instead.
pub fn convert_frame(
    source_format: PixelFormat,
    source: &[u8],
    width: u32,
    height: u32,
    target: FrameFormat,
) -> Result<Vec<u8>, VideoError> {
    match source_format {
        PixelFormat::Yuy2 => convert_yuy2(source, width, height, target),
        PixelFormat::Nv12 => convert_nv12(source, width, height, target),
        PixelFormat::Bgra => convert_bgra(source, width, height, target),
        PixelFormat::Mjpeg => Err(VideoError::UnsupportedFormat),
    }
}

/// Convert a decoded [`Frame`] into tightly packed RGBA8 pixels.
pub fn frame_to_rgba(frame: &Frame) -> Result<Vec<u8>, VideoError> {
    let mut out = Vec::new();
    frame_to_rgba_into(
        frame.format,
        &frame.data,
        frame.width,
        frame.height,
        &mut out,
    )?;
    Ok(out)
}

/// Convert pixel data in `format` into tightly packed RGBA8 written to `out`.
///
/// `out` is cleared first and its capacity reused. Bgra8 keeps the source
/// alpha; Rgb24 gets opaque alpha (`255`).
pub fn frame_to_rgba_into(
    format: FrameFormat,
    data: &[u8],
    width: u32,
    height: u32,
    out: &mut Vec<u8>,
) -> Result<(), VideoError> {
    check_non_zero(width, height)?;
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(format.bytes_per_pixel()))
        .ok_or_else(|| VideoError::InvalidFrame("frame dimensions overflow".to_string()))?;
    if data.len() != expected {
        return Err(VideoError::InvalidFrame(format!(
            "{format:?} frame buffer is {} bytes, expected {expected}",
            data.len()
        )));
    }
    out.clear();
    match format {
        FrameFormat::Rgba8 => out.extend_from_slice(data),
        FrameFormat::Bgra8 => {
            out.resize(data.len(), 0);
            for (dst, src) in out.chunks_exact_mut(4).zip(data.chunks_exact(4)) {
                dst[0] = src[2];
                dst[1] = src[1];
                dst[2] = src[0];
                dst[3] = src[3];
            }
        }
        FrameFormat::Rgb24 => {
            let out_len = data.len() / 3 * 4;
            out.resize(out_len, 0);
            for (dst, src) in out.chunks_exact_mut(4).zip(data.chunks_exact(3)) {
                dst[0] = src[0];
                dst[1] = src[1];
                dst[2] = src[2];
                dst[3] = 255;
            }
        }
    }
    Ok(())
}

/// Convert packed YUY2 (YCbCr 4:2:2, `Y0 U Y1 V`) into `target`.
///
/// The width must be even because chroma is shared by horizontal pixel pairs.
pub fn convert_yuy2(
    source: &[u8],
    width: u32,
    height: u32,
    target: FrameFormat,
) -> Result<Vec<u8>, VideoError> {
    check_non_zero(width, height)?;
    if width % 2 != 0 {
        return Err(VideoError::InvalidFrame(format!(
            "YUY2 requires an even width, got {width}"
        )));
    }
    let w = width as usize;
    let h = height as usize;
    check_size("YUY2", source.len(), w * h * 2)?;

    let bpp = target.bytes_per_pixel();
    let mut out = vec![0u8; w * h * bpp];
    let mut dst = 0usize;
    for row in 0..h {
        let row_src = &source[row * w * 2..(row + 1) * w * 2];
        for pair in row_src.chunks_exact(4) {
            let cb = pair[1];
            let cr = pair[3];
            write_pixel(&mut out, dst, target, ycbcr_to_rgb(pair[0], cb, cr));
            dst += bpp;
            write_pixel(&mut out, dst, target, ycbcr_to_rgb(pair[2], cb, cr));
            dst += bpp;
        }
    }
    Ok(out)
}

/// Convert NV12 (`Y` plane followed by interleaved `CbCr` plane) into `target`.
///
/// Width and height must be even because chroma is subsampled 2x2.
pub fn convert_nv12(
    source: &[u8],
    width: u32,
    height: u32,
    target: FrameFormat,
) -> Result<Vec<u8>, VideoError> {
    check_non_zero(width, height)?;
    if width % 2 != 0 || height % 2 != 0 {
        return Err(VideoError::InvalidFrame(format!(
            "NV12 requires even dimensions, got {width}x{height}"
        )));
    }
    let w = width as usize;
    let h = height as usize;
    let luma_len = w * h;
    check_size("NV12", source.len(), luma_len + luma_len / 2)?;

    let bpp = target.bytes_per_pixel();
    let mut out = vec![0u8; luma_len * bpp];
    let (luma, chroma) = source.split_at(luma_len);
    let mut dst = 0usize;
    for row in 0..h {
        let luma_row = &luma[row * w..(row + 1) * w];
        let chroma_row = &chroma[(row / 2) * w..(row / 2 + 1) * w];
        for pair in 0..w / 2 {
            let cb = chroma_row[pair * 2];
            let cr = chroma_row[pair * 2 + 1];
            write_pixel(
                &mut out,
                dst,
                target,
                ycbcr_to_rgb(luma_row[pair * 2], cb, cr),
            );
            dst += bpp;
            write_pixel(
                &mut out,
                dst,
                target,
                ycbcr_to_rgb(luma_row[pair * 2 + 1], cb, cr),
            );
            dst += bpp;
        }
    }
    Ok(out)
}

/// Convert packed BGRA8 into `target` (channel swap, optional alpha drop).
pub fn convert_bgra(
    source: &[u8],
    width: u32,
    height: u32,
    target: FrameFormat,
) -> Result<Vec<u8>, VideoError> {
    check_non_zero(width, height)?;
    let pixels = width as usize * height as usize;
    check_size("BGRA", source.len(), pixels * 4)?;
    convert_bgra_strided(source, width, height, width as usize * 4, target)
}

/// Convert packed BGRA8 with a row stride into `target`.
///
/// `bytes_per_row` may be larger than `width * 4` (for example
/// `CVPixelBufferGetBytesPerRow` pads rows); padding bytes are skipped so the
/// output is tightly packed.
pub fn convert_bgra_strided(
    source: &[u8],
    width: u32,
    height: u32,
    bytes_per_row: usize,
    target: FrameFormat,
) -> Result<Vec<u8>, VideoError> {
    check_non_zero(width, height)?;
    let w = width as usize;
    let h = height as usize;
    let row_bytes = w
        .checked_mul(4)
        .ok_or_else(|| VideoError::InvalidFrame("BGRA row size overflow".to_string()))?;
    if bytes_per_row < row_bytes {
        return Err(VideoError::InvalidFrame(format!(
            "bytes per row {bytes_per_row} is smaller than {row_bytes} for width {width}"
        )));
    }
    let required = bytes_per_row
        .checked_mul(h)
        .ok_or_else(|| VideoError::InvalidFrame("BGRA buffer size overflow".to_string()))?;
    if source.len() < required {
        return Err(VideoError::InvalidFrame(format!(
            "BGRA strided buffer is {} bytes, expected at least {required}",
            source.len()
        )));
    }

    let bpp = target.bytes_per_pixel();
    let mut out = vec![0u8; w * h * bpp];
    for row in 0..h {
        let src_start = row * bytes_per_row;
        let src_row = &source[src_start..src_start + row_bytes];
        let dst_row = &mut out[row * w * bpp..(row + 1) * w * bpp];
        match target {
            FrameFormat::Bgra8 => dst_row.copy_from_slice(src_row),
            FrameFormat::Rgba8 => {
                for (dst, src) in dst_row.chunks_exact_mut(4).zip(src_row.chunks_exact(4)) {
                    dst[0] = src[2];
                    dst[1] = src[1];
                    dst[2] = src[0];
                    dst[3] = src[3];
                }
            }
            FrameFormat::Rgb24 => {
                for (dst, src) in dst_row.chunks_exact_mut(3).zip(src_row.chunks_exact(4)) {
                    dst[0] = src[2];
                    dst[1] = src[1];
                    dst[2] = src[0];
                }
            }
        }
    }
    Ok(out)
}

/// Apply the fixed-point limited-range BT.601 YCbCr to RGB matrix.
#[inline]
pub fn ycbcr_to_rgb(y: u8, cb: u8, cr: u8) -> [u8; 3] {
    let y = (y as i32 - 16).max(0) * 298;
    let cb = cb as i32 - 128;
    let cr = cr as i32 - 128;
    let r = (y + 409 * cr + 128) >> 8;
    let g = (y - 100 * cb - 208 * cr + 128) >> 8;
    let b = (y + 516 * cb + 128) >> 8;
    [clamp_u8(r), clamp_u8(g), clamp_u8(b)]
}

#[inline]
fn clamp_u8(value: i32) -> u8 {
    value.clamp(0, 255) as u8
}

#[inline]
fn write_pixel(out: &mut [u8], offset: usize, target: FrameFormat, rgb: [u8; 3]) {
    match target {
        FrameFormat::Rgba8 => {
            out[offset] = rgb[0];
            out[offset + 1] = rgb[1];
            out[offset + 2] = rgb[2];
            out[offset + 3] = 255;
        }
        FrameFormat::Bgra8 => {
            out[offset] = rgb[2];
            out[offset + 1] = rgb[1];
            out[offset + 2] = rgb[0];
            out[offset + 3] = 255;
        }
        FrameFormat::Rgb24 => {
            out[offset] = rgb[0];
            out[offset + 1] = rgb[1];
            out[offset + 2] = rgb[2];
        }
    }
}

fn check_non_zero(width: u32, height: u32) -> Result<(), VideoError> {
    if width == 0 || height == 0 {
        return Err(VideoError::InvalidFrame(format!(
            "frame dimensions must be non-zero, got {width}x{height}"
        )));
    }
    Ok(())
}

fn check_size(name: &str, actual: usize, expected: usize) -> Result<(), VideoError> {
    if actual != expected {
        return Err(VideoError::InvalidFrame(format!(
            "{name} buffer is {actual} bytes, expected {expected}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RED: [u8; 3] = [255, 0, 0];
    const GREEN: [u8; 3] = [0, 255, 1];
    const BLUE: [u8; 3] = [0, 0, 255];
    const WHITE: [u8; 3] = [255, 255, 255];
    const BLACK: [u8; 3] = [0, 0, 0];

    #[test]
    fn ycbcr_reference_colors() {
        // Limited-range BT.601 reference triples.
        assert_eq!(ycbcr_to_rgb(16, 128, 128), BLACK);
        assert_eq!(ycbcr_to_rgb(235, 128, 128), WHITE);
        assert_eq!(ycbcr_to_rgb(81, 90, 240), RED);
        assert_eq!(ycbcr_to_rgb(145, 54, 34), GREEN);
        assert_eq!(ycbcr_to_rgb(41, 240, 110), BLUE);
        // Mid grey lands on the standard 130 level.
        assert_eq!(ycbcr_to_rgb(128, 128, 128), [130, 130, 130]);
        // Out-of-gamut combinations clamp instead of wrapping.
        assert_eq!(ycbcr_to_rgb(235, 240, 240), [255, 120, 255]);
    }

    #[test]
    fn yuy2_converts_known_pixels_to_rgba() {
        // 4x2: top row all red (Y=81, Cb=90, Cr=240),
        // bottom row all blue (Y=41, Cb=240, Cr=110).
        let source = [
            // row 0: (Y0 U Y1 V) repeated twice
            81, 90, 81, 240, 81, 90, 81, 240, // row 1
            41, 240, 41, 110, 41, 240, 41, 110,
        ];
        let rgba = convert_yuy2(&source, 4, 2, FrameFormat::Rgba8).unwrap();
        assert_eq!(rgba.len(), 4 * 2 * 4);
        for pixel in rgba.chunks_exact(4).take(4) {
            assert_eq!(pixel, &[RED[0], RED[1], RED[2], 255]);
        }
        for pixel in rgba.chunks_exact(4).skip(4) {
            assert_eq!(pixel, &[BLUE[0], BLUE[1], BLUE[2], 255]);
        }

        // BGRA swaps red/blue channels and RGB24 drops alpha.
        let bgra = convert_yuy2(&source, 4, 2, FrameFormat::Bgra8).unwrap();
        assert_eq!(&bgra[0..4], &[0, 0, 255, 255]);
        let rgb = convert_yuy2(&source, 4, 2, FrameFormat::Rgb24).unwrap();
        assert_eq!(&rgb[0..3], &RED);
        assert_eq!(&rgb[4 * 3..4 * 3 + 3], &BLUE);
    }

    #[test]
    fn nv12_converts_known_pixels_to_rgba() {
        // 4x2: luma pairs 81 (row0 cols 0-1, row1 cols 0-1) and
        // 41 for cols 2-3; chroma plane has one row covering both rows.
        let luma = [81u8, 81, 41, 41, 81, 81, 41, 41];
        let uv = [90u8, 240, 240, 110];
        let mut source = Vec::from(luma);
        source.extend_from_slice(&uv);
        let rgba = convert_nv12(&source, 4, 2, FrameFormat::Rgba8).unwrap();
        for row in 0..2 {
            for (col, expected) in [RED, RED, BLUE, BLUE].iter().enumerate() {
                let offset = (row * 4 + col) * 4;
                assert_eq!(
                    &rgba[offset..offset + 4],
                    &[expected[0], expected[1], expected[2], 255],
                    "row {row} col {col}"
                );
            }
        }

        // Uniform white NV12 frame.
        let white = [235u8, 235, 235, 235, 128, 128];
        let rgb = convert_nv12(&white, 2, 2, FrameFormat::Rgb24).unwrap();
        assert_eq!(rgb, vec![255u8; 12]);
    }

    #[test]
    fn bgra_swaps_channels_and_drops_alpha_for_rgb24() {
        // 2x1 pixels: BGRA (10,20,30,40), (1,2,3,4).
        let source = [10u8, 20, 30, 40, 1, 2, 3, 4];
        assert_eq!(
            convert_bgra(&source, 2, 1, FrameFormat::Rgba8).unwrap(),
            vec![30, 20, 10, 40, 3, 2, 1, 4]
        );
        assert_eq!(
            convert_bgra(&source, 2, 1, FrameFormat::Bgra8).unwrap(),
            source
        );
        assert_eq!(
            convert_bgra(&source, 2, 1, FrameFormat::Rgb24).unwrap(),
            vec![30, 20, 10, 3, 2, 1]
        );
    }

    #[test]
    fn strided_bgra_skips_row_padding() {
        // 2x2 BGRA with 12-byte rows (4 bytes of padding per row).
        let source = [
            10, 20, 30, 40, 1, 2, 3, 4, 0xAA, 0xAA, 0xAA, 0xAA, // row 0 + padding
            50, 60, 70, 80, 5, 6, 7, 8, 0xBB, 0xBB, 0xBB, 0xBB, // row 1 + padding
        ];
        assert_eq!(
            convert_bgra_strided(&source, 2, 2, 12, FrameFormat::Rgba8).unwrap(),
            vec![30, 20, 10, 40, 3, 2, 1, 4, 70, 60, 50, 80, 7, 6, 5, 8]
        );
        assert_eq!(
            convert_bgra_strided(&source, 2, 2, 12, FrameFormat::Rgb24).unwrap(),
            vec![30, 20, 10, 3, 2, 1, 70, 60, 50, 7, 6, 5]
        );
        assert_eq!(
            convert_bgra_strided(&source, 2, 2, 12, FrameFormat::Bgra8).unwrap(),
            vec![10, 20, 30, 40, 1, 2, 3, 4, 50, 60, 70, 80, 5, 6, 7, 8]
        );
    }

    #[test]
    fn strided_bgra_rejects_short_stride_and_truncated_buffer() {
        assert!(matches!(
            convert_bgra_strided(&[0u8; 16], 2, 2, 4, FrameFormat::Rgba8),
            Err(VideoError::InvalidFrame(_))
        ));
        assert!(matches!(
            convert_bgra_strided(&[0u8; 23], 2, 2, 12, FrameFormat::Rgba8),
            Err(VideoError::InvalidFrame(_))
        ));
        assert!(matches!(
            convert_bgra_strided(&[], 0, 1, 0, FrameFormat::Rgba8),
            Err(VideoError::InvalidFrame(_))
        ));
    }

    #[test]
    fn convert_frame_dispatches_and_rejects_mjpeg() {
        let yuy2 = [81u8, 90, 81, 240];
        let via_dispatch =
            convert_frame(PixelFormat::Yuy2, &yuy2, 2, 1, FrameFormat::Rgba8).unwrap();
        assert_eq!(via_dispatch, vec![255, 0, 0, 255, 255, 0, 0, 255]);
        assert_eq!(
            convert_frame(PixelFormat::Mjpeg, &yuy2, 2, 1, FrameFormat::Rgba8),
            Err(VideoError::UnsupportedFormat)
        );
    }

    #[test]
    fn frame_to_rgba_converts_all_frame_formats() {
        let rgba = Frame::new(1, 1, 1, FrameFormat::Rgba8, vec![1, 2, 3, 4]);
        assert_eq!(frame_to_rgba(&rgba).unwrap(), vec![1, 2, 3, 4]);

        let bgra = Frame::new(1, 1, 1, FrameFormat::Bgra8, vec![30, 20, 10, 255]);
        assert_eq!(frame_to_rgba(&bgra).unwrap(), vec![10, 20, 30, 255]);

        let rgb24 = Frame::new(1, 2, 1, FrameFormat::Rgb24, vec![1, 2, 3, 4, 5, 6]);
        assert_eq!(
            frame_to_rgba(&rgb24).unwrap(),
            vec![1, 2, 3, 255, 4, 5, 6, 255]
        );

        let mut scratch = vec![9u8; 8];
        frame_to_rgba_into(FrameFormat::Bgra8, &[30, 20, 10, 40], 1, 1, &mut scratch).unwrap();
        assert_eq!(scratch, vec![10, 20, 30, 40]);

        let bad = Frame::new(1, 2, 2, FrameFormat::Rgb24, vec![0; 5]);
        assert!(matches!(
            frame_to_rgba(&bad),
            Err(VideoError::InvalidFrame(_))
        ));
    }

    #[test]
    fn invalid_sizes_and_odd_dimensions_are_rejected() {
        // YUY2: odd width.
        assert!(matches!(
            convert_yuy2(&[0u8; 6], 3, 1, FrameFormat::Rgba8),
            Err(VideoError::InvalidFrame(_))
        ));
        // YUY2: wrong length.
        assert!(matches!(
            convert_yuy2(&[0u8; 3], 2, 1, FrameFormat::Rgba8),
            Err(VideoError::InvalidFrame(_))
        ));
        // NV12: odd height and truncated buffer.
        assert!(matches!(
            convert_nv12(&[0u8; 6], 2, 1, FrameFormat::Rgba8),
            Err(VideoError::InvalidFrame(_))
        ));
        assert!(matches!(
            convert_nv12(&[0u8; 5], 2, 2, FrameFormat::Rgba8),
            Err(VideoError::InvalidFrame(_))
        ));
        // BGRA: truncated and zero-sized.
        assert!(matches!(
            convert_bgra(&[0u8; 3], 1, 1, FrameFormat::Rgba8),
            Err(VideoError::InvalidFrame(_))
        ));
        assert!(matches!(
            convert_bgra(&[], 0, 0, FrameFormat::Rgba8),
            Err(VideoError::InvalidFrame(_))
        ));
    }
}
