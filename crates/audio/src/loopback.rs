//! Bounded loopback pipeline: capture -> ring -> gain/fade -> channel
//! conversion/resampling -> playback, with hot-plug reconnect.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::format::{
    convert_channels, resample_linear, AudioFormat, SampleFormat, TARGET_LATENCY_MS,
};
use crate::gain::GainStage;
use crate::ring::{AudioRingBuffer, RingStats};
use crate::source::{AudioError, AudioSink, AudioSource};

/// Lifecycle status reported by [`AudioLoopback`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopbackStatus {
    Starting,
    Streaming,
    /// Source (or sink) disappeared; retrying reconnect.
    Reconnecting,
    Stopped,
    Failed(String),
}

impl LoopbackStatus {
    pub fn label(&self) -> &'static str {
        match self {
            LoopbackStatus::Starting => "starting",
            LoopbackStatus::Streaming => "streaming",
            LoopbackStatus::Reconnecting => "reconnecting",
            LoopbackStatus::Stopped => "stopped",
            LoopbackStatus::Failed(_) => "failed",
        }
    }

    pub fn is_streaming(&self) -> bool {
        *self == LoopbackStatus::Streaming
    }
}

/// Tunables for the loopback thread.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LoopbackOptions {
    /// Target ring buffer latency in milliseconds (plan window 40-80 ms).
    pub latency_ms: u32,
    /// Processing chunk in input frames (10 ms at 48 kHz -> 480).
    pub chunk_frames: u32,
    /// Initial linear volume `0.0..=1.0`.
    pub volume: f32,
    /// Start muted (output stays silent until unmuted + fade-in).
    pub muted: bool,
    /// Timeout passed to `AudioSource::read`.
    pub read_timeout_ms: u64,
    /// Delay between reconnect attempts after a disconnect.
    pub reconnect_delay_ms: u64,
    /// Fade length in frames for volume/mute transitions.
    pub fade_frames: u32,
    /// Maximum reconnect attempts per outage; `0` retries until stopped.
    pub max_reconnect_attempts: u32,
}

impl Default for LoopbackOptions {
    fn default() -> Self {
        Self {
            latency_ms: TARGET_LATENCY_MS,
            chunk_frames: 480,
            volume: 0.8,
            muted: false,
            read_timeout_ms: 50,
            reconnect_delay_ms: 150,
            fade_frames: GainStage::DEFAULT_FADE_FRAMES,
            max_reconnect_attempts: 0,
        }
    }
}

/// Snapshot of loopback statistics (UI / diagnostics).
#[derive(Debug, Clone, PartialEq)]
pub struct LoopbackStats {
    pub status: LoopbackStatus,
    pub frames_read: u64,
    pub samples_read: u64,
    pub chunks_processed: u64,
    pub samples_written: u64,
    pub frames_written: u64,
    pub timeouts: u64,
    pub underruns: u64,
    pub underrun_samples: u64,
    pub overflows: u64,
    pub dropped_samples: u64,
    pub resampled_chunks: u64,
    pub channel_conversion_chunks: u64,
    pub disconnects: u64,
    pub reconnects: u64,
    pub source_errors: u64,
    pub sink_errors: u64,
    pub output_peak: u16,
    pub last_chunk_peak: u16,
    pub last_error: Option<String>,
    pub volume: f32,
    pub muted: bool,
    pub latency_ms: u32,
    pub ring_capacity_samples: usize,
    pub resampling: bool,
    pub channel_conversion: bool,
}

impl Default for LoopbackStats {
    fn default() -> Self {
        Self {
            status: LoopbackStatus::Starting,
            frames_read: 0,
            samples_read: 0,
            chunks_processed: 0,
            samples_written: 0,
            frames_written: 0,
            timeouts: 0,
            underruns: 0,
            underrun_samples: 0,
            overflows: 0,
            dropped_samples: 0,
            resampled_chunks: 0,
            channel_conversion_chunks: 0,
            disconnects: 0,
            reconnects: 0,
            source_errors: 0,
            sink_errors: 0,
            output_peak: 0,
            last_chunk_peak: 0,
            last_error: None,
            volume: 0.8,
            muted: false,
            latency_ms: TARGET_LATENCY_MS,
            ring_capacity_samples: 0,
            resampling: false,
            channel_conversion: false,
        }
    }
}

