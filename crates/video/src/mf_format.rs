//! Media Foundation media-type mapping and strided frame repacking.
//!
//! Pure logic (no Win32 calls) so the format decision table, stride handling
//! and validation can be unit tested on every platform.

use crate::format::{PixelFormat, VideoError, VideoFormat};

/// `MFVideoFormat_*` GUID Data1 values (little-endian FOURCC or D3D format).
pub const SUBTYPE_MJPG: u32 = 0x4750_4A4D;
pub const SUBTYPE_YUY2: u32 = 0x3259_5559;
pub const SUBTYPE_NV12: u32 = 0x3231_564E;
/// `MFVideoFormat_RGB32` (D3DFMT_X8R8G8B8, BGRA byte order with unused alpha).
pub const SUBTYPE_RGB32: u32 = 22;
/// `MFVideoFormat_ARGB32` (D3DFMT_A8R8G8B8, BGRA byte order).
pub const SUBTYPE_ARGB32: u32 = 21;

/// `MFVideoInterlace_Unknown` / `MFVideoInterlace_Progressive`.
const INTERLACE_UNKNOWN: u32 = 0;
const INTERLACE_PROGRESSIVE: u32 = 2;

/// Map an MF subtype Data1 value to a capture [`PixelFormat`].
pub fn pixel_format_for_subtype(subtype: u32) -> Option<PixelFormat> {
    match subtype {
        SUBTYPE_MJPG => Some(PixelFormat::Mjpeg),
        SUBTYPE_YUY2 => Some(PixelFormat::Yuy2),
        SUBTYPE_NV12 => Some(PixelFormat::Nv12),
        SUBTYPE_RGB32 | SUBTYPE_ARGB32 => Some(PixelFormat::Bgra),
        _ => None,
    }
}

/// Map a [`PixelFormat`] to the MF subtype Data1 value used when requesting it.
pub fn subtype_for_pixel_format(format: PixelFormat) -> Option<u32> {
    match format {
        PixelFormat::Mjpeg => Some(SUBTYPE_MJPG),
        PixelFormat::Yuy2 => Some(SUBTYPE_YUY2),
        PixelFormat::Nv12 => Some(SUBTYPE_NV12),
        PixelFormat::Bgra => Some(SUBTYPE_RGB32),
    }
}

/// Split `MF_MT_FRAME_SIZE` into `(width, height)`.
pub fn frame_size_parts(value: u64) -> (u32, u32) {
    (
        ((value >> 32) & 0xFFFF_FFFF) as u32,
        (value & 0xFFFF_FFFF) as u32,
    )
}

/// Split `MF_MT_FRAME_RATE` into `(numerator, denominator)`.
pub fn frame_rate_parts(value: u64) -> (u32, u32) {
    (
        ((value >> 32) & 0xFFFF_FFFF) as u32,
        (value & 0xFFFF_FFFF) as u32,
    )
}

/// Convert an MF frame-rate ratio into thousandths (rounded to nearest).
pub fn fps_milli_from_ratio(numerator: u32, denominator: u32) -> Option<u32> {
    if numerator == 0 || denominator == 0 {
        return None;
    }
    let scaled = (u64::from(numerator) * 1000) + u64::from(denominator) / 2;
    let fps = scaled / u64::from(denominator);
    if fps == 0 || fps > u64::from(u32::MAX) {
        None
    } else {
        Some(fps as u32)
    }
}

/// Parse one native MF video media type into a [`VideoFormat`].
///
/// Interlaced modes are rejected; unknown/progressive are accepted.
pub fn parse_mf_video_format(
    major_is_video: bool,
    subtype: u32,
    frame_size: u64,
    frame_rate: u64,
    interlace: u32,
) -> Option<VideoFormat> {
    if !major_is_video {
        return None;
    }
    if interlace != INTERLACE_PROGRESSIVE && interlace != INTERLACE_UNKNOWN {
        return None;
    }
    let pixel_format = pixel_format_for_subtype(subtype)?;
    let (width, height) = frame_size_parts(frame_size);
    if width == 0 || height == 0 {
        return None;
    }
    let (numerator, denominator) = frame_rate_parts(frame_rate);
    let fps_milli = fps_milli_from_ratio(numerator, denominator)?;
    Some(VideoFormat::new(width, height, fps_milli, pixel_format))
}

