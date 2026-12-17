//! Volume / mute / fade stage for the loopback pipeline.

/// Applies a per-frame linear gain ramp to interleaved `i16` samples.
///
/// A new stage starts silent (`current_gain == 0`) and fades in to the
/// configured volume on its first processed frames, avoiding clicks on connect.
/// Muting ramps the gain down to zero; unmuting ramps it back up. Each
/// transition takes `fade_frames` frames.
#[derive(Debug, Clone)]
pub struct GainStage {
    channels: u16,
    fade_frames: u32,
    volume: f32,
    muted: bool,
    current_gain: f32,
}

impl GainStage {
    /// Default fade length: 10 ms at 48 kHz (480 frames).
    pub const DEFAULT_FADE_FRAMES: u32 = 480;

    pub fn new(channels: u16) -> Self {
        Self::with_fade(channels, Self::DEFAULT_FADE_FRAMES)
    }

    pub fn with_fade(channels: u16, fade_frames: u32) -> Self {
        Self {
            channels: channels.max(1),
            fade_frames,
            volume: 1.0,
            muted: false,
            current_gain: 0.0,
        }
    }

    pub fn channels(&self) -> u16 {
        self.channels
    }

    /// Linear volume in `0.0..=1.0`.
    pub fn volume(&self) -> f32 {
        self.volume
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
    }

    pub fn is_muted(&self) -> bool {
        self.muted
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }

    /// Current smoothed gain (post-processing state).
    pub fn current_gain(&self) -> f32 {
        self.current_gain
    }

    /// Drop the gain back to silence so the next processed frames fade in
    /// again (device switch / reconnect).
    pub fn reset(&mut self) {
        self.current_gain = 0.0;
    }

    /// Target gain the ramp is heading to.
    pub fn target_gain(&self) -> f32 {
        if self.muted {
            0.0
        } else {
            self.volume
        }
    }

    /// True once the ramp has reached its target.
    pub fn is_settled(&self) -> bool {
        (self.current_gain - self.target_gain()).abs() < f32::EPSILON
    }

    /// Process whole interleaved frames in place; a trailing partial frame is
    /// left unscaled.
    pub fn process(&mut self, samples: &mut [i16]) {
        let channels = usize::from(self.channels);
        if self.fade_frames == 0 {
            self.current_gain = self.target_gain();
        }
        let step = if self.fade_frames == 0 {
            1.0
        } else {
            1.0 / self.fade_frames as f32
        };
        for frame in samples.chunks_exact_mut(channels) {
            let gain = self.current_gain;
            self.advance(step);
            if (gain - 1.0).abs() < f32::EPSILON {
                continue;
            }
            for sample in frame.iter_mut() {
                let scaled = f32::from(*sample) * gain;
                *sample = scaled
                    .round()
                    .clamp(f32::from(i16::MIN), f32::from(i16::MAX))
                    as i16;
            }
        }
    }

    fn advance(&mut self, step: f32) {
        let target = self.target_gain();
        if self.current_gain < target {
            self.current_gain = (self.current_gain + step).min(target);
        } else if self.current_gain > target {
            self.current_gain = (self.current_gain - step).max(target);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fades_in_from_silence() {
        let mut stage = GainStage::with_fade(1, 4);
        assert_eq!(stage.current_gain(), 0.0);
        let mut samples = [1000i16, 1000, 1000, 1000, 1000];
        stage.process(&mut samples);
        // Gains per frame: 0.0, 0.25, 0.5, 0.75, 1.0.
        assert_eq!(samples, [0, 250, 500, 750, 1000]);
        assert!(stage.is_settled());
        assert_eq!(stage.current_gain(), 1.0);
    }

    #[test]
    fn mute_fades_out_and_unmute_fades_in() {
        let mut stage = GainStage::with_fade(1, 4);
        // Settle at full volume first.
        let mut warmup = [1000i16; 4];
        stage.process(&mut warmup);
        assert_eq!(stage.current_gain(), 1.0);

        stage.set_muted(true);
        let mut samples = [1000i16, 1000, 1000, 1000, 1000];
        stage.process(&mut samples);
        // Gains: 1.0, 0.75, 0.5, 0.25, 0.0.
        assert_eq!(samples, [1000, 750, 500, 250, 0]);
        assert!(stage.is_settled());
        assert_eq!(stage.current_gain(), 0.0);

        // Fully muted stays silent.
        let mut silent = [12345i16; 3];
        stage.process(&mut silent);
        assert_eq!(silent, [0, 0, 0]);

        stage.set_muted(false);
        let mut resume = [1000i16, 1000, 1000, 1000, 1000];
        stage.process(&mut resume);
        assert_eq!(resume, [0, 250, 500, 750, 1000]);
    }

    #[test]
    fn volume_applies_per_frame_across_stereo_channels() {
        let mut stage = GainStage::with_fade(2, 0);
        stage.set_volume(0.5);
        let mut samples = [1000i16, -1000, 2000, -2000];
        stage.process(&mut samples);
        assert_eq!(samples, [500, -500, 1000, -1000]);
        assert!(stage.is_settled());

        // Trailing partial frame is left untouched.
        let mut partial = [800i16, 800, 123];
        stage.process(&mut partial);
        assert_eq!(partial, [400, 400, 123]);
        // Volume clamps into 0..=1.
        stage.set_volume(2.5);
        assert_eq!(stage.volume(), 1.0);
        stage.set_volume(-1.0);
        assert_eq!(stage.volume(), 0.0);
    }

    #[test]
    fn zero_fade_switches_immediately() {
        let mut stage = GainStage::with_fade(1, 0);
        let mut samples = [500i16, 600];
        stage.process(&mut samples);
        assert_eq!(samples, [500, 600]);
        stage.set_muted(true);
        let mut muted = [500i16];
        stage.process(&mut muted);
        assert_eq!(muted, [0]);
        assert!(stage.is_settled());
    }
}