/// Synchronous processing core used by [`AudioLoopback`] and tested with
/// golden vectors. Only `i16` formats are supported on the loopback path.
#[derive(Debug)]
pub struct LoopbackProcessor {
    input_format: AudioFormat,
    output_format: AudioFormat,
    ring: AudioRingBuffer,
    gain: GainStage,
    chunk_frames: u32,
    chunk_samples: usize,
    scratch_in: Vec<i16>,
    converted: Vec<i16>,
    output: Vec<i16>,
    last_peak: u16,
}

impl LoopbackProcessor {
    pub fn new(
        input_format: AudioFormat,
        output_format: AudioFormat,
        latency_ms: u32,
        chunk_frames: u32,
        volume: f32,
        muted: bool,
        fade_frames: u32,
    ) -> Result<Self, AudioError> {
        if input_format.sample_format != SampleFormat::I16
            || output_format.sample_format != SampleFormat::I16
            || input_format.channels == 0
            || output_format.channels == 0
            || input_format.sample_rate == 0
            || output_format.sample_rate == 0
        {
            return Err(AudioError::UnsupportedFormat);
        }
        let latency_ms = if latency_ms == 0 {
            TARGET_LATENCY_MS
        } else {
            latency_ms.min(1_000)
        };
        let chunk_frames = chunk_frames.max(1);
        let ring = AudioRingBuffer::for_latency(
            input_format,
            Duration::from_millis(u64::from(latency_ms)),
        );
        if ring.capacity() == 0 {
            return Err(AudioError::UnsupportedFormat);
        }
        let chunk_samples = chunk_frames as usize * usize::from(input_format.channels);
        let mut gain = GainStage::with_fade(input_format.channels, fade_frames);
        gain.set_volume(volume.clamp(0.0, 1.0));
        gain.set_muted(muted);
        Ok(Self {
            input_format,
            output_format,
            ring,
            gain,
            chunk_frames,
            chunk_samples,
            scratch_in: vec![0; chunk_samples],
            converted: Vec::with_capacity(chunk_samples),
            output: Vec::with_capacity(chunk_samples),
            last_peak: 0,
        })
    }

    pub fn input_format(&self) -> AudioFormat {
        self.input_format
    }

    pub fn output_format(&self) -> AudioFormat {
        self.output_format
    }

    pub fn chunk_frames(&self) -> u32 {
        self.chunk_frames
    }

    pub fn chunk_samples(&self) -> usize {
        self.chunk_samples
    }

    pub fn resampling(&self) -> bool {
        self.input_format.sample_rate != self.output_format.sample_rate
    }

    pub fn channel_conversion(&self) -> bool {
        self.input_format.channels != self.output_format.channels
    }

    pub fn latency_ms(&self) -> u32 {
        if self.ring.capacity() == 0 {
            0
        } else {
            let frames = self.ring.capacity() / usize::from(self.input_format.channels);
            (frames as u64 * 1_000 / u64::from(self.input_format.sample_rate)) as u32
        }
    }

    pub fn ring_capacity_samples(&self) -> usize {
        self.ring.capacity()
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.gain.set_volume(volume);
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.gain.set_muted(muted);
    }

    pub fn is_gain_settled(&self) -> bool {
        self.gain.is_settled()
    }

    pub fn current_gain(&self) -> f32 {
        self.gain.current_gain()
    }

    /// Reset the gain ramp to silence (fade in again after a reconnect).
    pub fn reset_gain(&mut self) {
        self.gain.reset();
    }

    pub fn ring_stats(&self) -> RingStats {
        self.ring.stats()
    }

    pub fn buffered(&self) -> usize {
        self.ring.buffered()
    }

    pub fn clear(&mut self) {
        self.ring.clear();
    }

    /// Push captured samples into the bounded ring buffer.
    pub fn push(&mut self, samples: &[i16]) {
        self.ring.push(samples);
    }