/// True when a native media type matches the requested [`VideoFormat`].
pub fn media_type_matches(
    format: VideoFormat,
    major_is_video: bool,
    subtype: u32,
    frame_size: u64,
    frame_rate: u64,
    interlace: u32,
) -> bool {
    parse_mf_video_format(major_is_video, subtype, frame_size, frame_rate, interlace)
        == Some(format)
}

/// Sort formats by resolution/format/fps and remove duplicates.
pub fn normalize_formats(mut formats: Vec<VideoFormat>) -> Vec<VideoFormat> {
    formats.sort_by_key(|format| {
        (
            format.width,
            format.height,
            format.pixel_format.label(),
            format.fps_milli,
        )
    });
    formats.dedup();
    formats
}

/// Repack rows with a possibly padded stride into tightly packed rows.
///
/// A negative stride indicates a bottom-up buffer; rows are reordered
/// top-down. `data` must contain whole rows at `abs(stride)` spacing.
fn pack_strided_rows(
    data: &[u8],
    row_bytes: usize,
    rows: usize,
    stride: i32,
) -> Result<Vec<u8>, VideoError> {
    if row_bytes == 0 || rows == 0 {
        return Err(VideoError::InvalidFrame("empty frame geometry".to_string()));
    }
    if stride == 0 {
        return Err(VideoError::InvalidFrame("zero frame stride".to_string()));
    }
    let abs_stride = stride.unsigned_abs() as usize;
    if abs_stride < row_bytes {
        return Err(VideoError::InvalidFrame(format!(
            "stride {stride} is smaller than row size {row_bytes}"
        )));
    }
    let required = abs_stride
        .checked_mul(rows - 1)
        .and_then(|value| value.checked_add(row_bytes))
        .ok_or_else(|| VideoError::InvalidFrame("strided frame size overflow".to_string()))?;
    if data.len() < required {
        return Err(VideoError::InvalidFrame(format!(
            "strided buffer is {} bytes, expected at least {required}",
            data.len()
        )));
    }
    let mut out = vec![0u8; row_bytes * rows];
    if stride > 0 {
        for row in 0..rows {
            let src = row * abs_stride;
            out[row * row_bytes..(row + 1) * row_bytes]
                .copy_from_slice(&data[src..src + row_bytes]);
        }
    } else {
        // Bottom-up: memory row 0 corresponds to the bottom output row.
        for row in 0..rows {
            let src = row * abs_stride;
            let dst_row = rows - 1 - row;
            out[dst_row * row_bytes..(dst_row + 1) * row_bytes]
                .copy_from_slice(&data[src..src + row_bytes]);
        }
    }
    Ok(out)
}

/// Repack packed YUY2 rows (width even) into tightly packed YUY2.
pub fn repack_yuy2(
    data: &[u8],
    width: u32,
    height: u32,
    stride: i32,
) -> Result<Vec<u8>, VideoError> {
    let row_bytes = usize::try_from(width)
        .ok()
        .and_then(|width| width.checked_mul(2))
        .ok_or_else(|| VideoError::InvalidFrame("YUY2 row size overflow".to_string()))?;
    let rows = height as usize;
    if data.len() == row_bytes * rows && stride.unsigned_abs() as usize == row_bytes {
        return Ok(data[..row_bytes * rows].to_vec());
    }
    pack_strided_rows(data, row_bytes, rows, stride)
}

