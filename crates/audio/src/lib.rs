//! Audio format negotiation, bounded loopback ring buffer, gain/fade stage and
//! the [`AudioSource`] / [`AudioSink`] abstraction.
//!
//! Phase 0 contains the host-independent pipeline pieces (plan §3.6):
//!
//! ```text
//! UAC capture -> AudioRingBuffer (40-80 ms) -> GainStage (volume/mute/fade)
//!             -> format conversion/resampling -> speaker sink
//! ```
//!
//! Native backends (WASAPI / ALSA / CoreAudio) plug into [`AudioSource`] and
//! [`AudioSink`] in Phase 4. Phase 0 ships scriptable fakes so the pipeline can
//! be tested without audio hardware.

pub mod format;
pub mod gain;
pub mod ring;
pub mod source;

pub use format::{
    convert_channels, default_preferences, negotiate_format, resample_linear, AudioFormat,
    SampleFormat, TARGET_LATENCY_MS,
};
pub use gain::GainStage;
pub use ring::{AudioRingBuffer, RingStats};
pub use source::{AudioError, AudioSink, AudioSource, FakeAudioSink, FakeAudioSource};
