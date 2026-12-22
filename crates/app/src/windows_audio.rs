//! Windows WASAPI path for `--audio` diagnostics and `--preview` audio.
//!
//! Mirrors `macos_audio.rs`: enumerate WASAPI endpoints, match the
//! Openterface USB audio input (never the system default microphone), select
//! the system default output, negotiate I16 formats and run the shared
//! [`AudioLoopback`] pipeline for a bounded duration.

use std::thread;
use std::time::{Duration, Instant};

use openterface_kvm_essential_audio::{
    default_latency_ms, device_mentions_openterface, is_openterface_usb_id, list_wasapi_devices,
    match_audio_input, negotiate_device_format, parse_model_uid_vid_pid, select_audio_output,
    AudioDeviceDescriptor, AudioFormat, AudioLoopback, AudioSink, AudioSource, LoopbackOptions,
    LoopbackStatus, SampleFormat, WasapiSink, WasapiSource,
};

use crate::audio::{
    map_audio_error, AudioCounters, AudioDeviceView, AudioOptions, AudioReport, PreviewAudio,
    EXIT_BACKEND, EXIT_NOT_FOUND, EXIT_NO_SIGNAL, EXIT_PERMISSION, EXIT_UNSUPPORTED,
};

const POLL_INTERVAL: Duration = Duration::from_millis(20);

fn is_openterface_device(device: &AudioDeviceDescriptor) -> bool {
    if let (Some(vendor), Some(product)) = (device.vendor_id, device.product_id) {
        if is_openterface_usb_id(vendor, product) {
            return true;
        }
    }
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

fn permission_message() -> String {
    "microphone access is denied; audio stays silent (enable microphone access for desktop apps in Windows Settings > Privacy & security > Microphone)"
        .to_string()
}

/// Fill `report` with enumeration/loopback results from WASAPI.
pub fn fill_and_run(report: &mut AudioReport, options: &AudioOptions) {
    report.backend = "WASAPI".to_string();
    report.requested_device = options.device.clone();
    report.latency_ms = Some(default_latency_ms());

    let devices = list_wasapi_devices();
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

    let source = match WasapiSource::open(&selection.uid, input_format) {
        Ok(source) => source,
        Err(error) => {
            let (code, kind, message) = map_audio_error(&error);
            report.fail(code, kind, message);
            return;
        }
    };
    let input_format = source.format();
    let sink = match WasapiSink::open(None, output_format) {
        Ok(sink) => sink,
        Err(error) => {
            let (code, kind, message) = map_audio_error(&error);
            report.fail(code, kind, message);
            return;
        }
    };
    let output_format = sink.format();
    report.input_format = Some(input_format.to_string());
    report.output_format = Some(output_format.to_string());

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
    loopback.stop();
    let mut stats = loopback.stats();
    if matches!(stats.status, LoopbackStatus::Stopped) && stats.frames_written > 0 {
        stats.status = LoopbackStatus::Streaming;
    } else if matches!(stats.status, LoopbackStatus::Starting) {
        stats.status = LoopbackStatus::Stopped;
    }
    report.counters = Some(AudioCounters::from_stats(&stats, elapsed_ms));

    match &stats.status {
        LoopbackStatus::Failed(message) => {
            let lowercase = message.to_lowercase();
            if lowercase.contains("permission") {
                report.fail(EXIT_PERMISSION, "permission_denied", permission_message());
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

/// Endpoint uids of present Openterface audio inputs (hot-plug tracking).
pub fn present_audio_keys() -> Vec<String> {
    list_wasapi_devices()
        .into_iter()
        .filter(|device| device.has_input() && is_openterface_device(device))
        .map(|device| device.uid)
        .collect()
}

/// Prepare and start the audio loopback used by the `--preview` window.
pub fn prepare_preview_audio() -> Result<PreviewAudio, String> {
    let devices = list_wasapi_devices();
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

    let source = WasapiSource::open(&selection.uid, input_format)
        .map_err(|error| map_audio_error(&error).2)?;
    let sink = WasapiSink::open(None, output_format).map_err(|error| map_audio_error(&error).2)?;
    let input_format = source.format();
    let output_format = sink.format();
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
#[allow(dead_code)]
pub(crate) fn map_loopback_failure(status: &LoopbackStatus) -> Option<(u8, &'static str, String)> {
    match status {
        LoopbackStatus::Failed(message) => {
            let lowercase = message.to_lowercase();
            if lowercase.contains("permission") {
                Some((EXIT_PERMISSION, "permission_denied", permission_message()))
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

    fn descriptor(
        uid: &str,
        name: &str,
        vendor_id: Option<u16>,
        product_id: Option<u16>,
    ) -> AudioDeviceDescriptor {
        AudioDeviceDescriptor {
            uid: uid.to_string(),
            name: name.to_string(),
            model_uid: String::new(),
            manufacturer: String::new(),
            transport: "usb".to_string(),
            input_channels: 2,
            output_channels: 0,
            sample_rate: 48_000,
            is_default_input: false,
            is_default_output: false,
            vendor_id,
            product_id,
        }
    }

    #[test]
    fn identifies_openterface_endpoints_by_usb_ids_or_name() {
        let by_id = descriptor(
            r"{0.0.1.00000000}.{146a655c-7333-4d17-b937-26d476dc4975}",
            "数字音频接口 (OpenterfaceA)",
            Some(0x345F),
            Some(0x2132),
        );
        assert!(is_openterface_device(&by_id));
        let by_name = descriptor(
            r"{0.0.1.00000000}.{00000000-0000-0000-0000-000000000001}",
            "USB Audio (OpenterfaceA)",
            None,
            None,
        );
        assert!(is_openterface_device(&by_name));
        let builtin = descriptor(
            r"{0.0.1.00000000}.{08cc88f4-e99e-4909-8aea-bb91d158e564}",
            "麦克风 (Realtek Audio)",
            Some(0x10EC),
            Some(0x0256),
        );
        assert!(!is_openterface_device(&builtin));
    }

    #[test]
    fn loopback_options_and_failure_mapping() {
        let input = AudioFormat::new(48_000, 2, SampleFormat::I16);
        let options = build_loopback_options(input, 1.5, true);
        assert_eq!(options.latency_ms, default_latency_ms());
        assert_eq!(options.chunk_frames, 480);
        assert_eq!(options.volume, 1.0);
        assert!(options.muted);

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
