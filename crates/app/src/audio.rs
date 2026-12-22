#![cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    allow(dead_code)
)]
//! `--audio` diagnostics and shared audio report types.
//!
//! Host-independent parts (report model, text/JSON rendering, error mapping,
//! preview audio handle type) compile on every platform; the macOS CoreAudio
//! implementation lives in `macos_audio.rs`, Windows WASAPI in
//! `windows_audio.rs` and Linux ALSA in `linux_audio.rs`.

use std::fs;
use std::path::Path;

use openterface_kvm_essential_audio::{AudioError, AudioFormat, AudioLoopback, LoopbackStats};
use serde::Serialize;

pub const EXIT_OK: u8 = 0;
pub const EXIT_BACKEND: u8 = 1;
pub const EXIT_PERMISSION: u8 = 3;
pub const EXIT_NO_SIGNAL: u8 = 4;
pub const EXIT_NOT_FOUND: u8 = 5;
pub const EXIT_UNSUPPORTED: u8 = 6;

/// Options for `--audio` diagnostics.
#[derive(Debug, Clone)]
pub struct AudioOptions {
    /// CoreAudio input device UID override (auto-match Openterface when `None`).
    pub device: Option<String>,
    /// How long to run the loopback before reporting counters.
    pub duration_ms: u64,
    /// Output volume percentage `0..=100`.
    pub volume: u8,
    /// Start muted (output stays silent for the whole run).
    pub muted: bool,
}

impl Default for AudioOptions {
    fn default() -> Self {
        Self {
            device: None,
            duration_ms: 1_500,
            volume: 80,
            muted: false,
        }
    }
}

/// CoreAudio device entry in the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AudioDeviceView {
    pub uid: String,
    pub name: String,
    pub model_uid: String,
    pub manufacturer: String,
    pub transport: String,
    pub input_channels: u16,
    pub output_channels: u16,
    pub sample_rate: u32,
    pub is_default_input: bool,
    pub is_default_output: bool,
    pub matched_openterface: bool,
    pub selected_input: bool,
    pub selected_output: bool,
}

/// Loopback counters for one `--audio` run.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AudioCounters {
    pub status: String,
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
    pub volume: f32,
    pub muted: bool,
    pub latency_ms: u32,
    pub ring_capacity_samples: usize,
    pub resampling: bool,
    pub channel_conversion: bool,
    pub elapsed_ms: u64,
    pub last_error: Option<String>,
}

impl AudioCounters {
    pub fn from_stats(stats: &LoopbackStats, elapsed_ms: u64) -> Self {
        Self {
            status: stats.status.label().to_string(),
            frames_read: stats.frames_read,
            samples_read: stats.samples_read,
            chunks_processed: stats.chunks_processed,
            samples_written: stats.samples_written,
            frames_written: stats.frames_written,
            timeouts: stats.timeouts,
            underruns: stats.underruns,
            underrun_samples: stats.underrun_samples,
            overflows: stats.overflows,
            dropped_samples: stats.dropped_samples,
            resampled_chunks: stats.resampled_chunks,
            channel_conversion_chunks: stats.channel_conversion_chunks,
            disconnects: stats.disconnects,
            reconnects: stats.reconnects,
            source_errors: stats.source_errors,
            sink_errors: stats.sink_errors,
            output_peak: stats.output_peak,
            last_chunk_peak: stats.last_chunk_peak,
            volume: stats.volume,
            muted: stats.muted,
            latency_ms: stats.latency_ms,
            ring_capacity_samples: stats.ring_capacity_samples,
            resampling: stats.resampling,
            channel_conversion: stats.channel_conversion,
            elapsed_ms,
            last_error: stats.last_error.clone(),
        }
    }
}

/// Full `--audio` diagnostic report.
#[derive(Debug, Clone, Serialize)]
pub struct AudioReport {
    pub app_version: String,
    pub backend: String,
    pub ok: bool,
    pub exit_code: u8,
    pub authorization: Option<String>,
    pub permission_requested: bool,
    pub requested_device: Option<String>,
    pub selected_input: Option<String>,
    pub selection_reason: Option<String>,
    pub selected_output: Option<String>,
    pub output_selection_reason: Option<String>,
    pub input_format: Option<String>,
    pub output_format: Option<String>,
    pub latency_ms: Option<u32>,
    pub devices: Vec<AudioDeviceView>,
    pub counters: Option<AudioCounters>,
    pub error_kind: Option<String>,
    pub error: Option<String>,
}

