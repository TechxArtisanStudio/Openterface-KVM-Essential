//! `--screenshot` one-shot capture mode (headless, no egui window).
//!
//! Reuses [`video::prepare_preview`] for device selection / permission and
//! [`CapturePipeline`] for decoding, then encodes one frame via
//! `openterface_kvm_essential_video::snapshot` and saves it atomically through
//! [`crate::snapshots`]. Exit codes follow the `--video` convention.

use std::path::Path;
use std::time::{Duration, Instant};

use openterface_kvm_essential_video::{
    encode_snapshot, CapturePipeline, Frame, PipelineOptions, PipelineStatus, Snapshot,
    SnapshotError, SnapshotFormat, SnapshotRegion, SnapshotRequest, VideoFormat,
};
use serde::Serialize;

use crate::snapshots::{
    expand_tilde, now_unix_ms, record_last_screenshot, resolve_screenshot_dir,
    resolve_snapshot_format, save_screenshot, save_screenshot_to_path, SavedScreenshot,
};
use crate::video::{
    map_video_error, prepare_preview, PreviewSource, EXIT_BACKEND, EXIT_NO_SIGNAL, EXIT_OK,
    EXIT_PERMISSION, EXIT_UNSUPPORTED,
};

/// Default JPEG quality for `--screenshot` (matches [`SnapshotRequest::default`]).
pub const DEFAULT_QUALITY: u8 = 85;
/// Pipeline frame wait used while waiting for the first screenshot frame.
const PIPELINE_FRAME_TIMEOUT: Duration = Duration::from_millis(100);
/// Reconnect delay while waiting for a frame after a transient source error.
const PIPELINE_RECONNECT_DELAY: Duration = Duration::from_millis(150);
/// Consecutive timeouts before the pipeline reports no signal.
const PIPELINE_NO_SIGNAL_AFTER: u32 = 10;
/// Maximum time one `wait_newer` wait blocks before re-checking status/deadline.
const WAIT_SLICE: Duration = Duration::from_millis(25);

/// Options for `--screenshot`.
#[derive(Debug, Clone)]
pub struct ScreenshotOptions {
    pub device: Option<String>,
    pub timeout_ms: u64,
    pub output: Option<String>,
    /// Explicit `--format png|jpg`; when `None`, a `.jpg`/`.jpeg` output
    /// extension selects JPEG and everything else uses PNG.
    pub format: Option<SnapshotFormat>,
    /// JPEG quality (1-100); ignored for PNG.
    pub quality: u8,
    /// Optional crop rectangle in source video pixels.
    pub region: Option<SnapshotRegion>,
    /// Optional maximum output width (never upscales).
    pub max_width: Option<u32>,
}

impl Default for ScreenshotOptions {
    fn default() -> Self {
        Self {
            device: None,
            timeout_ms: 5_000,
            output: None,
            format: None,
            quality: DEFAULT_QUALITY,
            region: None,
            max_width: None,
        }
    }
}

/// Machine-readable `--screenshot` report (printed as JSON with `--json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScreenshotReport {
    pub ok: bool,
    pub exit_code: u8,
    pub output: Option<String>,
    pub format: Option<String>,
    pub mime: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub source_width: Option<u32>,
    pub source_height: Option<u32>,
    pub sequence: Option<u64>,
    pub age_ms: Option<u64>,
    pub bytes: Option<usize>,
    pub saved_at_unix_ms: Option<u64>,
    pub requested_device: Option<String>,
    pub device: Option<String>,
    pub selection_reason: Option<String>,
    pub negotiated_format: Option<String>,
    pub elapsed_ms: u64,
    pub error_kind: Option<String>,
    pub error: Option<String>,
}

impl ScreenshotReport {
    fn new(options: &ScreenshotOptions) -> Self {
        Self {
            ok: false,
            exit_code: EXIT_BACKEND,
            output: None,
            format: None,
            mime: None,
            width: None,
            height: None,
            source_width: None,
            source_height: None,
            sequence: None,
            age_ms: None,
            bytes: None,
            saved_at_unix_ms: None,
            requested_device: options.device.clone(),
            device: None,
            selection_reason: None,
            negotiated_format: None,
            elapsed_ms: 0,
            error_kind: None,
            error: None,
        }
    }