/// Repack NV12 rows (Y plane + interleaved UV plane) into tightly packed NV12.
pub fn repack_nv12(
    data: &[u8],
    width: u32,
    height: u32,
    stride: i32,
) -> Result<Vec<u8>, VideoError> {
    let row_bytes = width as usize;
    let rows = height as usize;
    if rows == 0 || row_bytes == 0 || height % 2 != 0 {
        return Err(VideoError::InvalidFrame(format!(
            "NV12 requires even non-zero dimensions, got {width}x{height}"
        )));
    }
    if stride == 0 {
        return Err(VideoError::InvalidFrame("zero frame stride".to_string()));
    }
    let tight_y = row_bytes * rows;
    let tight_total = tight_y + tight_y / 2;
    if stride > 0 && data.len() == tight_total && stride as usize == row_bytes {
        return Ok(data[..tight_total].to_vec());
    }
    let abs_stride = stride.unsigned_abs() as usize;
    let y_required = abs_stride
        .checked_mul(rows - 1)
        .and_then(|value| value.checked_add(row_bytes))
        .ok_or_else(|| VideoError::InvalidFrame("NV12 Y plane overflow".to_string()))?;
    let uv_rows = rows / 2;
    let uv_offset = abs_stride
        .checked_mul(rows)
        .ok_or_else(|| VideoError::InvalidFrame("NV12 UV plane overflow".to_string()))?;
    let uv_required = uv_offset
        .checked_add(
            abs_stride
                .checked_mul(uv_rows - 1)
                .and_then(|value| value.checked_add(row_bytes))
                .ok_or_else(|| VideoError::InvalidFrame("NV12 UV plane overflow".to_string()))?,
        )
        .ok_or_else(|| VideoError::InvalidFrame("NV12 UV plane overflow".to_string()))?;
    if data.len() < uv_required {
        return Err(VideoError::InvalidFrame(format!(
            "NV12 strided buffer is {} bytes, expected at least {uv_required} (Y needs {y_required})",
            data.len()
        )));
    }
    let luma = pack_strided_rows(data, row_bytes, rows, stride)?;
    let chroma = pack_strided_rows(&data[uv_offset..], row_bytes, uv_rows, stride)?;
    let mut out = Vec::with_capacity(tight_total);
    out.extend_from_slice(&luma);
    out.extend_from_slice(&chroma);
    Ok(out)
}