    /// Pop one chunk from the ring (padding with silence on underrun), apply
    /// gain/mute/fade, convert channels and resample to the sink format.
    pub fn process_chunk(&mut self) -> &[i16] {
        self.scratch_in.resize(self.chunk_samples, 0);
        self.ring.pop_into(&mut self.scratch_in);
        self.gain.process(&mut self.scratch_in);

        if self.channel_conversion() {
            self.converted = convert_channels(
                &self.scratch_in,
                self.input_format.channels,
                self.output_format.channels,
            );
        } else {
            self.converted.clear();
            self.converted.extend_from_slice(&self.scratch_in);
        }

        if self.resampling() {
            self.output = resample_linear(
                &self.converted,
                self.input_format.sample_rate,
                self.output_format.sample_rate,
                self.output_format.channels,
            );
        } else {
            self.output.clear();
            self.output.extend_from_slice(&self.converted);
        }

        let mut peak = 0u16;
        for &sample in &self.output {
            let magnitude = sample.unsigned_abs();
            if magnitude > peak {
                peak = magnitude;
            }
        }
        self.last_peak = peak;
        &self.output
    }

    /// Peak absolute sample of the most recent `process_chunk` output.
    pub fn last_peak(&self) -> u16 {
        self.last_peak
    }
}

struct LoopbackShared {
    stop: AtomicBool,
    volume_bits: AtomicU32,
    muted: AtomicBool,
    stats: Mutex<LoopbackStats>,
}

impl LoopbackShared {
    fn update_stats(&self, update: impl FnOnce(&mut LoopbackStats)) {
        let mut stats = self
            .stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        update(&mut stats);
    }

