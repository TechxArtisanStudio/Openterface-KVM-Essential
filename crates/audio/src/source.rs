//! `AudioSource` / `AudioSink` traits and deterministic fakes for tests.

use std::f32::consts::TAU;
use std::time::Duration;

use crate::format::AudioFormat;

/// Audio errors mapped from native backends.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AudioError {
    #[error("device not found")]
    NotFound,
    #[error("permission denied")]
    PermissionDenied,
    #[error("device busy")]
    Busy,
    #[error("device disconnected")]
    Disconnected,
    #[error("operation timed out")]
    Timeout,
    #[error("unsupported format")]
    UnsupportedFormat,
    #[error("stream not started")]
    NotStarted,
    #[error("backend error: {0}")]
    Backend(String),
}

/// Capture side: the Openterface UAC input device.
pub trait AudioSource: Send {
    fn format(&self) -> AudioFormat;

    /// Fill `out` with interleaved samples; returns the number of samples written.
    fn read(&mut self, out: &mut [i16], timeout: Duration) -> Result<usize, AudioError>;

    fn is_open(&self) -> bool;

    /// Reopen the capture device after a disconnect (hot-plug recovery).
    ///
    /// Backends release any old handles before retrying; the default reports
    /// `UnsupportedFormat` for sources that cannot be reopened.
    fn reconnect(&mut self) -> Result<(), AudioError> {
        Err(AudioError::UnsupportedFormat)
    }
}

/// Playback side: the host default speaker endpoint.
pub trait AudioSink: Send {
    fn format(&self) -> AudioFormat;

    fn write(&mut self, samples: &[i16]) -> Result<(), AudioError>;

    fn is_open(&self) -> bool;

    /// Reopen the playback device after a disconnect (default output switch).
    fn reconnect(&mut self) -> Result<(), AudioError> {
        Err(AudioError::UnsupportedFormat)
    }
}

/// Deterministic sine-wave source used by pipeline, fade and reconnect tests.
#[derive(Debug)]
pub struct FakeAudioSource {
    format: AudioFormat,
    frequency_hz: f32,
    amplitude: i16,
    phase: f32,
    open: bool,
    pending_disconnects: u32,
    always_timeout: bool,
    emitted_frames: u64,
}

impl FakeAudioSource {
    pub fn new(format: AudioFormat, frequency_hz: f32) -> Self {
        Self {
            format,
            frequency_hz,
            amplitude: 12_000,
            phase: 0.0,
            open: false,
            pending_disconnects: 0,
            always_timeout: false,
            emitted_frames: 0,
        }
    }

    pub fn with_amplitude(mut self, amplitude: i16) -> Self {
        self.amplitude = amplitude;
        self
    }

    /// Mark the device as present and streaming.
    pub fn open(&mut self) {
        self.open = true;
    }

    /// Simulate unplugging the device: reads fail with `NotStarted` until reopened.
    pub fn unplug(&mut self) {
        self.open = false;
    }

    /// Simulate a transient outage for the next `reads` read calls.
    pub fn disconnect_for(&mut self, reads: u32) {
        self.pending_disconnects = reads;
    }

    pub fn set_always_timeout(&mut self, enabled: bool) {
        self.always_timeout = enabled;
    }

    pub fn emitted_frames(&self) -> u64 {
        self.emitted_frames
    }
}

impl AudioSource for FakeAudioSource {
    fn format(&self) -> AudioFormat {
        self.format
    }

    fn read(&mut self, out: &mut [i16], _timeout: Duration) -> Result<usize, AudioError> {
        if !self.open {
            return Err(AudioError::NotStarted);
        }
        if self.always_timeout {
            return Err(AudioError::Timeout);
        }
        if self.pending_disconnects > 0 {
            self.pending_disconnects -= 1;
            return Err(AudioError::Disconnected);
        }
        let channels = usize::from(self.format.channels);
        if channels == 0 || self.format.sample_rate == 0 {
            return Err(AudioError::UnsupportedFormat);
        }
        let frames = out.len() / channels;
        let phase_step = TAU * self.frequency_hz / self.format.sample_rate as f32;
        let mut written = 0;
        for _ in 0..frames {
            let value = (f32::from(self.amplitude) * self.phase.sin()).round() as i16;
            for _ in 0..channels {
                out[written] = value;
                written += 1;
            }
            self.phase = (self.phase + phase_step) % TAU;
        }
        out[written..].fill(0);
        self.emitted_frames += frames as u64;
        Ok(written)
    }

