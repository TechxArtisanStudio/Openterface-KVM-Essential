//! Video format negotiation, frame pipeline and native source abstraction.
//!
//! Phase 0 contains the host-independent core:
//! - format negotiation decision table (MJPEG 1080p30 → 720p30 → YUY2 → NV12)
//! - [`LatestFrameSlot`] keeping only the newest frame (drop old frames)
//! - [`VideoSource`] trait and a scriptable [`FakeVideoSource`] for tests
//!
//! Native backends (Windows Media Foundation, Linux V4L2, macOS AVFoundation)
//! plug into [`VideoSource`] in Phase 3.

pub mod format;
pub mod slot;
pub mod source;

pub use format::{
    default_preferences, negotiate_format, select_format, Frame, FrameFormat, PixelFormat,
    VideoError, VideoFormat,
};
pub use slot::{LatestFrameSlot, SlotStats};
pub use source::{FakeVideoSource, VideoSource};