impl AudioReport {
    pub fn new() -> Self {
        Self {
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            backend: "CoreAudio".to_string(),
            ok: false,
            exit_code: EXIT_BACKEND,
            authorization: None,
            permission_requested: false,
            requested_device: None,
            selected_input: None,
            selection_reason: None,
            selected_output: None,
            output_selection_reason: None,
            input_format: None,
            output_format: None,
            latency_ms: None,
            devices: Vec::new(),
            counters: None,
            error_kind: None,
            error: None,
        }
    }

    pub fn fail(&mut self, exit_code: u8, kind: &str, message: impl Into<String>) {
        self.ok = false;
        self.exit_code = exit_code;
        self.error_kind = Some(kind.to_string());
        self.error = Some(message.into());
    }

    pub fn succeed(&mut self) {
        self.ok = true;
        self.exit_code = EXIT_OK;
        self.error_kind = None;
        self.error = None;
    }
}

impl Default for AudioReport {
    fn default() -> Self {
        Self::new()
    }
}

/// Result of an `--audio` run: report plus process exit code.
#[derive(Debug, Clone)]
pub struct AudioOutcome {
    pub report: AudioReport,
    pub exit_code: u8,
}

/// Loopback owned by the preview window when audio is available.
///
/// The preview keeps this handle and controls volume/mute; dropping or
/// calling `stop` releases the CoreAudio endpoints on the audio thread.
pub struct PreviewAudio {
    pub loopback: AudioLoopback,
    pub input_uid: String,
    pub output_uid: String,
    pub input_format: AudioFormat,
    pub output_format: AudioFormat,
}

/// Route CoreAudio shim events/errors to an append-only log file.
pub fn set_diagnostic_log_path(path: Option<&Path>) {
    #[cfg(target_os = "macos")]
    {
        openterface_kvm_essential_audio::set_audio_log_path(path);
    }
    #[cfg(target_os = "linux")]
    {
        openterface_kvm_essential_audio::set_audio_log_path(path);
    }
    #[cfg(target_os = "windows")]
    {
        openterface_kvm_essential_audio::set_audio_log_path(path);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = path;
    }
}

/// Append `text` to a diagnostic log file, creating it when missing.
pub fn append_log(path: &Path, text: &str) -> Result<(), String> {
    use std::io::Write;
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|error| format!("failed to open {}: {error}", path.display()))?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.write_all(b"\n"))
        .map_err(|error| format!("failed to write {}: {error}", path.display()))
}

/// Run `--audio` diagnostics for the current host.
pub fn run(options: &AudioOptions) -> AudioOutcome {
    let mut report = AudioReport::new();
    #[cfg(target_os = "macos")]
    {
        crate::macos_audio::fill_and_run(&mut report, options);
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux_audio::fill_and_run(&mut report, options);
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_audio::fill_and_run(&mut report, options);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = options;
        report.backend = "none".to_string();
        report.fail(
            EXIT_UNSUPPORTED,
            "backend_unsupported",
            "native audio loopback is not implemented for this platform",
        );
    }
    let exit_code = report.exit_code;
    AudioOutcome { report, exit_code }
}

/// Prepare the audio loopback for the `--preview` window.
///
/// Audio is best-effort: any error is returned as a message so the preview can
/// keep streaming video while showing that audio stays silent.
pub fn prepare_preview_audio() -> Result<PreviewAudio, String> {
    #[cfg(target_os = "macos")]
    {
        crate::macos_audio::prepare_preview_audio()
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux_audio::prepare_preview_audio()
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_audio::prepare_preview_audio()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Err("audio loopback is not supported on this platform".to_string())
    }
}

/// Audio input endpoint keys belonging to Openterface devices (hot-plug
/// presence tracking).
pub fn present_audio_keys() -> Vec<String> {
    #[cfg(target_os = "macos")]
    {
        crate::macos_audio::present_audio_keys()
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux_audio::present_audio_keys()
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_audio::present_audio_keys()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Vec::new()
    }
}

