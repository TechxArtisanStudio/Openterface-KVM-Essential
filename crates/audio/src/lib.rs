//! Audio format negotiation, bounded loopback ring buffer, gain/fade stage,
//! pure device matching and the [`AudioSource`] / [`AudioSink`] abstraction.
//!
//! Phase 0/4 pipeline (plan §3.6):
//!
//! ```text
//! UAC capture -> AudioRingBuffer (40-80 ms) -> GainStage (volume/mute/fade)
//!             -> channel conversion/resampling -> speaker sink
//! ```
//!
//! - Pure/host-independent: [`format`], [`ring`], [`gain`], [`matching`],
//!   [`loopback`] (including the [`AudioLoopback`] background thread).
//! - macOS: [`macos`] wraps the CoreAudio HAL / AudioUnit shim
//!   (`CoreAudioSource` / `CoreAudioSink` + TCC microphone permission).
//! - Linux: [`alsa`] dynamically loads `libasound.so.2` and enumerates
//!   `/proc/asound` + `/sys/class/sound` (`AlsaSource` / `AlsaSink`).
//! - Fakes: [`FakeAudioSource`] / [`FakeAudioSink`] drive the loopback tests.

pub mod format;
pub mod gain;
pub mod loopback;
pub mod matching;
pub mod ring;
pub mod source;

#[cfg(target_os = "linux")]
pub mod alsa;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;

pub use format::{
    convert_channels, default_preferences, negotiate_format, resample_linear, AudioFormat,
    SampleFormat, TARGET_LATENCY_MS,
};
pub use gain::GainStage;
pub use loopback::{
    AudioLoopback, LoopbackOptions, LoopbackProcessor, LoopbackStats, LoopbackStatus,
};
pub use matching::{
    default_latency_ms, device_mentions_openterface, is_openterface_usb_id, match_audio_input,
    negotiate_device_format, parse_model_uid_vid_pid, select_audio_output, AudioDeviceDescriptor,
    AudioInputSelection, AudioMatchError, OPENTERFACE_USB_IDS,
};
pub use ring::{AudioRingBuffer, RingStats};
pub use source::{AudioError, AudioSink, AudioSource, FakeAudioSink, FakeAudioSource};

#[cfg(target_os = "linux")]
pub use alsa::{list_alsa_devices, set_log_path as set_audio_log_path, AlsaSink, AlsaSource};

#[cfg(target_os = "macos")]
pub use macos::{
    authorization_status, default_output_uid, list_coreaudio_devices, request_permission,
    set_log_path as set_audio_log_path, AudioAuthorization, CoreAudioSink, CoreAudioSource,
};

#[cfg(target_os = "windows")]
pub use windows::{
    list_wasapi_devices, set_log_path as set_audio_log_path, WasapiSink, WasapiSource,
};