    fn set_status(&self, status: LoopbackStatus) {
        self.update_stats(|stats| stats.status = status);
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

/// Background audio loopback. The background thread is the single owner of
/// the source/sink handles: dropping (or stopping) the loopback sets the stop
/// flag and joins the thread, which closes the devices itself.
pub struct AudioLoopback {
    shared: Arc<LoopbackShared>,
    handle: Option<JoinHandle<()>>,
    input_format: AudioFormat,
    output_format: AudioFormat,
    options: LoopbackOptions,
}

impl AudioLoopback {
    pub fn start(
        source: Box<dyn AudioSource>,
        sink: Box<dyn AudioSink>,
        options: LoopbackOptions,
    ) -> Result<Self, AudioError> {
        let input_format = source.format();
        let output_format = sink.format();
        let processor = LoopbackProcessor::new(
            input_format,
            output_format,
            options.latency_ms,
            options.chunk_frames,
            options.volume,
            options.muted,
            options.fade_frames,
        )?;
        let shared = Arc::new(LoopbackShared {
            stop: AtomicBool::new(false),
            volume_bits: AtomicU32::new(options.volume.clamp(0.0, 1.0).to_bits()),
            muted: AtomicBool::new(options.muted),
            stats: Mutex::new(LoopbackStats {
                volume: options.volume.clamp(0.0, 1.0),
                muted: options.muted,
                latency_ms: processor.latency_ms(),
                ring_capacity_samples: processor.ring_capacity_samples(),
                resampling: processor.resampling(),
                channel_conversion: processor.channel_conversion(),
                ..LoopbackStats::default()
            }),
        });
        let thread_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("openterface-kvm-essential-audio-loopback".to_string())
            .spawn(move || run_loopback(source, sink, processor, options, thread_shared))
            .map_err(|error| {
                AudioError::Backend(format!("failed to spawn audio thread: {error}"))
            })?;
        Ok(Self {
            shared,
            handle: Some(handle),
            input_format,
            output_format,
            options,
        })
    }

    pub fn input_format(&self) -> AudioFormat {
        self.input_format
    }

    pub fn output_format(&self) -> AudioFormat {
        self.output_format
    }

    pub fn options(&self) -> LoopbackOptions {
        self.options
    }

    pub fn volume(&self) -> f32 {
        f32::from_bits(self.shared.volume_bits.load(Ordering::Relaxed))
    }

    pub fn set_volume(&self, volume: f32) {
        let volume = volume.clamp(0.0, 1.0);
        self.shared
            .volume_bits
            .store(volume.to_bits(), Ordering::Relaxed);
    }

    pub fn is_muted(&self) -> bool {
        self.shared.muted.load(Ordering::Relaxed)
    }

    pub fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
    }

    pub fn is_running(&self) -> bool {
        self.handle
            .as_ref()
            .is_some_and(|handle| !handle.is_finished())
            && !self.shared.stopped()
    }

    pub fn stats(&self) -> LoopbackStats {
        self.shared
            .stats
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Signal the loopback thread to stop and wait for it to release devices.
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioLoopback {
    fn drop(&mut self) {
        self.stop();
    }
}

fn sleep_interruptible(shared: &LoopbackShared, duration_ms: u64) -> bool {
    let mut remaining = duration_ms;
    while remaining > 0 {
        if shared.stopped() {
            return false;
        }
        let slice = remaining.min(10);
        thread::sleep(Duration::from_millis(slice));
        remaining -= slice;
    }
    !shared.stopped()
}

fn run_loopback(
    mut source: Box<dyn AudioSource>,
    mut sink: Box<dyn AudioSink>,
    mut processor: LoopbackProcessor,
    options: LoopbackOptions,
    shared: Arc<LoopbackShared>,
) {
    let input_channels = usize::from(processor.input_format().channels);
    let output_channels = usize::from(processor.output_format().channels);
    let chunk_samples = processor.chunk_samples();
    let mut read_buffer = vec![0i16; chunk_samples];
    let mut source_connected = true;
    let mut sink_connected = true;
    let mut source_attempts = 0u32;
    let mut sink_attempts = 0u32;

    while !shared.stopped() {
        let volume = f32::from_bits(shared.volume_bits.load(Ordering::Relaxed));
        let muted = shared.muted.load(Ordering::Relaxed);
        processor.set_volume(volume);
        processor.set_muted(muted);
        shared.update_stats(|stats| {
            stats.volume = volume;
            stats.muted = muted;
        });

        if !sink_connected {
            if !sleep_interruptible(&shared, options.reconnect_delay_ms) {
                break;
            }
            sink_attempts = sink_attempts.saturating_add(1);
            match sink.reconnect() {
                Ok(()) => {
                    sink_connected = true;
                    sink_attempts = 0;
                    processor.clear();
                    processor.reset_gain();
                    shared.update_stats(|stats| stats.reconnects += 1);
                    shared.set_status(LoopbackStatus::Streaming);
                }
                Err(error) => {
                    shared.update_stats(|stats| stats.last_error = Some(error.to_string()));
                    if options.max_reconnect_attempts > 0
                        && sink_attempts >= options.max_reconnect_attempts
                    {
                        shared.set_status(LoopbackStatus::Failed(format!(
                            "audio output reconnect failed: {error}"
                        )));
                        break;
                    }
                    continue;
                }
            }
        }

        if !source_connected {
            if !sleep_interruptible(&shared, options.reconnect_delay_ms) {
                break;
            }
            source_attempts = source_attempts.saturating_add(1);
            match source.reconnect() {
                Ok(()) => {
                    source_connected = true;
                    source_attempts = 0;
                    processor.clear();
                    processor.reset_gain();
                    shared.update_stats(|stats| stats.reconnects += 1);
                    shared.set_status(LoopbackStatus::Streaming);
                }
                Err(error) => {
                    shared.update_stats(|stats| stats.last_error = Some(error.to_string()));
                    if matches!(error, AudioError::PermissionDenied) {
                        shared.set_status(LoopbackStatus::Failed(error.to_string()));
                        break;
                    }
                    if options.max_reconnect_attempts > 0
                        && source_attempts >= options.max_reconnect_attempts
                    {
                        shared.set_status(LoopbackStatus::Failed(format!(
                            "audio input reconnect failed: {error}"
                        )));
                        break;
                    }
                    continue;
                }
            }
        }

        let process_and_write = |processor: &mut LoopbackProcessor,
                                 sink: &mut Box<dyn AudioSink>,
                                 shared: &Arc<LoopbackShared>,
                                 sink_connected: &mut bool| {
            let before = processor.ring_stats();
            let resampled = processor.resampling();
            let converted = processor.channel_conversion();
            let (chunk_len, peak, write_result) = {
                let chunk = processor.process_chunk();
                let chunk_len = chunk.len();
                let write_result = sink.write(chunk);
                let peak = processor.last_peak();
                (chunk_len, peak, write_result)
            };
            let after = processor.ring_stats();
            shared.update_stats(|stats| {
                stats.chunks_processed += 1;
                stats.underruns += after.underrun_count - before.underrun_count;
                stats.underrun_samples += after.underrun_samples - before.underrun_samples;
                stats.overflows += after.overflow_count - before.overflow_count;
                stats.dropped_samples += after.dropped_samples - before.dropped_samples;
                stats.output_peak = stats.output_peak.max(peak);
                stats.last_chunk_peak = peak;
                if resampled {
                    stats.resampled_chunks += 1;
                }
                if converted {
                    stats.channel_conversion_chunks += 1;
                }
                match &write_result {
                    Ok(()) => {
                        stats.samples_written += chunk_len as u64;
                        stats.frames_written += (chunk_len / output_channels) as u64;
                        if stats.status == LoopbackStatus::Starting
                            || stats.status == LoopbackStatus::Reconnecting
                        {
                            stats.status = LoopbackStatus::Streaming;
                        }
                    }
                    Err(error) => {
                        stats.sink_errors += 1;
                        stats.last_error = Some(error.to_string());
                    }
                }
            });
            match write_result {
                Ok(()) => {}
                Err(AudioError::Disconnected | AudioError::NotStarted) => {
                    shared.update_stats(|stats| stats.disconnects += 1);
                    shared.set_status(LoopbackStatus::Reconnecting);
                    *sink_connected = false;
                    processor.clear();
                    processor.reset_gain();
                }
                Err(error) => {
                    shared.set_status(LoopbackStatus::Failed(format!(
                        "audio output failed: {error}"
                    )));
                }
            }
        };

        match source.read(
            &mut read_buffer,
            Duration::from_millis(options.read_timeout_ms),
        ) {
            Ok(read) if read > 0 => {
                let samples = read.min(read_buffer.len());
                let frames = samples / input_channels;
                if frames == 0 {
                    continue;
                }
                processor.push(&read_buffer[..samples]);
                shared.update_stats(|stats| {
                    stats.frames_read += frames as u64;
                    stats.samples_read += samples as u64;
                });
                process_and_write(&mut processor, &mut sink, &shared, &mut sink_connected);
            }
            Ok(_) | Err(AudioError::Timeout) => {
                shared.update_stats(|stats| stats.timeouts += 1);
                process_and_write(&mut processor, &mut sink, &shared, &mut sink_connected);
            }
            Err(error @ (AudioError::Disconnected | AudioError::NotStarted)) => {
                shared.update_stats(|stats| {
                    stats.disconnects += 1;
                    stats.source_errors += 1;
                    stats.last_error = Some(error.to_string());
                });
                shared.set_status(LoopbackStatus::Reconnecting);
                source_connected = false;
                source_attempts = 0;
                processor.clear();
                processor.reset_gain();
            }
            Err(error) => {
                shared.update_stats(|stats| {
                    stats.source_errors += 1;
                    stats.last_error = Some(error.to_string());
                });
                shared.set_status(LoopbackStatus::Failed(format!(
                    "audio input failed: {error}"
                )));
                break;
            }
        }
    }

    // The loop owns both devices; dropping them here (on this thread) releases
    // CoreAudio handles after capture and playback have stopped.
    shared.update_stats(|stats| {
        if !matches!(stats.status, LoopbackStatus::Failed(_)) {
            stats.status = LoopbackStatus::Stopped;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::{FakeAudioSink, FakeAudioSource};

    fn format(rate: u32, channels: u16) -> AudioFormat {
        AudioFormat::new(rate, channels, SampleFormat::I16)
    }

    fn fnv1a(samples: &[i16]) -> u64 {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for sample in samples {
            for byte in sample.to_le_bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }
        hash ^ samples.len() as u64
    }

    fn sine_samples(format: AudioFormat, frequency: f32, frames: usize) -> Vec<i16> {
        // Deterministic full-scale-ish sine independent of the fake source.
        let mut out = Vec::with_capacity(frames * usize::from(format.channels));
        let step = std::f32::consts::TAU * frequency / format.sample_rate as f32;
        for frame in 0..frames {
            let value = (10_000.0 * (frame as f32 * step).sin()).round() as i16;
            for _ in 0..format.channels {
                out.push(value);
            }
        }
        out
    }

    #[test]
    fn processor_is_identity_after_fade_for_matching_formats() {
        let fmt = format(48_000, 2);
        let mut processor = LoopbackProcessor::new(fmt, fmt, 60, 480, 1.0, false, 4).unwrap();
        assert!(!processor.resampling());
        assert!(!processor.channel_conversion());
        assert_eq!(processor.latency_ms(), 60);
        assert_eq!(processor.ring_capacity_samples(), 5760);

        let input = sine_samples(fmt, 480.0, 960);
        processor.push(&input);
        let first = processor.process_chunk().to_vec();
        // First 4 frames fade in from silence (gain 0, .25, .5, .75).
        assert_eq!(first.len(), 960);
        assert_eq!(&first[..2], &[0, 0]);
        assert_eq!(first[2], (input[2] as f32 * 0.25).round() as i16);
        assert_eq!(first[4], (input[4] as f32 * 0.5).round() as i16);
        assert_eq!(first[6], (input[6] as f32 * 0.75).round() as i16);
        let settled = processor.process_chunk().to_vec();
        assert_eq!(&settled[..], &input[960..]);
        assert_eq!(processor.buffered(), 0);
    }

    #[test]
    fn mute_and_volume_scale_output_and_zero_when_muted() {
        let fmt = format(48_000, 1);
        let input = sine_samples(fmt, 480.0, 480 * 2);
        let mut processor = LoopbackProcessor::new(fmt, fmt, 60, 480, 0.5, false, 0).unwrap();
        processor.push(&input);
        let half = processor.process_chunk().to_vec();
        for (produced, source) in half.iter().zip(&input) {
            assert_eq!(*produced, (*source as f32 * 0.5).round() as i16);
        }
        assert!(processor.last_peak() > 4_000 && processor.last_peak() <= 5_000);

        processor.set_muted(true);
        processor.push(&input);
        let muted = processor.process_chunk().to_vec();
        assert!(muted.iter().all(|&sample| sample == 0));
        assert_eq!(processor.last_peak(), 0);
    }

    #[test]
    fn underrun_pads_silence_and_overflow_drops_oldest() {
        let fmt = format(48_000, 1);
        let mut processor = LoopbackProcessor::new(fmt, fmt, 10, 4, 1.0, false, 0).unwrap();
        // Ring capacity at 10 ms = 480 samples; overflow it with 600 samples.
        let input: Vec<i16> = (100..700).map(|v| v as i16).collect();
        processor.push(&input);
        assert_eq!(processor.ring_stats().overflow_count, 1);
        assert_eq!(processor.ring_stats().dropped_samples, 120);
        let first = processor.process_chunk().to_vec();
        assert_eq!(first, vec![220, 221, 222, 223]);
        // Drain the remaining 476 samples in 4-sample chunks until empty.
        for _ in 0..119 {
            let _ = processor.process_chunk();
        }
        let before = processor.ring_stats().underrun_count;
        let tail = processor.process_chunk().to_vec();
        assert_eq!(tail, vec![0, 0, 0, 0]);
        assert_eq!(processor.ring_stats().underrun_count, before + 1);
    }

    #[test]
    fn resamples_48k_stereo_to_44k_mono_with_exact_chunk_length() {
        let input_format = format(48_000, 2);
        let output_format = format(44_100, 1);
        let mut processor =
            LoopbackProcessor::new(input_format, output_format, 60, 480, 1.0, false, 0).unwrap();
        assert!(processor.resampling());
        assert!(processor.channel_conversion());
        let frames = 480 * 10;
        let input: Vec<i16> = (0..frames)
            .flat_map(|frame| {
                let left = ((frame as f64 * 0.05).sin() * 12_000.0).round() as i16;
                [left, left]
            })
            .collect();
        processor.push(&input);
        let mut total_output_frames = 0usize;
        let mut all = Vec::new();
        for _ in 0..10 {
            let chunk = processor.process_chunk();
            // 10 ms at 48 kHz -> 441 frames (exact ratiometric length).
            assert_eq!(chunk.len(), 441);
            total_output_frames += chunk.len();
            all.extend_from_slice(chunk);
        }
        assert_eq!(total_output_frames, 4410);
        // Golden regression value captured from the deterministic processor.
        assert_eq!(
            fnv1a(&all),
            0xc196_1427_bfcb_72ab,
            "48k stereo -> 44.1k mono loopback golden hash changed"
        );
        assert!(all.iter().all(|&sample| sample.abs() <= 12_000));
    }

    #[test]
    fn sine_loopback_output_hash_is_stable() {
        let fmt = format(48_000, 2);
        let input = sine_samples(fmt, 480.0, 480 * 20);
        let mut processor = LoopbackProcessor::new(fmt, fmt, 60, 480, 0.8, false, 0).unwrap();
        processor.push(&input);
        let mut output = Vec::new();
        for _ in 0..20 {
            output.extend_from_slice(processor.process_chunk());
        }
        assert_eq!(output.len(), input.len());
        assert!(output.iter().any(|&sample| sample.abs() > 7_000));
        // Golden regression value captured from the deterministic processor.
        assert_eq!(fnv1a(&output), 0x4272_25d3_2b4c_2d75);
    }

    struct PacedSource {
        inner: FakeAudioSource,
        delay: Duration,
    }

    impl AudioSource for PacedSource {
        fn format(&self) -> AudioFormat {
            self.inner.format()
        }

        fn read(&mut self, out: &mut [i16], timeout: Duration) -> Result<usize, AudioError> {
            thread::sleep(self.delay);
            self.inner.read(out, timeout)
        }

        fn is_open(&self) -> bool {
            self.inner.is_open()
        }

        fn reconnect(&mut self) -> Result<(), AudioError> {
            self.inner.reconnect()
        }
    }

    #[test]
    fn threaded_loopback_streams_and_applies_mute_and_volume() {
        let fmt = format(48_000, 2);
        let mut source = FakeAudioSource::new(fmt, 480.0);
        source.open();
        let mut sink = FakeAudioSink::new(fmt);
        sink.open();
        let options = LoopbackOptions {
            latency_ms: 40,
            chunk_frames: 96,
            volume: 0.5,
            muted: false,
            read_timeout_ms: 10,
            reconnect_delay_ms: 10,
            fade_frames: 0,
            max_reconnect_attempts: 0,
        };
        let loopback = AudioLoopback::start(
            Box::new(PacedSource {
                inner: source,
                delay: Duration::from_millis(1),
            }),
            Box::new(sink),
            options,
        )
        .unwrap();
        assert_eq!(loopback.input_format(), fmt);
        thread::sleep(Duration::from_millis(60));
        let stats = loopback.stats();
        assert!(
            matches!(
                stats.status,
                LoopbackStatus::Streaming | LoopbackStatus::Starting
            ),
            "unexpected status {:?}",
            stats.status
        );
        assert!(stats.frames_read > 0);
        assert!(stats.frames_written > 0);
        assert_eq!(stats.ring_capacity_samples, 3840);
        assert!(stats.output_peak > 0 && stats.output_peak <= 6_000);

        loopback.set_volume(0.25);
        loopback.set_muted(true);
        thread::sleep(Duration::from_millis(30));
        let muted_stats = loopback.stats();
        assert!(muted_stats.muted);
        assert_eq!(muted_stats.volume, 0.25);
        assert_eq!(muted_stats.last_chunk_peak, 0);
        drop(loopback);
    }

    #[test]
    fn loopback_reconnects_after_source_disconnect() {
        let fmt = format(48_000, 1);
        let mut source = FakeAudioSource::new(fmt, 440.0);
        source.open();
        // First read fails with Disconnected: the thread must clear the ring,
        // reset the fade, reconnect and resume streaming.
        source.disconnect_for(1);
        let mut sink = FakeAudioSink::new(fmt);
        sink.open();
        let options = LoopbackOptions {
            latency_ms: 40,
            chunk_frames: 48,
            volume: 1.0,
            muted: false,
            read_timeout_ms: 5,
            reconnect_delay_ms: 5,
            fade_frames: 0,
            max_reconnect_attempts: 0,
        };
        let mut loopback = AudioLoopback::start(
            Box::new(PacedSource {
                inner: source,
                delay: Duration::from_millis(1),
            }),
            Box::new(sink),
            options,
        )
        .unwrap();
        thread::sleep(Duration::from_millis(50));
        let stats = loopback.stats();
        assert!(
            stats.disconnects >= 1,
            "expected at least one disconnect, got {stats:?}"
        );
        assert!(
            stats.reconnects >= 1,
            "expected at least one reconnect, got {stats:?}"
        );
        assert!(stats.frames_read > 0);
        assert!(stats.frames_written > 0);
        assert_eq!(stats.status, LoopbackStatus::Streaming);

        // Single-owner shutdown: stopping joins the thread which releases the
        // devices and leaves the pipeline in Stopped.
        loopback.stop();
        assert_eq!(loopback.stats().status, LoopbackStatus::Stopped);
    }
}
