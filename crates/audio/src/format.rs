//! Audio formats, format negotiation and sample conversion helpers.

use std::fmt;

/// Sample encoding of an audio stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SampleFormat {
    /// Signed 16-bit little-endian interleaved PCM (the fallback format).
    I16,
    /// 32-bit float interleaved PCM.
    F32,
}

impl SampleFormat {
    pub fn label(self) -> &'static str {
        match self {
            SampleFormat::I16 => "i16",
            SampleFormat::F32 => "f32",
        }
    }
}

/// Interleaved PCM stream format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_format: SampleFormat,
}

impl AudioFormat {
    pub const fn new(sample_rate: u32, channels: u16, sample_format: SampleFormat) -> Self {
        Self {
            sample_rate,
            channels,
            sample_format,
        }
    }

    /// Number of whole frames represented by `samples` interleaved samples.
    pub fn frames(&self, samples: usize) -> usize {
        if self.channels == 0 {
            0
        } else {
            samples / usize::from(self.channels)
        }
    }
}

impl fmt::Display for AudioFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}Hz {}ch {}",
            self.sample_rate,
            self.channels,
            self.sample_format.label()
        )
    }
}

/// Target jitter buffer latency from the plan (40-80 ms window).
pub const TARGET_LATENCY_MS: u32 = 60;

/// Fallback preference order from plan §3.4: 48 kHz / 2 ch / i16, then 44.1 kHz.
pub fn default_preferences() -> Vec<AudioFormat> {
    vec![
        AudioFormat::new(48_000, 2, SampleFormat::I16),
        AudioFormat::new(44_100, 2, SampleFormat::I16),
    ]
}

/// Choose the capture format: the device preferred format when it is offered,
/// otherwise the first fallback from [`default_preferences`] that is available.
pub fn negotiate_format(
    available: &[AudioFormat],
    preferred: Option<AudioFormat>,
) -> Option<AudioFormat> {
    if let Some(preferred) = preferred {
        if available.contains(&preferred) {
            return Some(preferred);
        }
    }
    default_preferences()
        .into_iter()
        .find(|candidate| available.contains(candidate))
}

/// Map interleaved `i16` samples from one channel count to another.
///
/// Mono -> N duplicates channel 0; N -> mono averages all channels; other
/// counts keep the first `to_channels` input channels (clamped).
pub fn convert_channels(samples: &[i16], from_channels: u16, to_channels: u16) -> Vec<i16> {
    if from_channels == 0 || to_channels == 0 || from_channels == to_channels {
        return samples.to_vec();
    }
    let from = usize::from(from_channels);
    let to = usize::from(to_channels);
    let frames = samples.len() / from;
    let mut out = Vec::with_capacity(frames * to);
    for frame in samples.chunks_exact(from) {
        if from == 1 {
            for _ in 0..to {
                out.push(frame[0]);
            }
        } else if to == 1 {
            let sum: i32 = frame.iter().map(|&sample| i32::from(sample)).sum();
            out.push((sum / from as i32) as i16);
        } else {
            for channel in 0..to {
                out.push(frame[channel.min(from - 1)]);
            }
        }
    }
    out
}