/// Repack BGRA/RGB32 rows into tightly packed top-down BGRA.
pub fn repack_bgra(
    data: &[u8],
    width: u32,
    height: u32,
    stride: i32,
) -> Result<Vec<u8>, VideoError> {
    let row_bytes = width as usize * 4;
    let rows = height as usize;
    pack_strided_rows(data, row_bytes, rows, stride)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::convert::convert_frame;
    use crate::format::FrameFormat;

    #[test]
    fn maps_subtypes_both_ways() {
        assert_eq!(
            pixel_format_for_subtype(SUBTYPE_MJPG),
            Some(PixelFormat::Mjpeg)
        );
        assert_eq!(
            pixel_format_for_subtype(SUBTYPE_YUY2),
            Some(PixelFormat::Yuy2)
        );
        assert_eq!(
            pixel_format_for_subtype(SUBTYPE_NV12),
            Some(PixelFormat::Nv12)
        );
        assert_eq!(
            pixel_format_for_subtype(SUBTYPE_RGB32),
            Some(PixelFormat::Bgra)
        );
        assert_eq!(
            pixel_format_for_subtype(SUBTYPE_ARGB32),
            Some(PixelFormat::Bgra)
        );
        assert_eq!(pixel_format_for_subtype(0x1234_5678), None);
        for format in [
            PixelFormat::Mjpeg,
            PixelFormat::Yuy2,
            PixelFormat::Nv12,
            PixelFormat::Bgra,
        ] {
            let subtype = subtype_for_pixel_format(format).unwrap();
            assert_eq!(pixel_format_for_subtype(subtype), Some(format));
        }
    }

    #[test]
    fn parses_mf_media_type_fields() {
        let size = (1920u64 << 32) | 1080u64;
        let rate = (30000u64 << 32) | 1001u64;
        let format = parse_mf_video_format(true, SUBTYPE_MJPG, size, rate, INTERLACE_PROGRESSIVE)
            .expect("format");
        assert_eq!(format.width, 1920);
        assert_eq!(format.height, 1080);
        assert_eq!(format.pixel_format, PixelFormat::Mjpeg);
        assert_eq!(format.fps_milli, 29_970);
        assert!(media_type_matches(
            format,
            true,
            SUBTYPE_MJPG,
            size,
            rate,
            INTERLACE_PROGRESSIVE
        ));

        // Interlaced, non-video, zero-sized and unknown-subtype types are rejected.
        assert!(parse_mf_video_format(true, SUBTYPE_MJPG, size, rate, 1).is_none());
        assert!(parse_mf_video_format(false, SUBTYPE_MJPG, size, rate, 2).is_none());
        assert!(parse_mf_video_format(true, SUBTYPE_MJPG, 0, rate, 2).is_none());
        assert!(parse_mf_video_format(true, 0xDEAD, size, rate, 2).is_none());
        assert!(parse_mf_video_format(true, SUBTYPE_MJPG, size, 0, 2).is_none());
        // Unknown interlace mode is accepted (some drivers report 0).
        assert!(parse_mf_video_format(true, SUBTYPE_YUY2, size, rate, 0).is_some());
        assert_eq!(fps_milli_from_ratio(30000, 1001), Some(29_970));
        assert_eq!(fps_milli_from_ratio(60, 1), Some(60_000));
        assert_eq!(fps_milli_from_ratio(0, 1), None);
    }

    #[test]
    fn fps_rounding_boundaries() {
        assert_eq!(fps_milli_from_ratio(24000, 1001), Some(23_976));
        assert_eq!(fps_milli_from_ratio(2997, 100), Some(29_970));
        assert_eq!(fps_milli_from_ratio(1, 3), Some(333));
        assert_eq!(fps_milli_from_ratio(1, 2000), Some(1));
        assert_eq!(fps_milli_from_ratio(1, 3000), None);
        assert_eq!(fps_milli_from_ratio(1, 0), None);
        assert_eq!(frame_size_parts((1u64 << 32) | 1080), (1, 1080));
        assert_eq!(frame_size_parts(1080), (0, 1080));
        assert_eq!(frame_rate_parts((60 << 32) | 1), (60, 1));
    }

    #[test]
    fn fails_cleanly_for_truncated_or_zero_geometry() {
        assert!(repack_yuy2(&[], 2, 2, 4).is_err());
        assert!(repack_bgra(&[], 0, 2, 0).is_err());
        assert!(repack_nv12(&[], 0, 0, 2).is_err());
        // Odd NV12 height is rejected.
        assert!(repack_nv12(&[0u8; 12], 2, 3, 2).is_err());
        // Truncated YUY2/BGRA payloads are rejected.
        assert!(repack_yuy2(&[0u8; 3], 2, 2, 4).is_err());
        assert!(repack_bgra(&[0u8; 4], 2, 1, 8).is_err());
    }

    #[test]
    fn normalizes_format_list() {
        let formats = vec![
            VideoFormat::new(1280, 720, 30_000, PixelFormat::Yuy2),
            VideoFormat::new(1920, 1080, 30_000, PixelFormat::Mjpeg),
            VideoFormat::new(1280, 720, 30_000, PixelFormat::Yuy2),
        ];
        let normalized = normalize_formats(formats);
        assert_eq!(normalized.len(), 2);
        assert_eq!(normalized[0].width, 1280);
        assert_eq!(normalized[1].width, 1920);
    }

    #[test]
    fn repacks_yuy2_rows_with_padding() {
        // 2x2 YUY2: row size 4, padded stride 8.
        let mut data = vec![0u8; 16];
        data[0..4].copy_from_slice(&[1, 2, 3, 4]);
        data[8..12].copy_from_slice(&[5, 6, 7, 8]);
        let packed = repack_yuy2(&data, 2, 2, 8).expect("packed");
        assert_eq!(packed, vec![1, 2, 3, 4, 5, 6, 7, 8]);
        // Tight input passes through unchanged.
        let tight = vec![1, 2, 3, 4, 5, 6, 7, 8];
        assert_eq!(repack_yuy2(&tight, 2, 2, 4).unwrap(), tight);
        // Invalid stride/buffer size rejected.
        assert!(repack_yuy2(&data, 2, 2, 2).is_err());
        assert!(repack_yuy2(&data[..10], 2, 2, 8).is_err());
    }

    #[test]
    fn repacks_nv12_and_converts_to_rgba() {
        // 2x2 NV12: Y row 2 bytes, UV row 2 bytes; stride 4.
        let mut data = vec![0u8; 12];
        // Y plane: row0 at 0..2, row1 at 4..6.
        data[0] = 16;
        data[1] = 16;
        data[4] = 235;
        data[5] = 235;
        // UV plane starts at stride * height = 8: one row at 8..10.
        data[8] = 128;
        data[9] = 128;
        let packed = repack_nv12(&data, 2, 2, 4).expect("packed");
        assert_eq!(packed.len(), 6);
        let rgba = convert_frame(PixelFormat::Nv12, &packed, 2, 2, FrameFormat::Rgba8).unwrap();
        // Row 0 black-ish (Y=16), row 1 white-ish (Y=235).
        assert!(rgba[0] < 10 && rgba[4] < 10);
        assert!(rgba[8] > 245 && rgba[12] > 245);
        // Tight NV12 also handled.
        let tight = vec![16, 16, 235, 235, 128, 128];
        assert_eq!(repack_nv12(&tight, 2, 2, 2).unwrap(), tight);
        assert!(repack_nv12(&data, 2, 2, 1).is_err());
        assert!(repack_nv12(&data, 2, 2, 0).is_err());
        assert!(repack_nv12(&data, 2, 0, 4).is_err());

        // Bottom-up (negative stride): 2x4 NV12, Y rows bottom-up and UV rows bottom-up.
        // Memory layout: Y memory rows [row3,row2,row1,row0] then UV [uv_row1,uv_row0].
        let bottom_up = vec![
            4, 4, // memory row 0 = image row 3 (Y)
            3, 3, // image row 2
            2, 2, // image row 1
            1, 1, // image row 0
            0x22, 0x22, // UV image row 1
            0x11, 0x11, // UV image row 0
        ];
        let packed = repack_nv12(&bottom_up, 2, 4, -2).expect("bottom-up");
        assert_eq!(packed, vec![1, 1, 2, 2, 3, 3, 4, 4, 0x11, 0x11, 0x22, 0x22]);
    }

    #[test]
    fn repacks_bgra_with_positive_padding_and_bottom_up() {
        // 1x2 BGRA: row size 4, padded stride 8.
        let mut data = vec![0u8; 16];
        data[0..4].copy_from_slice(&[10, 20, 30, 255]);
        data[8..12].copy_from_slice(&[40, 50, 60, 255]);
        let packed = repack_bgra(&data, 1, 2, 8).unwrap();
        assert_eq!(packed, vec![10, 20, 30, 255, 40, 50, 60, 255]);
        // Negative stride flips rows top-down.
        let bottom_up = vec![40, 50, 60, 255, 10, 20, 30, 255];
        let flipped = repack_bgra(&bottom_up, 1, 2, -4).unwrap();
        assert_eq!(flipped, vec![10, 20, 30, 255, 40, 50, 60, 255]);
        assert!(repack_bgra(&data, 1, 2, 2).is_err());
        assert!(repack_bgra(&[], 1, 2, 4).is_err());
    }
}