    fn fail(&mut self, exit_code: u8, kind: &str, message: impl Into<String>) {
        self.ok = false;
        self.exit_code = exit_code;
        self.error_kind = Some(kind.to_string());
        self.error = Some(message.into());
    }

    fn apply_snapshot(&mut self, snapshot: &Snapshot) {
        self.format = Some(snapshot.format.label().to_string());
        self.mime = Some(snapshot.mime.to_string());
        self.width = Some(snapshot.width);
        self.height = Some(snapshot.height);
        self.source_width = Some(snapshot.source_width);
        self.source_height = Some(snapshot.source_height);
        self.sequence = Some(snapshot.sequence);
        self.age_ms = snapshot.age_ms;
        self.bytes = Some(snapshot.bytes.len());
    }

    fn apply_saved(&mut self, saved: &SavedScreenshot) {
        self.ok = true;
        self.exit_code = EXIT_OK;
        self.output = Some(saved.path.clone());
        self.format = Some(saved.format.clone());
        self.bytes = Some(saved.bytes);
        self.width = Some(saved.width);
        self.height = Some(saved.height);
        self.saved_at_unix_ms = Some(saved.saved_at_unix_ms);
        self.error_kind = None;
        self.error = None;
    }
}

/// Result of a `--screenshot` run: report plus process exit code.
#[derive(Debug, Clone)]
pub struct ScreenshotOutcome {
    pub report: ScreenshotReport,
    pub exit_code: u8,
}

fn prepare_error_kind(exit_code: u8) -> &'static str {
    match exit_code {
        EXIT_PERMISSION => "permission_denied",
        EXIT_UNSUPPORTED => "unsupported",
        crate::video::EXIT_NOT_FOUND => "not_found",
        crate::video::EXIT_NO_SIGNAL => "no_signal",
        _ => "prepare_error",
    }
}

fn snapshot_error_exit(error: &SnapshotError) -> (u8, &'static str) {
    match error {
        SnapshotError::InvalidRegion(_) => (crate::EXIT_USAGE, "invalid_region"),
        SnapshotError::InvalidMaxWidth(_) => (crate::EXIT_USAGE, "invalid_max_width"),
        SnapshotError::InvalidQuality(_) => (crate::EXIT_USAGE, "invalid_quality"),
        SnapshotError::InvalidFrame(_) => (EXIT_BACKEND, "invalid_frame"),
        SnapshotError::Encode(_) => (EXIT_BACKEND, "encode_error"),
    }
}

/// Capture one frame and save it. Resolves the default screenshot directory
/// (configured `screenshot_dir` then platform Pictures) and records the last
/// screenshot for MCP `capture_last_image` / `system_status`.
pub fn run(options: &ScreenshotOptions) -> ScreenshotOutcome {
    let started = Instant::now();
    let prepared = match prepare_preview(options.device.as_deref()) {
        Ok(prepared) => prepared,
        Err(error) => {
            let mut report = ScreenshotReport::new(options);
            report.elapsed_ms = started.elapsed().as_millis() as u64;
            report.fail(
                error.exit_code,
                prepare_error_kind(error.exit_code),
                error.message,
            );
            return ScreenshotOutcome {
                report,
                exit_code: error.exit_code,
            };
        }
    };
    run_with_prepared(prepared, options, started)
}

/// Run the capture against an already prepared source. Used by [`run`] and by
/// unit tests (which pass explicit directories and disable last-screenshot
/// recording via `screenshot_dir`).
pub(crate) fn run_with_prepared(
    prepared: PreviewSource,
    options: &ScreenshotOptions,
    started: Instant,
) -> ScreenshotOutcome {
    let settings = crate::preview_settings::PreviewSettings::load();
    let screenshot_dir = resolve_screenshot_dir(settings.screenshot_dir_setting());
    let config_dir = crate::preview_settings::PreviewSettings::config_dir();
    run_with_prepared_in(
        prepared,
        options,
        &screenshot_dir,
        config_dir.as_deref(),
        started,
    )
}

