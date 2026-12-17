//! Video format negotiation, pixel conversion, frame pipeline and native
//! source abstraction.
//!
//! Host-independent core:
//! - format negotiation decision table (MJPEG 1080p30 → 720p30 → YUY2 → NV12)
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
pub mod pipeline;
pub mod slot;
pub mod source;

#[cfg(target_os = "macos")]
pub mod avf;

pub use avf_format::{
    formats_from_ranges, fps_supported, pixel_format_for_fourcc, select_range_for_format,
    AvfFormatRange, FOURCC_BGRA, FOURCC_NV12_FULL_RANGE, FOURCC_NV12_VIDEO_RANGE, FOURCC_YUY2,
};
pub use convert::{
    convert_bgra, convert_bgra_strided, convert_frame, convert_nv12, convert_yuy2, ycbcr_to_rgb,
};
pub use decode::{decode_mjpeg, decode_mjpeg_frame, DecodedImage};
pub use format::{
    default_preferences, negotiate_format, select_format, Frame, FrameFormat, PixelFormat,
    VideoError, VideoFormat,
};
pub use layout::{letterbox, Rect};
pub use pipeline::{
    CapturePipeline, PipelineOptions, PipelineStats, PipelineStatus, SharedFrameSlot,
};
pub use slot::{LatestFrameSlot, SlotStats};
pub use source::{FakeVideoSource, VideoSource};

#[cfg(target_os = "macos")]
pub use avf::{
    authorization_status, list_avf_devices, list_formats as list_avf_formats, raw_formats,
    request_permission, set_log_path as set_avf_log_path, AvfAuthorization, AvfDeviceInfo,
    AvfVideoSource,
};