/// Map an [`AudioError`] to `(exit_code, error_kind, message)` for reports.
pub fn map_audio_error(error: &AudioError) -> (u8, &'static str, String) {
    match error {
        AudioError::NotFound => (EXIT_NOT_FOUND, "not_found", error.to_string()),
        AudioError::PermissionDenied => (
            EXIT_PERMISSION,
            "permission_denied",
            audio_permission_message(error),
        ),
        AudioError::Busy => (
            EXIT_BACKEND,
            "busy",
            format!("{error}: the audio device is in use by another application"),
        ),
        AudioError::Disconnected => (EXIT_NO_SIGNAL, "disconnected", error.to_string()),
        AudioError::Timeout => (EXIT_NO_SIGNAL, "timeout", error.to_string()),
        AudioError::UnsupportedFormat => {
            (EXIT_UNSUPPORTED, "unsupported_format", error.to_string())
        }
        AudioError::NotStarted => (EXIT_BACKEND, "not_started", error.to_string()),
        AudioError::Backend(message) => (EXIT_BACKEND, "backend_error", message.clone()),
    }
}

fn audio_permission_message(error: &AudioError) -> String {
    #[cfg(target_os = "macos")]
    {
        format!(
            "{error}: grant Microphone access in System Settings > Privacy & Security > Microphone (or run the bundled app from scripts/macos-bundle.sh); audio stays silent without it"
        )
    }
    #[cfg(target_os = "linux")]
    {
        format!(
            "{error}: grant access to the audio device (add the user to the audio group and check /dev/snd and PipeWire/ALSA permissions); audio stays silent without it"
        )
    }
    #[cfg(target_os = "windows")]
    {
        format!(
            "{error}: enable microphone access for desktop apps in Windows Settings > Privacy & security > Microphone; audio stays silent without it"
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        format!("{error}: microphone permission is unavailable; audio stays silent without it")
    }
}

/// Render the report as human-readable text.
pub fn render_text(report: &AudioReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Openterface KVM Essential audio diagnostics ({})\n",
        report.backend
    ));
    out.push_str(&format!("app version: {}\n", report.app_version));
    if let Some(authorization) = &report.authorization {
        out.push_str(&format!(
            "authorization: {} (permission requested: {})\n",
            authorization,
            if report.permission_requested {
                "yes"
            } else {
                "no"
            }
        ));
    }
    if report.backend == "CoreAudio" {
        out.push_str(&format!("coreaudio devices: {}\n", report.devices.len()));
    } else {
        out.push_str(&format!("audio devices: {}\n", report.devices.len()));
    }
    for device in &report.devices {
        let mut flags: Vec<&str> = Vec::new();
        if device.matched_openterface {
            flags.push("openterface");
        }
        if device.is_default_input {
            flags.push("default-input");
        }
        if device.is_default_output {
            flags.push("default-output");
        }
        if device.selected_input {
            flags.push("selected-input");
        }
        if device.selected_output {
            flags.push("selected-output");
        }
        out.push_str(&format!(
            "  - {}  uid={}  model_uid={}  transport={}  in={}ch out={}ch rate={}Hz  flags={}\n",
            if device.name.is_empty() {
                "(unnamed)"
            } else {
                &device.name
            },
            device.uid,
            device.model_uid,
            device.transport,
            device.input_channels,
            device.output_channels,
            device.sample_rate,
            if flags.is_empty() {
                "-".to_string()
            } else {
                flags.join(",")
            }
        ));
    }
    if let Some(device) = &report.selected_input {
        out.push_str(&format!(
            "selected input: {} ({})\n",
            device,
            report.selection_reason.as_deref().unwrap_or("-")
        ));
    }
    if let Some(device) = &report.selected_output {
        out.push_str(&format!(
            "selected output: {} ({})\n",
            device,
            report.output_selection_reason.as_deref().unwrap_or("-")
        ));
    }
    if let Some(format) = &report.input_format {
        out.push_str(&format!("input format: {format}\n"));
    }
    if let Some(format) = &report.output_format {
        out.push_str(&format!("output format: {format}\n"));
    }
    if let Some(latency) = report.latency_ms {
        out.push_str(&format!("target latency: {latency} ms\n"));
    }
    if let Some(counters) = &report.counters {
        out.push_str(&format!("loopback: {}\n", counters.status));
        out.push_str(&format!(
            "  read: {} frames ({} samples), {} chunks\n",
            counters.frames_read, counters.samples_read, counters.chunks_processed
        ));
        out.push_str(&format!(
            "  written: {} frames ({} samples)\n",
            counters.frames_written, counters.samples_written
        ));
        out.push_str(&format!(
            "  timeouts={} underruns={} ({} samples) overflows={} dropped={}\n",
            counters.timeouts,
            counters.underruns,
            counters.underrun_samples,
            counters.overflows,
            counters.dropped_samples
        ));
        out.push_str(&format!(
            "  disconnects={} reconnects={} source_errors={} sink_errors={}\n",
            counters.disconnects, counters.reconnects, counters.source_errors, counters.sink_errors
        ));
        out.push_str(&format!(
            "  resampled_chunks={} channel_conversion_chunks={} resampling={} channel_conversion={}\n",
            counters.resampled_chunks,
            counters.channel_conversion_chunks,
            counters.resampling,
            counters.channel_conversion
        ));
        out.push_str(&format!(
            "  output peak={} last chunk peak={} volume={:.2} muted={}\n",
            counters.output_peak, counters.last_chunk_peak, counters.volume, counters.muted
        ));
        out.push_str(&format!(
            "  ring capacity={} samples latency={} ms\n",
            counters.ring_capacity_samples, counters.latency_ms
        ));
        out.push_str(&format!("  elapsed: {} ms\n", counters.elapsed_ms));
        if let Some(error) = &counters.last_error {
            out.push_str(&format!("  last error: {error}\n"));
        }
    }
    if let Some(error) = &report.error {
        out.push_str(&format!(
            "error [{}]: {error}\n",
            report.error_kind.as_deref().unwrap_or("error")
        ));
    }
    if report.ok {
        out.push_str("result: OK\n");
    } else {
        out.push_str(&format!(
            "result: FAILED (exit code {})\n",
            report.exit_code
        ));
    }
    out
}

