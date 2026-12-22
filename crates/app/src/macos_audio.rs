//! macOS CoreAudio path for `--audio` diagnostics and `--preview` audio.
//!
//! Mirrors `macos_video.rs`: enumerate CoreAudio devices, match the
//! Openterface USB audio input (never the system default microphone), select
//! the system default output, negotiate I16 formats, acquire microphone TCC
//! permission and run the shared [`AudioLoopback`] pipeline for a bounded
//! duration.

use std::thread;
use std::time::{Duration, Instant};

use openterface_kvm_essential_audio::{
    authorization_status, default_latency_ms, device_mentions_openterface, is_openterface_usb_id,
    list_coreaudio_devices, match_audio_input, negotiate_device_format, parse_model_uid_vid_pid,
    request_permission, select_audio_output, AudioAuthorization, AudioDeviceDescriptor,
    AudioFormat, AudioLoopback, CoreAudioSink, CoreAudioSource, LoopbackOptions, LoopbackStatus,
    SampleFormat,
};

use crate::audio::{
    map_audio_error, AudioCounters, AudioDeviceView, AudioOptions, AudioReport, PreviewAudio,
    EXIT_BACKEND, EXIT_NOT_FOUND, EXIT_NO_SIGNAL, EXIT_PERMISSION, EXIT_UNSUPPORTED,
};

const PERMISSION_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

fn is_openterface_device(device: &AudioDeviceDescriptor) -> bool {
    parse_model_uid_vid_pid(&device.model_uid)
        .is_some_and(|(vendor, product)| is_openterface_usb_id(vendor, product))
        || device_mentions_openterface(device)
}

fn device_view(device: &AudioDeviceDescriptor) -> AudioDeviceView {
    AudioDeviceView {
        uid: device.uid.clone(),
        name: device.name.clone(),
        model_uid: device.model_uid.clone(),
        manufacturer: device.manufacturer.clone(),
        transport: device.transport.clone(),
        input_channels: device.input_channels,
        output_channels: device.output_channels,
        sample_rate: device.sample_rate,
        is_default_input: device.is_default_input,
        is_default_output: device.is_default_output,
        matched_openterface: is_openterface_device(device),
        selected_input: false,
        selected_output: false,
    }
}

fn permission_message(status_text: &str, denied_request: bool) -> String {
    let reason = if denied_request {
        format!("the macOS microphone permission request was denied (TCC status {status_text})")
    } else {
        format!("macOS microphone access is {status_text}")
    };
    format!(
        "{reason}. Grant Microphone access in System Settings > Privacy & Security > Microphone, or run the bundled app created by scripts/macos-bundle.sh; audio stays silent without it"
    )
}