    fn is_open(&self) -> bool {
        self.open
    }

    fn reconnect(&mut self) -> Result<(), AudioError> {
        self.open = true;
        Ok(())
    }
}

/// In-memory sink recording everything written to it.
#[derive(Debug)]
pub struct FakeAudioSink {
    format: AudioFormat,
    open: bool,
    written: Vec<i16>,
}

impl FakeAudioSink {
    pub fn new(format: AudioFormat) -> Self {
        Self {
            format,
            open: false,
            written: Vec::new(),
        }
    }

    pub fn open(&mut self) {
        self.open = true;
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    pub fn written(&self) -> &[i16] {
        &self.written
    }

    pub fn written_frames(&self) -> usize {
        self.format.frames(self.written.len())
    }

    pub fn clear(&mut self) {
        self.written.clear();
    }
}

impl AudioSink for FakeAudioSink {
    fn format(&self) -> AudioFormat {
        self.format
    }

    fn write(&mut self, samples: &[i16]) -> Result<(), AudioError> {
        if !self.open {
            return Err(AudioError::NotStarted);
        }
        self.written.extend_from_slice(samples);
        Ok(())
    }

    fn is_open(&self) -> bool {
        self.open
    }

    fn reconnect(&mut self) -> Result<(), AudioError> {
        self.open = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::SampleFormat;

    fn stereo() -> AudioFormat {
        AudioFormat::new(48_000, 2, SampleFormat::I16)
    }

    #[test]
    fn fake_source_requires_open_and_emits_sine_frames() {
        let mut source = FakeAudioSource::new(stereo(), 480.0);
        let mut buf = [0i16; 8];
        assert_eq!(
            source.read(&mut buf, Duration::ZERO),
            Err(AudioError::NotStarted)
        );
        source.open();
        assert_eq!(source.read(&mut buf, Duration::ZERO), Ok(8));
        assert_eq!(source.emitted_frames(), 4);
        // Both channels carry the same sample; first frame is sin(0) = 0.
        assert_eq!(buf[0], buf[1]);
        assert_eq!(buf[0], 0);
        // Peak never exceeds the configured amplitude.
        assert!(buf
            .iter()
            .all(|&sample| (-12_000..=12_000).contains(&sample)));

        source.set_always_timeout(true);
        assert_eq!(
            source.read(&mut buf, Duration::ZERO),
            Err(AudioError::Timeout)
        );
        source.set_always_timeout(false);
        source.disconnect_for(2);
        let err = source.read(&mut buf, Duration::ZERO).unwrap_err();
        assert_eq!(err, AudioError::Disconnected);
        assert_eq!(
            source.read(&mut buf, Duration::ZERO),
            Err(AudioError::Disconnected)
        );
        assert_eq!(source.read(&mut buf, Duration::ZERO), Ok(8));

        source.unplug();
        assert!(!source.is_open());
        assert_eq!(
            source.read(&mut buf, Duration::ZERO),
            Err(AudioError::NotStarted)
        );
        source.open();
        assert_eq!(source.read(&mut buf, Duration::ZERO), Ok(8));
    }

    #[test]
    fn fake_sink_requires_open_and_records_samples() {
        let mut sink = FakeAudioSink::new(stereo());
        assert_eq!(sink.write(&[1, 2]), Err(AudioError::NotStarted));
        sink.open();
        sink.write(&[1, 2, 3, 4]).unwrap();
        assert_eq!(sink.written(), &[1, 2, 3, 4]);
        assert_eq!(sink.written_frames(), 2);
        sink.close();
        assert_eq!(sink.write(&[5, 6]), Err(AudioError::NotStarted));
        sink.clear();
        assert!(sink.written().is_empty());
    }
}