/// Linear-interpolation resampler over interleaved `i16` frames.
///
/// A placeholder for the Phase 4 `rubato` integration: good enough for tests
/// and format golden vectors, not intended for production quality.
pub fn resample_linear(samples: &[i16], from_rate: u32, to_rate: u32, channels: u16) -> Vec<i16> {
    if from_rate == 0 || to_rate == 0 || channels == 0 || from_rate == to_rate {
        return samples.to_vec();
    }
    let channels = usize::from(channels);
    let frames = samples.len() / channels;
    if frames == 0 {
        return Vec::new();
    }
    let out_frames = (frames as u64 * u64::from(to_rate) / u64::from(from_rate)) as usize;
    let mut out = Vec::with_capacity(out_frames * channels);
    let ratio = f64::from(from_rate) / f64::from(to_rate);
    for out_frame in 0..out_frames {
        let src_pos = out_frame as f64 * ratio;
        let left = (src_pos.floor() as usize).min(frames - 1);
        let right = (left + 1).min(frames - 1);
        let frac = src_pos - left as f64;
        for channel in 0..channels {
            let a = f64::from(samples[left * channels + channel]);
            let b = f64::from(samples[right * channels + channel]);
            let value = a + (b - a) * frac;
            out.push(
                value
                    .round()
                    .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16,
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiation_decision_table() {
        let available = vec![
            AudioFormat::new(44_100, 2, SampleFormat::I16),
            AudioFormat::new(48_000, 2, SampleFormat::I16),
            AudioFormat::new(48_000, 2, SampleFormat::F32),
        ];

        // Preferred format wins when the device offers it.
        let preferred = AudioFormat::new(48_000, 2, SampleFormat::F32);
        assert_eq!(
            negotiate_format(&available, Some(preferred)),
            Some(preferred)
        );

        // Unsupported preferred falls back to 48 kHz / 2 ch / i16.
        let unsupported = AudioFormat::new(32_000, 2, SampleFormat::I16);
        assert_eq!(
            negotiate_format(&available, Some(unsupported)),
            Some(AudioFormat::new(48_000, 2, SampleFormat::I16))
        );

        // Only 44.1 kHz left.
        let only_44k = vec![AudioFormat::new(44_100, 2, SampleFormat::I16)];
        assert_eq!(
            negotiate_format(&only_44k, None),
            Some(AudioFormat::new(44_100, 2, SampleFormat::I16))
        );

        // Nothing compatible -> None (caller keeps silent).
        let none = vec![AudioFormat::new(96_000, 1, SampleFormat::F32)];
        assert_eq!(negotiate_format(&none, None), None);
        assert_eq!(negotiate_format(&[], None), None);
    }

    #[test]
    fn channel_conversion_mono_stereo() {
        assert_eq!(
            convert_channels(&[10, -20, 30], 1, 2),
            vec![10, 10, -20, -20, 30, 30]
        );
        assert_eq!(convert_channels(&[100, 200, -10, 10], 2, 1), vec![150, 0]);
        // Identity and zero-channel edge cases.
        assert_eq!(convert_channels(&[1, 2, 3], 1, 1), vec![1, 2, 3]);
        assert_eq!(convert_channels(&[1, 2], 0, 2), vec![1, 2]);
        assert_eq!(convert_channels(&[1, 2], 2, 0), vec![1, 2]);
    }

    #[test]
    fn linear_resample_downsample_48k_to_24k() {
        // Four mono frames at 48 kHz -> two frames at 24 kHz taking every 2nd sample.
        let out = resample_linear(&[0, 1000, 2000, 3000], 48_000, 24_000, 1);
        assert_eq!(out, vec![0, 2000]);
    }

    #[test]
    fn linear_resample_interpolates_and_handles_stereo() {
        // 2 frames stereo at 50 Hz -> 3 output frames at 75 Hz (floor(2*75/50)=3).
        // Source positions: 0, 2/3, 4/3 (tail clamps to the last frame).
        let input = [0_i16, 100, 1000, 1100];
        let out = resample_linear(&input, 50, 75, 2);
        assert_eq!(out.len(), 6);
        assert_eq!(&out[0..2], &[0, 100]);
        // Position 2/3 interpolates frame 0 -> frame 1: 0 + 1000*2/3 = 667, 100 + 1000*2/3 = 767.
        assert_eq!(&out[2..4], &[667, 767]);
        // Position 4/3 clamps to the last frame.
        assert_eq!(&out[4..6], &[1000, 1100]);
        // Equal rates is an identity copy.
        assert_eq!(resample_linear(&input, 48_000, 48_000, 2), input.to_vec());
        // Empty input yields empty output.
        assert!(resample_linear(&[], 48_000, 44_100, 2).is_empty());
    }
}