/// Returns the resulting status, whether a TCC request was made, and an error
/// when microphone access is not available.
fn acquire_permission() -> (AudioAuthorization, bool, Option<(u8, &'static str, String)>) {
    let status = authorization_status();
    match status {
        AudioAuthorization::Authorized => (status, false, None),
        AudioAuthorization::NotDetermined => match request_permission(PERMISSION_TIMEOUT) {
            Ok(true) => (AudioAuthorization::Authorized, true, None),
            Ok(false) => {
                let current = authorization_status();
                (
                    current,
                    true,
                    Some((
                        EXIT_PERMISSION,
                        "permission_denied",
                        permission_message(current.as_str(), true),
                    )),
                )
            }
            Err(_) => {
                let current = authorization_status();
                (
                    current,
                    true,
                    Some((
                        EXIT_PERMISSION,
                        "permission_denied",
                        format!(
                            "timed out waiting {}s for the macOS microphone permission decision. Grant Microphone access in System Settings > Privacy & Security > Microphone, or run the bundled app created by scripts/macos-bundle.sh; audio stays silent without it",
                            PERMISSION_TIMEOUT.as_secs()
                        ),
                    )),
                )
            }
        },
        other => (
            other,
            false,
            Some((
                EXIT_PERMISSION,
                "permission_denied",
                permission_message(other.as_str(), false),
            )),
        ),
    }
}

fn output_format_for(device: &AudioDeviceDescriptor) -> Option<AudioFormat> {
    negotiate_device_format(device.sample_rate, device.output_channels)
}

fn loopback_chunk_frames(format: AudioFormat) -> u32 {
    (format.sample_rate / 100).max(1)
}

fn build_loopback_options(input_format: AudioFormat, volume: f32, muted: bool) -> LoopbackOptions {
    LoopbackOptions {
        latency_ms: default_latency_ms(),
        chunk_frames: loopback_chunk_frames(input_format),
        volume: volume.clamp(0.0, 1.0),
        muted,
        ..LoopbackOptions::default()
    }
}

/// Fill `report` with enumeration/permission/loopback results from CoreAudio.
pub fn fill_and_run(report: &mut AudioReport, options: &AudioOptions) {
    report.backend = "CoreAudio".to_string();
    report.requested_device = options.device.clone();
    report.latency_ms = Some(default_latency_ms());

    let devices = list_coreaudio_devices();
    report.devices = devices.iter().map(device_view).collect();

    let selection = match match_audio_input(&devices, options.device.as_deref()) {
        Ok(selection) => selection,
        Err(error) => {
            let (code, kind) = match error {
                openterface_kvm_essential_audio::AudioMatchError::NotFound(_) => {
                    (EXIT_NOT_FOUND, "not_found")
                }
                openterface_kvm_essential_audio::AudioMatchError::Unsupported(_) => {
                    (EXIT_UNSUPPORTED, "unsupported_format")
                }
            };
            report.fail(code, kind, error.to_string());
            return;
        }
    };
    report.selected_input = Some(selection.uid.clone());
    report.selection_reason = Some(selection.reason.clone());
    if let Some(view) = report.devices.get_mut(selection.index) {
        view.selected_input = true;
    }

    let output_index = match select_audio_output(&devices) {
        Some(index) => index,
        None => {
            report.fail(
                EXIT_NOT_FOUND,
                "no_default_output",
                "no system default audio output device with playback channels was found",
            );
            return;
        }
    };
    let output_device = &devices[output_index];
    report.selected_output = Some(output_device.uid.clone());
    report.output_selection_reason = Some("default-output".to_string());
    if let Some(view) = report.devices.get_mut(output_index) {
        view.selected_output = true;
    }

    let input_device = &devices[selection.index];
    let Some(input_format) =
        negotiate_device_format(input_device.sample_rate, input_device.input_channels)
    else {
        report.fail(
            EXIT_UNSUPPORTED,
            "unsupported_format",
            format!(
                "audio input device {} ({}Hz, {}ch) exposes no supported I16 format",
                input_device.uid, input_device.sample_rate, input_device.input_channels
            ),
        );
        return;
    };
    let output_format =
        output_format_for(output_device).unwrap_or(AudioFormat::new(48_000, 2, SampleFormat::I16));
    report.input_format = Some(input_format.to_string());
    report.output_format = Some(output_format.to_string());

    let (status, requested, permission_error) = acquire_permission();
    report.authorization = Some(status.as_str().to_string());
    report.permission_requested = requested;
    if let Some((code, kind, message)) = permission_error {
        report.fail(code, kind, message);
        return;
    }

    let source = match CoreAudioSource::open(&selection.uid, input_format) {
        Ok(source) => source,
        Err(error) => {
            let (code, kind, message) = map_audio_error(&error);
            report.fail(code, kind, message);
            return;
        }
    };
    let sink = match CoreAudioSink::open(Some(&output_device.uid), output_format) {
        Ok(sink) => sink,
        Err(error) => {
            let (code, kind, message) = map_audio_error(&error);
            report.fail(code, kind, message);
            return;
        }
    };
    let loopback_options = build_loopback_options(
        input_format,
        f32::from(options.volume.min(100)) / 100.0,
        options.muted,
    );
    let mut loopback =
        match AudioLoopback::start(Box::new(source), Box::new(sink), loopback_options) {
            Ok(loopback) => loopback,
            Err(error) => {
                let (code, kind, message) = map_audio_error(&error);
                report.fail(code, kind, message);
                return;
            }
        };

    let started = Instant::now();
    let deadline = started + Duration::from_millis(options.duration_ms.max(1));
    while Instant::now() < deadline {
        let status = loopback.stats().status;
        if matches!(status, LoopbackStatus::Failed(_)) {
            break;
        }
        thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
    }
    let elapsed_ms = started.elapsed().as_millis() as u64;
    let mut stats = loopback.stats();
    loopback.stop();
    if matches!(stats.status, LoopbackStatus::Starting) {
        stats.status = LoopbackStatus::Stopped;
    }
    report.counters = Some(AudioCounters::from_stats(&stats, elapsed_ms));

    match &stats.status {
        LoopbackStatus::Failed(message) => {
            let lowercase = message.to_lowercase();
            if lowercase.contains("permission") {
                report.fail(
                    EXIT_PERMISSION,
                    "permission_denied",
                    permission_message("denied", false),
                );
            } else if lowercase.contains("unsupported") {
                report.fail(EXIT_UNSUPPORTED, "unsupported_format", message.clone());
            } else {
                report.fail(EXIT_BACKEND, "loopback_failed", message.clone());
            }
        }
        _ if stats.frames_written == 0 => {
            report.fail(
                EXIT_NO_SIGNAL,
                "timeout",
                format!(
                    "no audio frames were looped back within {} ms (frames_read={}, status={})",
                    options.duration_ms,
                    stats.frames_read,
                    stats.status.label()
                ),
            );
        }
        _ => report.succeed(),
    }
}

/// Prepare and start the audio loopback used by the `--preview` window.
///
/// Any failure is returned as a message: the preview keeps streaming video and
/// simply reports that audio stays silent.
pub fn present_audio_keys() -> Vec<String> {
    list_coreaudio_devices()
        .into_iter()
        .filter(|device| device.has_input() && is_openterface_device(device))
        .map(|device| device.uid)
        .collect()
}

/// Prepare and start the audio loopback used by the `--preview` window.
///
/// Any failure is returned as a message: the preview keeps streaming video and
/// simply reports that audio stays silent.
pub fn prepare_preview_audio() -> Result<PreviewAudio, String> {
    let devices = list_coreaudio_devices();
    let selection = match_audio_input(&devices, None).map_err(|error| error.to_string())?;
    let output_index = select_audio_output(&devices)
        .ok_or_else(|| "no default audio output device".to_string())?;
    let input_device = &devices[selection.index];
    let output_device = &devices[output_index];
    let input_format =
        negotiate_device_format(input_device.sample_rate, input_device.input_channels).ok_or_else(
            || {
                format!(
                    "audio input device {} exposes no supported I16 format",
                    input_device.uid
                )
            },
        )?;
    let output_format =
        output_format_for(output_device).unwrap_or(AudioFormat::new(48_000, 2, SampleFormat::I16));

    match authorization_status() {
        AudioAuthorization::Authorized => {}
        AudioAuthorization::NotDetermined => match request_permission(PERMISSION_TIMEOUT) {
            Ok(true) => {}
            Ok(false) => {
                return Err(
                    "microphone permission denied; audio stays silent (grant Microphone access in System Settings > Privacy & Security > Microphone)"
                        .to_string(),
                )
            }
            Err(_) => {
                return Err(
                    "timed out waiting for microphone permission; audio stays silent".to_string(),
                )
            }
        },
        other => {
            return Err(format!(
                "microphone access is {}; audio stays silent",
                other.as_str()
            ))
        }
    }

    let source = CoreAudioSource::open(&selection.uid, input_format)
        .map_err(|error| map_audio_error(&error).2)?;
    let sink = CoreAudioSink::open(Some(&output_device.uid), output_format)
        .map_err(|error| map_audio_error(&error).2)?;
    // First connect starts muted; the preview schedules the fade-in.
    let options = build_loopback_options(input_format, 0.8, true);
    let loopback = AudioLoopback::start(Box::new(source), Box::new(sink), options)
        .map_err(|error| map_audio_error(&error).2)?;
    Ok(PreviewAudio {
        loopback,
        input_uid: selection.uid,
        output_uid: output_device.uid.clone(),
        input_format,
        output_format,
    })
}

/// Convert a loopback failure status into a `(exit_code, kind, message)` tuple.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn map_loopback_failure(status: &LoopbackStatus) -> Option<(u8, &'static str, String)> {
    match status {
        LoopbackStatus::Failed(message) => {
            let lowercase = message.to_lowercase();
            if lowercase.contains("permission") {
                Some((
                    EXIT_PERMISSION,
                    "permission_denied",
                    permission_message("denied", false),
                ))
            } else if lowercase.contains("unsupported") {
                Some((EXIT_UNSUPPORTED, "unsupported_format", message.clone()))
            } else if lowercase.contains("not found") {
                Some((EXIT_NOT_FOUND, "not_found", message.clone()))
            } else {
                Some((EXIT_BACKEND, "loopback_failed", message.clone()))
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_message_mentions_microphone_settings_and_bundle() {
        let message = permission_message("denied", false);
        assert!(message.contains("denied"));
        assert!(message.contains("Privacy & Security > Microphone"));
        assert!(message.contains("scripts/macos-bundle.sh"));
        let request_message = permission_message("not-determined", true);
        assert!(request_message.contains("permission request was denied"));
    }

    #[test]
    fn loopback_chunk_is_ten_milliseconds_at_device_rate() {
        assert_eq!(
            loopback_chunk_frames(AudioFormat::new(48_000, 2, SampleFormat::I16)),
            480
        );
        assert_eq!(
            loopback_chunk_frames(AudioFormat::new(44_100, 2, SampleFormat::I16)),
            441
        );
        assert_eq!(
            loopback_chunk_frames(AudioFormat::new(96_000, 2, SampleFormat::I16)),
            960
        );
    }

    #[test]
    fn loopback_options_clamp_volume_and_keep_latency() {
        let format = AudioFormat::new(48_000, 2, SampleFormat::I16);
        let options = build_loopback_options(format, 1.7, true);
        assert_eq!(options.volume, 1.0);
        assert!(options.muted);
        assert_eq!(options.latency_ms, default_latency_ms());
        assert_eq!(options.chunk_frames, 480);
    }

    #[test]
    fn loopback_failure_maps_to_exit_codes() {
        assert_eq!(
            map_loopback_failure(&LoopbackStatus::Failed("permission denied".into()))
                .unwrap()
                .0,
            EXIT_PERMISSION
        );
        assert_eq!(
            map_loopback_failure(&LoopbackStatus::Failed("unsupported format".into()))
                .unwrap()
                .0,
            EXIT_UNSUPPORTED
        );
        assert_eq!(
            map_loopback_failure(&LoopbackStatus::Failed("device not found".into()))
                .unwrap()
                .0,
            EXIT_NOT_FOUND
        );
        assert_eq!(
            map_loopback_failure(&LoopbackStatus::Failed("boom".into()))
                .unwrap()
                .0,
            EXIT_BACKEND
        );
        assert!(map_loopback_failure(&LoopbackStatus::Streaming).is_none());
    }
}
