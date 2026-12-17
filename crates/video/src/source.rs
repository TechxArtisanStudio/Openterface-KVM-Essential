//! `VideoSource` trait and a scriptable fake source for tests.

use std::time::Duration;

use crate::format::{Frame, FrameFormat, VideoError, VideoFormat};

/// Native capture backend interface (MF / V4L2 / AVFoundation in Phase 3).
pub trait VideoSource: Send {
    /// Formats advertised by the device (after open/enumeration).
    fn formats(&self) -> &[VideoFormat];

    /// Start streaming with the negotiated format.
    fn start(&mut self, format: VideoFormat) -> Result<(), VideoError>;

    /// Stop streaming and release buffers.
    fn stop(&mut self);

    /// Block up to `timeout` for the next decoded frame.
    fn next_frame(&mut self, timeout: Duration) -> Result<Frame, VideoError>;

    fn is_running(&self) -> bool;
}

/// Deterministic in-process source used by pipeline and reconnect tests.
#[derive(Debug)]
pub struct FakeVideoSource {
    formats: Vec<VideoFormat>,
    active: Option<VideoFormat>,
    sequence: u64,
    /// Number of upcoming `next_frame` calls that fail with `Disconnected`.
    pending_disconnects: u32,
    /// When true, `next_frame` always fails with `Timeout`.
    always_timeout: bool,
    /// Synthetic frame dimensions are clamped to this limit (default 4).
    size_limit: u32,
}

impl FakeVideoSource {
    pub fn new(formats: Vec<VideoFormat>) -> Self {
        Self {
            formats,
            active: None,
            sequence: 0,
            pending_disconnects: 0,
            always_timeout: false,
            size_limit: 4,
        }
    }

    /// Clamp synthetic frames to `limit` pixels per axis instead of 4.
    /// Useful for tests that observe resolution changes.
    pub fn with_size_limit(mut self, limit: u32) -> Self {
        self.size_limit = limit.max(1);
        self
    }

    /// Simulate an unplug for the next `frames` frame requests.
    pub fn disconnect_for(&mut self, frames: u32) {
        self.pending_disconnects = frames;
    }

    pub fn set_always_timeout(&mut self, enabled: bool) {
        self.always_timeout = enabled;
    }
}

impl VideoSource for FakeVideoSource {
    fn formats(&self) -> &[VideoFormat] {
        &self.formats
    }

    fn start(&mut self, format: VideoFormat) -> Result<(), VideoError> {
        if !self.formats.contains(&format) {
            return Err(VideoError::UnsupportedFormat);
        }
        self.active = Some(format);
        Ok(())
    }

    fn stop(&mut self) {
        self.active = None;
    }

    fn next_frame(&mut self, _timeout: Duration) -> Result<Frame, VideoError> {
        let format = self.active.ok_or(VideoError::NotStarted)?;
        if self.always_timeout {
            return Err(VideoError::Timeout);
        }
        if self.pending_disconnects > 0 {
            self.pending_disconnects -= 1;
            return Err(VideoError::Disconnected);
        }
        let sequence = self.sequence;
        self.sequence += 1;
        // Small synthetic frame whose first byte encodes the sequence.
        let width = format.width.min(self.size_limit);
        let height = format.height.min(self.size_limit);
        let len = Frame::expected_len(width, height, FrameFormat::Rgba8);
        let mut data = vec![0u8; len];
        data[0] = sequence as u8;
        Ok(Frame::new(
            sequence,
            width,
            height,
            FrameFormat::Rgba8,
            data,
        ))
    }

    fn is_running(&self) -> bool {
        self.active.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::PixelFormat;
    use crate::slot::LatestFrameSlot;

    fn formats() -> Vec<VideoFormat> {
        vec![
            VideoFormat::new(1280, 720, 30_000, PixelFormat::Mjpeg),
            VideoFormat::new(1920, 1080, 30_000, PixelFormat::Mjpeg),
        ]
    }

    #[test]
    fn start_rejects_unsupported_and_next_frame_requires_start() {
        let mut source = FakeVideoSource::new(formats());
        let supported = formats()[0];
        assert_eq!(
            source.next_frame(Duration::ZERO),
            Err(VideoError::NotStarted)
        );
        assert!(source.start(supported).is_ok());
        assert!(source.is_running());

        let unsupported = VideoFormat::new(640, 480, 30_000, PixelFormat::Mjpeg);
        assert_eq!(
            source.start(unsupported),
            Err(VideoError::UnsupportedFormat)
        );
        source.stop();
        assert!(!source.is_running());
    }

    #[test]
    fn frames_flow_through_latest_slot_and_recover_after_disconnect() {
        let mut source = FakeVideoSource::new(formats());
        source.start(formats()[1]).unwrap();
        let mut slot = LatestFrameSlot::new();

        for _ in 0..3 {
            let frame = source.next_frame(Duration::from_millis(10)).unwrap();
            slot.publish(frame);
        }
        assert_eq!(slot.latest().unwrap().sequence, 2);
        assert_eq!(slot.stats().dropped, 2);

        source.disconnect_for(2);
        assert_eq!(
            source.next_frame(Duration::from_millis(10)),
            Err(VideoError::Disconnected)
        );
        assert_eq!(
            source.next_frame(Duration::from_millis(10)),
            Err(VideoError::Disconnected)
        );
        // Recovery: same source resumes producing frames after the outage.
        let recovered = source.next_frame(Duration::from_millis(10)).unwrap();
        assert_eq!(recovered.sequence, 3);

        // Simulated timeout.
        source.set_always_timeout(true);
        assert_eq!(
            source.next_frame(Duration::from_millis(10)),
            Err(VideoError::Timeout)
        );
    }
}