/// Render the report as pretty JSON.
pub fn render_json(report: &AudioReport) -> String {
    serde_json::to_string_pretty(report).unwrap_or_else(|error| {
        format!(
            "{{\"app_version\":\"{}\",\"ok\":false,\"error\":\"json error: {error}\"}}",
            report.app_version
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use openterface_kvm_essential_audio::LoopbackStatus;

    fn sample_report() -> AudioReport {
        let mut report = AudioReport::new();
        report.authorization = Some("authorized".to_string());
        report.permission_requested = true;
        report.selected_input =
            Some("AppleUSBAudioEngine:MACROSILICON:USB3 Video:20210623:3".into());
        report.selection_reason = Some("matched:345f:2132".to_string());
        report.selected_output =
            Some("AppleUSBAudioEngine:Apple, Inc.:EarPods:FCC63476YV:1".into());
        report.output_selection_reason = Some("default-output".to_string());
        report.input_format = Some("48000Hz 2ch i16".to_string());
        report.output_format = Some("44100Hz 2ch i16".to_string());
        report.latency_ms = Some(60);
        report.devices.push(AudioDeviceView {
            uid: "AppleUSBAudioEngine:MACROSILICON:USB3 Video:20210623:3".into(),
            name: "USB2 Digital Audio".into(),
            model_uid: "USB3 Digital Audio:345F:2132".into(),
            manufacturer: "MACROSILICON".into(),
            transport: "usb".into(),
            input_channels: 2,
            output_channels: 0,
            sample_rate: 48_000,
            is_default_input: false,
            is_default_output: false,
            matched_openterface: true,
            selected_input: true,
            selected_output: false,
        });
        let stats = LoopbackStats {
            status: LoopbackStatus::Streaming,
            frames_read: 72_000,
            samples_read: 144_000,
            chunks_processed: 150,
            frames_written: 66_150,
            samples_written: 132_300,
            output_peak: 8_000,
            last_chunk_peak: 7_500,
            volume: 0.8,
            latency_ms: 60,
            ring_capacity_samples: 5_760,
            resampling: true,
            ..LoopbackStats::default()
        };
        report.counters = Some(AudioCounters::from_stats(&stats, 1_500));
        report.succeed();
        report
    }

    #[test]
    fn text_renderer_contains_all_sections() {
        let text = render_text(&sample_report());
        assert!(text.contains("Openterface KVM Essential audio diagnostics (CoreAudio)"));
        assert!(text.contains("authorization: authorized (permission requested: yes)"));
        assert!(text.contains("coreaudio devices: 1"));
        assert!(text.contains("model_uid=USB3 Digital Audio:345F:2132"));
        assert!(text.contains("flags=openterface,selected-input"));
        assert!(text.contains("selected input: AppleUSBAudioEngine:MACROSILICON:USB3 Video:20210623:3 (matched:345f:2132)"));
        assert!(text.contains("selected output: AppleUSBAudioEngine:Apple, Inc.:EarPods:FCC63476YV:1 (default-output)"));
        assert!(text.contains("input format: 48000Hz 2ch i16"));
        assert!(text.contains("output format: 44100Hz 2ch i16"));
        assert!(text.contains("target latency: 60 ms"));
        assert!(text.contains("loopback: streaming"));
        assert!(text.contains("read: 72000 frames (144000 samples), 150 chunks"));
        assert!(text.contains("written: 66150 frames (132300 samples)"));
        assert!(text.contains("timeouts=0 underruns=0 (0 samples) overflows=0 dropped=0"));
        assert!(text.contains("disconnects=0 reconnects=0 source_errors=0 sink_errors=0"));
        assert!(text.contains("output peak=8000 last chunk peak=7500 volume=0.80 muted=false"));
        assert!(text.contains("result: OK"));
    }

    #[test]
    fn failed_report_text_and_json_include_error_kind() {
        let mut report = AudioReport::new();
        report.fail(
            EXIT_PERMISSION,
            "permission_denied",
            "microphone access is denied",
        );
        let text = render_text(&report);
        assert!(text.contains("error [permission_denied]: microphone access is denied"));
        assert!(text.contains("result: FAILED (exit code 3)"));

        let json: serde_json::Value =
            serde_json::from_str(&render_json(&report)).expect("valid report json");
        assert_eq!(json["ok"], false);
        assert_eq!(json["exit_code"], 3);
        assert_eq!(json["error_kind"], "permission_denied");
        assert_eq!(json["backend"], "CoreAudio");
    }

    #[test]
    fn json_report_serializes_nested_fields() {
        let json: serde_json::Value =
            serde_json::from_str(&render_json(&sample_report())).expect("valid report json");
        assert_eq!(json["ok"], true);
        assert_eq!(
            json["selected_input"],
            "AppleUSBAudioEngine:MACROSILICON:USB3 Video:20210623:3"
        );
        assert_eq!(json["devices"][0]["matched_openterface"], true);
        assert_eq!(json["devices"][0]["input_channels"], 2);
        assert_eq!(json["counters"]["frames_read"], 72_000);
        assert_eq!(json["counters"]["ring_capacity_samples"], 5_760);
        assert_eq!(json["counters"]["status"], "streaming");
    }

    #[test]
    fn map_audio_error_covers_every_variant() {
        assert_eq!(map_audio_error(&AudioError::NotFound).0, EXIT_NOT_FOUND);
        assert_eq!(
            map_audio_error(&AudioError::PermissionDenied).0,
            EXIT_PERMISSION
        );
        assert_eq!(map_audio_error(&AudioError::Busy).0, EXIT_BACKEND);
        assert_eq!(map_audio_error(&AudioError::Disconnected).0, EXIT_NO_SIGNAL);
        assert_eq!(map_audio_error(&AudioError::Timeout).0, EXIT_NO_SIGNAL);
        assert_eq!(
            map_audio_error(&AudioError::UnsupportedFormat).0,
            EXIT_UNSUPPORTED
        );
        assert_eq!(map_audio_error(&AudioError::NotStarted).0, EXIT_BACKEND);
        assert_eq!(
            map_audio_error(&AudioError::Backend("oops".into())).0,
            EXIT_BACKEND
        );
    }
}