/// Core implementation with injectable output/config directories.
pub(crate) fn run_with_prepared_in(
    prepared: PreviewSource,
    options: &ScreenshotOptions,
    screenshot_dir: &Path,
    config_dir: Option<&Path>,
    started: Instant,
) -> ScreenshotOutcome {
    let format_name = prepared.format.to_string();
    let device_unique_id = prepared.device_unique_id.clone();
    let selection_reason = prepared.selection_reason.clone();
    let source_format: VideoFormat = prepared.format;
    let mut report = ScreenshotReport::new(options);
    report.device = Some(device_unique_id.clone());
    report.selection_reason = Some(selection_reason);
    report.negotiated_format = Some(format_name);

    let pipeline_options = PipelineOptions {
        frame_timeout: PIPELINE_FRAME_TIMEOUT,
        reconnect_delay: PIPELINE_RECONNECT_DELAY,
        no_signal_after_timeouts: PIPELINE_NO_SIGNAL_AFTER,
    };
    let mut pipeline =
        match CapturePipeline::start(prepared.source, source_format, pipeline_options) {
            Ok(pipeline) => pipeline,
            Err(error) => {
                let (code, kind, message) = map_video_error(&error);
                report.elapsed_ms = started.elapsed().as_millis() as u64;
                report.fail(code, kind, message);
                return ScreenshotOutcome {
                    report,
                    exit_code: code,
                };
            }
        };

    let deadline = Instant::now() + Duration::from_millis(options.timeout_ms.max(1));
    let mut frame: Option<std::sync::Arc<Frame>> = None;
    let mut pipeline_failure: Option<String> = None;
    loop {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let slice = (deadline - now).min(WAIT_SLICE);
        if let Some(found) = pipeline.slot().wait_newer(None, slice) {
            frame = Some(found);
            break;
        }
        if let PipelineStatus::Failed(message) = pipeline.status() {
            pipeline_failure = Some(message);
            break;
        }
    }
    pipeline.stop();

    let Some(frame) = frame else {
        report.elapsed_ms = started.elapsed().as_millis() as u64;
        if let Some(message) = pipeline_failure {
            report.fail(EXIT_BACKEND, "pipeline_failed", message);
            return ScreenshotOutcome {
                report,
                exit_code: EXIT_BACKEND,
            };
        }
        report.fail(
            EXIT_NO_SIGNAL,
            "timeout",
            format!(
                "timed out after {} ms waiting for a video frame from {device_unique_id}",
                options.timeout_ms
            ),
        );
        return ScreenshotOutcome {
            report,
            exit_code: EXIT_NO_SIGNAL,
        };
    };

    let resolved_format = resolve_snapshot_format(options.format, options.output.as_deref());
    let request = SnapshotRequest {
        format: resolved_format,
        quality: options.quality,
        region: options.region,
        max_width: options.max_width,
    };
    let snapshot = match encode_snapshot(&frame, &request) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            let (code, kind) = snapshot_error_exit(&error);
            report.elapsed_ms = started.elapsed().as_millis() as u64;
            report.fail(code, kind, error.to_string());
            return ScreenshotOutcome {
                report,
                exit_code: code,
            };
        }
    };
    report.apply_snapshot(&snapshot);
    let saved_at = now_unix_ms();
    let saved_result = match options.output.as_deref() {
        Some(path) => {
            let path = expand_tilde(path);
            save_screenshot_to_path(
                &path,
                &snapshot.bytes,
                snapshot.format,
                snapshot.width,
                snapshot.height,
                saved_at,
            )
        }
        None => save_screenshot(
            &snapshot.bytes,
            snapshot.format,
            screenshot_dir,
            snapshot.width,
            snapshot.height,
            saved_at,
        ),
    };
    let saved = match saved_result {
        Ok(saved) => saved,
        Err(error) => {
            report.elapsed_ms = started.elapsed().as_millis() as u64;
            report.fail(EXIT_BACKEND, "save_failed", error);
            return ScreenshotOutcome {
                report,
                exit_code: EXIT_BACKEND,
            };
        }
    };
    if let Some(config_dir) = config_dir {
        let _ = record_last_screenshot(config_dir, &saved);
    }
    report.apply_saved(&saved);
    report.elapsed_ms = started.elapsed().as_millis() as u64;
    ScreenshotOutcome {
        report,
        exit_code: EXIT_OK,
    }
}

