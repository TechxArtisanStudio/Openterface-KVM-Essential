//! Bounded audio ring buffer between capture and playback threads.

use std::collections::VecDeque;
use std::time::Duration;

use crate::format::AudioFormat;

/// Cumulative counters for buffer diagnostics / UI stats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RingStats {
    /// Samples written into the buffer (excluding dropped ones).
    pub written_samples: u64,
    /// Samples handed to the consumer.
    pub read_samples: u64,
    /// Oldest samples overwritten because the buffer was full.
    pub dropped_samples: u64,
    /// Samples of silence inserted on underrun.
    pub underrun_samples: u64,
    /// Number of `pop_into` calls that ran short of data.
    pub underrun_count: u64,
    /// Number of `push` calls that had to drop samples.
    pub overflow_count: u64,
}

/// Fixed-capacity interleaved `i16` ring buffer.
///
/// Overflow drops the oldest samples so playback latency stays bounded.
/// Underrun fills the remainder of the destination with silence.
#[derive(Debug)]
pub struct AudioRingBuffer {
    buffer: VecDeque<i16>,
    capacity: usize,
    stats: RingStats,
}

impl AudioRingBuffer {
    /// Create a buffer holding `capacity` interleaved samples.
    pub fn new(capacity: usize) -> Self {
        Self {
            buffer: VecDeque::with_capacity(capacity),
            capacity,
            stats: RingStats::default(),
        }
    }

    /// Create a buffer sized for `latency` at the given format, aligned to
    /// whole frames.
    pub fn for_latency(format: AudioFormat, latency: Duration) -> Self {
        let frames = (u64::from(format.sample_rate) * latency.as_millis() as u64 / 1000) as usize;
        let samples = frames.saturating_mul(usize::from(format.channels));
        Self::new(samples)
    }

    /// Buffer sized for the default target latency ([`crate::format::TARGET_LATENCY_MS`]).
    pub fn for_format(format: AudioFormat) -> Self {
        Self::for_latency(
            format,
            Duration::from_millis(u64::from(crate::format::TARGET_LATENCY_MS)),
        )
    }

    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn buffered(&self) -> usize {
        self.buffer.len()
    }

    pub fn is_empty(&self) -> bool {
        self.buffer.is_empty()
    }

    pub fn stats(&self) -> RingStats {
        self.stats
    }

    pub fn clear(&mut self) {
        self.buffer.clear();
    }

    /// Append samples, dropping the oldest ones if the buffer overflows.
    pub fn push(&mut self, samples: &[i16]) {
        if self.capacity == 0 {
            self.stats.dropped_samples += samples.len() as u64;
            if !samples.is_empty() {
                self.stats.overflow_count += 1;
            }
            return;
        }
        let mut dropped_here = 0u64;
        for &sample in samples {
            if self.buffer.len() == self.capacity {
                self.buffer.pop_front();
                dropped_here += 1;
            }
            self.buffer.push_back(sample);
        }
        if dropped_here > 0 {
            self.stats.overflow_count += 1;
            self.stats.dropped_samples += dropped_here;
        }
        self.stats.written_samples += samples.len() as u64 - dropped_here;
    }

    /// Fill `out` with buffered samples; pad with silence when short.
    ///
    /// Returns how many real (non-padding) samples were read.
    pub fn pop_into(&mut self, out: &mut [i16]) -> usize {
        if out.is_empty() {
            return 0;
        }
        let available = self.buffer.len().min(out.len());
        for slot in &mut out[..available] {
            *slot = self.buffer.pop_front().unwrap_or(0);
        }
        let real = available;
        if real < out.len() {
            out[real..].fill(0);
            self.stats.underrun_count += 1;
            self.stats.underrun_samples += (out.len() - real) as u64;
        }
        self.stats.read_samples += real as u64;
        real
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::SampleFormat;

    #[test]
    fn latency_sizing_uses_whole_frames() {
        let format = AudioFormat::new(48_000, 2, SampleFormat::I16);
        let ring = AudioRingBuffer::for_latency(format, Duration::from_millis(60));
        // 48000 * 0.060 = 2880 frames * 2 channels.
        assert_eq!(ring.capacity(), 5760);
        let default_ring = AudioRingBuffer::for_format(format);
        assert_eq!(default_ring.capacity(), 5760);
        // 44.1 kHz mono 50 ms -> 2205 samples.
        let mono = AudioFormat::new(44_100, 1, SampleFormat::I16);
        assert_eq!(
            AudioRingBuffer::for_latency(mono, Duration::from_millis(50)).capacity(),
            2205
        );
    }

    #[test]
    fn overflow_drops_oldest_samples() {
        let mut ring = AudioRingBuffer::new(4);
        ring.push(&[1, 2, 3, 4]);
        assert_eq!(ring.buffered(), 4);
        assert_eq!(ring.stats().overflow_count, 0);

        ring.push(&[5, 6]);
        assert_eq!(ring.buffered(), 4);
        assert_eq!(ring.stats().dropped_samples, 2);
        assert_eq!(ring.stats().overflow_count, 1);
        assert_eq!(ring.stats().written_samples, 4);

        let mut out = [0i16; 4];
        assert_eq!(ring.pop_into(&mut out), 4);
        assert_eq!(out, [3, 4, 5, 6]);
        assert!(ring.is_empty());
        assert_eq!(ring.stats().underrun_count, 0);
    }

    #[test]
    fn underrun_pads_with_silence() {
        let mut ring = AudioRingBuffer::new(8);
        ring.push(&[10, 20, 30]);

        let mut out = [99i16; 6];
        assert_eq!(ring.pop_into(&mut out), 3);
        assert_eq!(out, [10, 20, 30, 0, 0, 0]);
        assert_eq!(ring.stats().underrun_count, 1);
        assert_eq!(ring.stats().underrun_samples, 3);
        assert_eq!(ring.stats().read_samples, 3);

        // Completely empty buffer -> all silence.
        let mut empty = [7i16; 2];
        assert_eq!(ring.pop_into(&mut empty), 0);
        assert_eq!(empty, [0, 0]);
        assert_eq!(ring.stats().underrun_count, 2);
    }

    #[test]
    fn zero_capacity_buffer_drops_everything() {
        let mut ring = AudioRingBuffer::new(0);
        ring.push(&[1, 2, 3]);
        assert_eq!(ring.buffered(), 0);
        assert_eq!(ring.stats().dropped_samples, 3);
        assert_eq!(ring.stats().overflow_count, 1);
        let mut out = [5i16; 2];
        assert_eq!(ring.pop_into(&mut out), 0);
        assert_eq!(out, [0, 0]);
        // Empty push does not count as overflow.
        ring.push(&[]);
        assert_eq!(ring.stats().overflow_count, 1);
    }
}
