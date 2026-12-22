//! Video format negotiation, pixel conversion, frame pipeline and native
//! source abstraction.
//!
//! Host-independent core:
//! - format negotiation decision table (60/50/30 fps MJPEG → YUY2 → NV12 → BGRA, shared by macOS/Windows)
//! - [`LatestFrameSlot`] keeping only the newest frame (drop old frames)
//! - [`VideoSource`] trait and a scriptable [`FakeVideoSource`] for tests
//! - pixel conversion ([`convert_frame`]) and MJPEG decoding ([`decode_mjpeg`])
//! - threaded capture pipeline ([`CapturePipeline`], [`SharedFrameSlot`]) and
//!   letterbox layout ([`letterbox`])
//!
//! Native backends (Windows Media Foundation, Linux V4L2, macOS AVFoundation)
//! plug into [`VideoSource`] in Phase 3.

pub mod avf_format;
pub mod convert;
pub mod decode;
pub mod format;
pub mod layout;
#[cfg(target_os = "windows")]
pub mod mf;
pub mod mf_format;
pub mod pipeline;
pub mod slot;
pub mod snapshot;
pub mod source;

#[cfg(target_os = "macos")]
pub mod avf;

#[cfg(target_os = "linux")]
pub mod v4l2;

pub use avf_format::{
    formats_from_ranges, fps_supported, pixel_format_for_fourcc, select_range_for_format,
    AvfFormatRange, FOURCC_BGRA, FOURCC_NV12_FULL_RANGE, FOURCC_NV12_VIDEO_RANGE, FOURCC_YUY2,
};
pub use convert::{
    convert_bgra, convert_bgra_strided, convert_frame, convert_nv12, convert_yuy2, frame_to_rgba,
    frame_to_rgba_into, ycbcr_to_rgb,
};
pub use decode::{decode_mjpeg, decode_mjpeg_frame, DecodedImage};
pub use format::{
    default_preferences, negotiate_format, select_format, Frame, FrameFormat, PixelFormat,
    VideoError, VideoFormat,
};
pub use layout::{letterbox, Rect};
pub use mf_format::{
    fps_milli_from_ratio, frame_rate_parts, frame_size_parts, media_type_matches,
    normalize_formats, parse_mf_video_format, pixel_format_for_subtype, repack_bgra, repack_nv12,
    repack_yuy2, subtype_for_pixel_format, SUBTYPE_ARGB32, SUBTYPE_MJPG, SUBTYPE_NV12,
    SUBTYPE_RGB32, SUBTYPE_YUY2,
};
pub use pipeline::{
    CapturePipeline, PipelineOptions, PipelineStats, PipelineStatus, SharedFrameSlot,
};
pub use slot::{LatestFrameSlot, SlotStats};
pub use snapshot::{
    encode_snapshot, encode_snapshot_with_age, Snapshot, SnapshotError, SnapshotFormat,
    SnapshotRegion, SnapshotRequest, DEFAULT_JPEG_QUALITY, MAX_SNAPSHOT_MAX_WIDTH,
};
pub use source::{FakeVideoSource, VideoSource};

#[cfg(target_os = "windows")]
pub use mf::{
    list_formats as list_mf_formats, list_mf_devices, map_hresult as map_mf_hresult,
    set_log_path as set_mf_log_path, MfDeviceInfo, MfVideoSource,
};

#[cfg(target_os = "macos")]
pub use avf::{
    authorization_status, list_avf_devices, list_formats as list_avf_formats, raw_formats,
    request_permission, set_log_path as set_avf_log_path, AvfAuthorization, AvfDeviceInfo,
    AvfVideoSource,
};

#[cfg(target_os = "linux")]
pub use v4l2::{
    list_formats as list_v4l2_formats, list_v4l2_devices, set_log_path as set_v4l2_log_path,
    V4l2DeviceInfo, V4l2VideoSource,
};