/// Render the screenshot report as human-readable text.
pub fn render_text(report: &ScreenshotReport) -> String {
    let mut out = String::from("Openterface KVM Essential screenshot\n");
    if let Some(device) = &report.device {
        out.push_str(&format!(
            "device: {} ({})\n",
            device,
            report.selection_reason.as_deref().unwrap_or("-")
        ));
    }
    if let Some(format) = &report.negotiated_format {
        out.push_str(&format!("negotiated format: {format}\n"));
    }
    if let Some(path) = &report.output {
        out.push_str(&format!("output: {path}\n"));
    }
    if let (Some(format), Some(mime)) = (&report.format, &report.mime) {
        out.push_str(&format!("format: {format} ({mime})\n"));
    }
    if let (Some(width), Some(height), Some(source_width), Some(source_height)) = (
        report.width,
        report.height,
        report.source_width,
        report.source_height,
    ) {
        out.push_str(&format!(
            "size: {width}x{height} (source {source_width}x{source_height})\n"
        ));
    }
    if let Some(sequence) = report.sequence {
        out.push_str(&format!("sequence: {sequence}\n"));
    }
    if let Some(bytes) = report.bytes {
        out.push_str(&format!("bytes: {bytes}\n"));
    }
    out.push_str(&format!("elapsed: {} ms\n", report.elapsed_ms));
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

/// Render the screenshot report as pretty JSON.
pub fn render_json(report: &ScreenshotReport) -> String {
    serde_json::to_string_pretty(report)
        .unwrap_or_else(|error| format!("{{\"ok\":false,\"error\":\"json error: {error}\"}}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshots::parse_region;
    use openterface_kvm_essential_video::{FakeVideoSource, PixelFormat};
    use std::fs;
    use std::path::PathBuf;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "openterface-screenshot-mode-{}-{name}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn fake_prepared(timeout: bool) -> PreviewSource {
        let format = VideoFormat::new(4, 3, 30_000, PixelFormat::Bgra);
        let mut source = FakeVideoSource::new(vec![format]);
        source.set_always_timeout(timeout);
        PreviewSource {
            source: Box::new(source),
            format,
            device_unique_id: "fake-device".to_string(),
            selection_reason: "test".to_string(),
        }
    }

    #[test]
    fn parses_region_and_resolves_format_from_output_extension() {
        let region = parse_region(" 1, 2, 30, 40 ").expect("valid region");
        assert_eq!(
            region,
            SnapshotRegion {
                x: 1,
                y: 2,
                width: 30,
                height: 40
            }
        );
        assert!(parse_region("1,2,3").is_err());
        assert!(parse_region("1,2,0,4").is_err());
        assert!(parse_region("-1,0,2,2").is_err());
        assert!(parse_region("a,b,c,d").is_err());

        assert_eq!(
            resolve_snapshot_format(None, Some("/tmp/shot.jpg")),
            SnapshotFormat::Jpeg
        );
        assert_eq!(
            resolve_snapshot_format(None, Some("/tmp/shot.JPEG")),
            SnapshotFormat::Jpeg
        );
        assert_eq!(
            resolve_snapshot_format(None, Some("/tmp/shot.png")),
            SnapshotFormat::Png
        );
        assert_eq!(resolve_snapshot_format(None, None), SnapshotFormat::Png);
        assert_eq!(
            resolve_snapshot_format(Some(SnapshotFormat::Png), Some("/tmp/shot.jpg")),
            SnapshotFormat::Png
        );
    }

    #[test]
    fn writes_png_to_explicit_output_and_renders_report() {
        let dir = temp_dir("png");
        let output = dir.join("nested").join("shot.png");
        let options = ScreenshotOptions {
            output: Some(output.to_string_lossy().into_owned()),
            ..ScreenshotOptions::default()
        };
        let outcome =
            run_with_prepared_in(fake_prepared(false), &options, &dir, None, Instant::now());
        assert!(outcome.report.ok, "error: {:?}", outcome.report.error);
        assert_eq!(outcome.exit_code, 0);
        assert_eq!(outcome.report.format.as_deref(), Some("png"));
        assert_eq!(outcome.report.mime.as_deref(), Some("image/png"));
        assert_eq!(outcome.report.width, Some(4));
        assert_eq!(outcome.report.height, Some(3));
        assert_eq!(outcome.report.source_width, Some(4));
        assert_eq!(outcome.report.device.as_deref(), Some("fake-device"));
        let bytes = fs::read(&output).expect("output written");
        assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(outcome.report.bytes, Some(bytes.len()));

        let text = render_text(&outcome.report);
        assert!(text.contains("output:"), "{text}");
        assert!(text.contains("size: 4x3 (source 4x3)"), "{text}");
        assert!(text.contains("result: OK"), "{text}");
        let json: serde_json::Value =
            serde_json::from_str(&render_json(&outcome.report)).expect("valid json");
        assert_eq!(json["ok"], true);
        assert_eq!(json["width"], 4);
        assert_eq!(
            json["sequence"].as_u64(),
            outcome.report.sequence,
            "json: {json}"
        );
        assert!(outcome.report.sequence.is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn writes_jpeg_with_region_and_max_width_and_records_default_name() {
        let dir = temp_dir("jpeg");
        let config = dir.join("config");
        let options = ScreenshotOptions {
            format: Some(SnapshotFormat::Jpeg),
            quality: 70,
            region: Some(SnapshotRegion {
                x: 1,
                y: 1,
                width: 2,
                height: 2,
            }),
            max_width: Some(2),
            ..ScreenshotOptions::default()
        };
        let outcome = run_with_prepared_in(
            fake_prepared(false),
            &options,
            &dir.join("shots"),
            Some(&config),
            Instant::now(),
        );
        assert!(outcome.report.ok, "error: {:?}", outcome.report.error);
        assert_eq!(outcome.report.format.as_deref(), Some("jpeg"));
        assert_eq!(outcome.report.width, Some(2));
        assert_eq!(outcome.report.height, Some(2));
        let output = PathBuf::from(outcome.report.output.as_deref().unwrap());
        assert!(output.starts_with(dir.join("shots")));
        let name = output.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("openterface_kvm_essential_"), "{name}");
        assert!(name.ends_with(".jpg"), "{name}");
        let bytes = fs::read(&output).expect("jpeg written");
        assert_eq!(&bytes[..3], &[0xFF, 0xD8, 0xFF]);
        let recorded = crate::snapshots::load_last_screenshot(&config).expect("recorded");
        assert_eq!(recorded.path, outcome.report.output.clone().unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn times_out_with_no_signal_exit_code() {
        let dir = temp_dir("timeout");
        let options = ScreenshotOptions {
            timeout_ms: 60,
            ..ScreenshotOptions::default()
        };
        let outcome =
            run_with_prepared_in(fake_prepared(true), &options, &dir, None, Instant::now());
        assert!(!outcome.report.ok);
        assert_eq!(outcome.exit_code, EXIT_NO_SIGNAL);
        assert_eq!(outcome.exit_code, 4);
        assert_eq!(outcome.report.error_kind.as_deref(), Some("timeout"));
        assert!(outcome.report.output.is_none());
        let text = render_text(&outcome.report);
        assert!(text.contains("result: FAILED (exit code 4)"), "{text}");
        let json: serde_json::Value =
            serde_json::from_str(&render_json(&outcome.report)).expect("json");
        assert_eq!(json["ok"], false);
        assert_eq!(json["exit_code"], 4);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_region_and_format_errors_are_reported() {
        let dir = temp_dir("invalid");
        let options = ScreenshotOptions {
            region: Some(SnapshotRegion {
                x: 3,
                y: 2,
                width: 4,
                height: 4,
            }),
            max_width: Some(0),
            output: Some(dir.join("bad.png").to_string_lossy().into_owned()),
            ..ScreenshotOptions::default()
        };
        let outcome =
            run_with_prepared_in(fake_prepared(false), &options, &dir, None, Instant::now());
        assert!(!outcome.report.ok);
        assert_eq!(outcome.exit_code, crate::EXIT_USAGE);
        assert!(!dir.join("bad.png").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prepare_error_kinds_map_to_video_exit_codes() {
        assert_eq!(prepare_error_kind(EXIT_PERMISSION), "permission_denied");
        assert_eq!(prepare_error_kind(EXIT_UNSUPPORTED), "unsupported");
        assert_eq!(
            prepare_error_kind(crate::video::EXIT_NOT_FOUND),
            "not_found"
        );
        let error = SnapshotError::InvalidQuality(0);
        assert_eq!(snapshot_error_exit(&error).1, "invalid_quality");
        let error = SnapshotError::Encode("boom".to_string());
        assert_eq!(snapshot_error_exit(&error), (EXIT_BACKEND, "encode_error"));
    }
}
