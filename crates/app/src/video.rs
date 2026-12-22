#![cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    allow(dead_code)
)]
//! `--video` diagnostics and shared video report types.
//!
//! The host-independent parts (report model, text/JSON rendering, PPM frame
//! export, camera candidate ordering) are compiled on every platform; the
//! macOS AVFoundation implementation lives in `macos_video.rs`.

use std::fs;
use std::path::Path;

use openterface_kvm_essential_video::{Frame, FrameFormat, VideoFormat, VideoSource};
use serde::Serialize;

pub const EXIT_OK: u8 = 0;
pub const EXIT_BACKEND: u8 = 1;
pub const EXIT_PERMISSION: u8 = 3;
pub const EXIT_NO_SIGNAL: u8 = 4;
pub const EXIT_NOT_FOUND: u8 = 5;
pub const EXIT_UNSUPPORTED: u8 = 6;

/// Options for `--video` diagnostics.
#[derive(Debug, Clone)]
pub struct VideoOptions {
    /// AVFoundation unique id / platform camera path (auto-select when `None`).
    pub device: Option<String>,
    /// Number of frames to capture and measure.
    pub frames: u32,
    /// Overall capture deadline in milliseconds.
    pub timeout_ms: u64,
    /// Optional path for saving one captured frame as binary PPM (P6).
    pub save_frame: Option<String>,
    /// Zero-based captured-frame index saved to `save_frame`.
    pub save_frame_index: u32,
}

impl Default for VideoOptions {
    fn default() -> Self {
        Self {
            device: None,
            frames: 30,
            timeout_ms: 5_000,
            save_frame: None,
            save_frame_index: 0,
        }
    }
}

/// Camera entry as seen by the platform enumerator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlatformCameraView {
    pub name: String,
    pub unique_id: String,
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    pub usb_location: Option<String>,
    /// Logical Openterface device id when this camera belongs to a matched device.
    pub matched_device: Option<String>,
}

/// Camera entry as seen by AVFoundation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AvfDeviceView {
    pub unique_id: String,
    pub name: String,
    pub model_id: String,
}

/// Camera entry as seen by Media Foundation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MfDeviceView {
    pub unique_id: String,
    pub name: String,
}

/// Camera entry as seen by V4L2.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct V4l2DeviceView {
    pub unique_id: String,
    pub name: String,
}

/// Capture statistics for one `--video` run.
#[derive(Debug, Clone, PartialEq, Default, Serialize)]
pub struct CaptureCounters {
    /// Pipeline status observed when capture finished.
    pub status: String,
    pub frames_requested: u32,
    pub frames_taken: u32,
    pub frames_delivered: u64,
    pub frames_dropped: u64,
    pub timeouts: u64,
    pub disconnects: u64,
    pub reconnects: u64,
    pub errors: u64,
    pub measured_fps: Option<f32>,
    pub average_frame_wait_ms: Option<f32>,
    pub last_frame_wait_ms: Option<f32>,
    pub frame_width: Option<u32>,
    pub frame_height: Option<u32>,
    pub frame_format: Option<String>,
    pub elapsed_ms: u64,
    pub saved_frame: Option<String>,
    pub saved_frame_bytes: Option<usize>,
}

/// Full `--video` diagnostic report.
#[derive(Debug, Clone, Serialize)]
pub struct VideoReport {
    pub app_version: String,
    pub backend: String,
    pub ok: bool,
    pub exit_code: u8,
    pub authorization: Option<String>,
    pub permission_requested: bool,
    pub requested_device: Option<String>,
    pub selected_device: Option<String>,
    pub selection_reason: Option<String>,
    pub platform_cameras: Vec<PlatformCameraView>,
    pub avf_devices: Vec<AvfDeviceView>,
    pub mf_devices: Vec<MfDeviceView>,
    pub v4l2_devices: Vec<V4l2DeviceView>,
    pub formats: Vec<String>,
    pub negotiated_format: Option<String>,
    pub capture: Option<CaptureCounters>,
    pub error_kind: Option<String>,
    pub error: Option<String>,
}

impl VideoReport {
    pub fn new() -> Self {
        Self {
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            backend: "AVFoundation".to_string(),
            ok: false,
            exit_code: EXIT_BACKEND,
            authorization: None,
            permission_requested: false,
            requested_device: None,
            selected_device: None,
            selection_reason: None,
            platform_cameras: Vec::new(),
            avf_devices: Vec::new(),
            mf_devices: Vec::new(),
            v4l2_devices: Vec::new(),
            formats: Vec::new(),
            negotiated_format: None,
            capture: None,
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

impl Default for VideoReport {
    fn default() -> Self {
        Self::new()
    }
}

/// Result of a `--video` run: report plus process exit code.
#[derive(Debug, Clone)]
pub struct VideoOutcome {
    pub report: VideoReport,
    pub exit_code: u8,
}

/// Route platform video backend diagnostics to an append-only log file.
///
/// Currently only the macOS AVFoundation shim writes to it (exceptions,
/// error codes, session lifecycle and pushed-frame counters); the `--preview`
/// window and `--video` report append their own lines as well.
pub fn set_diagnostic_log_path(path: Option<&Path>) {
    #[cfg(target_os = "macos")]
    {
        openterface_kvm_essential_video::set_avf_log_path(path);
    }
    #[cfg(target_os = "windows")]
    {
        openterface_kvm_essential_video::set_mf_log_path(path);
    }
    #[cfg(target_os = "linux")]
    {
        openterface_kvm_essential_video::set_v4l2_log_path(path);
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

/// Run `--video` diagnostics for the current host.
pub fn run(options: &VideoOptions) -> VideoOutcome {
    let mut report = VideoReport::new();
    #[cfg(target_os = "macos")]
    {
        crate::macos_video::fill_and_capture(&mut report, options);
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_video::fill_and_capture(&mut report, options);
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux_video::fill_and_capture(&mut report, options);
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = options;
        report.backend = "none".to_string();
        report.fail(
            EXIT_UNSUPPORTED,
            "backend_unsupported",
            "native video capture is not implemented for this platform (Windows Media Foundation / Linux V4L2 pending)",
        );
    }
    let exit_code = report.exit_code;
    VideoOutcome { report, exit_code }
}

/// Render the report as human-readable text.
pub fn render_text(report: &VideoReport) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "Openterface KVM Essential video diagnostics ({})\n",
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
    out.push_str(&format!(
        "platform cameras: {}\n",
        report.platform_cameras.len()
    ));
    for camera in &report.platform_cameras {
        out.push_str(&format!(
            "  - {}  unique_id={}  usb_location={}  matched={}\n",
            if camera.name.is_empty() {
                "(unnamed)"
            } else {
                &camera.name
            },
            camera.unique_id,
            camera.usb_location.as_deref().unwrap_or("-"),
            camera.matched_device.as_deref().unwrap_or("-")
        ));
    }
    if report.backend == "AVFoundation" || !report.avf_devices.is_empty() {
        out.push_str(&format!("avf devices: {}\n", report.avf_devices.len()));
        for device in &report.avf_devices {
            out.push_str(&format!(
                "  - {}  unique_id={}  model={}\n",
                if device.name.is_empty() {
                    "(unnamed)"
                } else {
                    &device.name
                },
                device.unique_id,
                device.model_id
            ));
        }
    }
    if report.backend == "Media Foundation" || !report.mf_devices.is_empty() {
        out.push_str(&format!("mf devices: {}\n", report.mf_devices.len()));
        for device in &report.mf_devices {
            out.push_str(&format!(
                "  - {}  unique_id={}\n",
                if device.name.is_empty() {
                    "(unnamed)"
                } else {
                    &device.name
                },
                device.unique_id
            ));
        }
    }
    if report.backend == "V4L2" || !report.v4l2_devices.is_empty() {
        out.push_str(&format!("v4l2 devices: {}\n", report.v4l2_devices.len()));
        for device in &report.v4l2_devices {
            out.push_str(&format!(
                "  - {}  unique_id={}\n",
                if device.name.is_empty() {
                    "(unnamed)"
                } else {
                    &device.name
                },
                device.unique_id
            ));
        }
    }
    if let Some(device) = &report.selected_device {
        out.push_str(&format!(
            "selected device: {} ({})\n",
            device,
            report.selection_reason.as_deref().unwrap_or("-")
        ));
    }
    if let Some(format) = &report.negotiated_format {
        out.push_str(&format!("negotiated format: {format}\n"));
    }
    if !report.formats.is_empty() {
        out.push_str(&format!("formats ({}):\n", report.formats.len()));
        for format in &report.formats {
            out.push_str(&format!("  - {format}\n"));
        }
    }
    if let Some(capture) = &report.capture {
        out.push_str(&format!("capture: {}\n", capture.status));
        out.push_str(&format!(
            "  frames: {}/{} taken, {} delivered, {} dropped\n",
            capture.frames_taken,
            capture.frames_requested,
            capture.frames_delivered,
            capture.frames_dropped
        ));
        if let Some(fps) = capture.measured_fps {
            out.push_str(&format!("  measured fps: {fps:.2}\n"));
        }
        match (capture.average_frame_wait_ms, capture.last_frame_wait_ms) {
            (Some(average), Some(last)) => {
                out.push_str(&format!(
                    "  frame wait: avg {average:.2} ms, last {last:.2} ms\n"
                ));
            }
            (Some(average), None) => {
                out.push_str(&format!("  frame wait: avg {average:.2} ms\n"));
            }
            _ => {}
        }
        out.push_str(&format!(
            "  timeouts={} disconnects={} reconnects={} errors={}\n",
            capture.timeouts, capture.disconnects, capture.reconnects, capture.errors
        ));
        if let (Some(width), Some(height)) = (capture.frame_width, capture.frame_height) {
            out.push_str(&format!(
                "  frame: {width}x{height} {}\n",
                capture.frame_format.as_deref().unwrap_or("-")
            ));
        }
        out.push_str(&format!("  elapsed: {} ms\n", capture.elapsed_ms));
        if let Some(path) = &capture.saved_frame {
            out.push_str(&format!(
                "  saved frame: {} ({} bytes)\n",
                path,
                capture.saved_frame_bytes.unwrap_or(0)
            ));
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
pub fn render_json(report: &VideoReport) -> String {
    serde_json::to_string_pretty(report).unwrap_or_else(|error| {
        format!(
            "{{\"app_version\":\"{}\",\"ok\":false,\"error\":\"json error: {error}\"}}",
            report.app_version
        )
    })
}

/// Write one decoded frame as a binary PPM (P6) image (RGB24, no dependencies).
///
/// Returns the number of bytes written.
pub fn write_ppm(path: &str, frame: &Frame) -> Result<usize, String> {
    let expected = Frame::expected_len(frame.width, frame.height, frame.format);
    if frame.data.len() != expected || frame.width == 0 || frame.height == 0 {
        return Err(format!(
            "frame buffer is {} bytes, expected {expected} for {}x{} {:?}",
            frame.data.len(),
            frame.width,
            frame.height,
            frame.format
        ));
    }
    let header = format!("P6\n{} {}\n255\n", frame.width, frame.height);
    let pixel_bytes = frame.width as usize * frame.height as usize * 3;
    let mut body = Vec::with_capacity(pixel_bytes);
    match frame.format {
        FrameFormat::Rgba8 => {
            for pixel in frame.data.chunks_exact(4) {
                body.extend_from_slice(&pixel[0..3]);
            }
        }
        FrameFormat::Bgra8 => {
            for pixel in frame.data.chunks_exact(4) {
                body.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
            }
        }
        FrameFormat::Rgb24 => body.extend_from_slice(&frame.data),
    }
    debug_assert_eq!(body.len(), pixel_bytes);

    let mut bytes = Vec::with_capacity(header.len() + body.len());
    bytes.extend_from_slice(header.as_bytes());
    bytes.extend_from_slice(&body);
    if let Some(parent) = Path::new(path).parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("failed to create {}: {error}", parent.display()))?;
        }
    }
    fs::write(path, &bytes).map_err(|error| format!("failed to write {path}: {error}"))?;
    Ok(bytes.len())
}

/// Matched Openterface camera candidate for automatic device selection.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    allow(dead_code)
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CameraCandidate {
    pub unique_id: String,
    pub device_id: String,
    pub preferred_generation: bool,
    pub has_chip_registers: bool,
}

/// Sort camera candidates so KVM-GO Gen3 / chip-register devices come first,
/// with a stable device id tie-breaker.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", target_os = "windows")),
    allow(dead_code)
)]
pub fn order_camera_candidates(mut candidates: Vec<CameraCandidate>) -> Vec<CameraCandidate> {
    candidates.sort_by_key(|candidate| {
        (
            u8::from(!candidate.preferred_generation),
            u8::from(!candidate.has_chip_registers),
            candidate.device_id.clone(),
        )
    });
    candidates
}

/// Prepared frame source for the `--preview` window.
pub struct PreviewSource {
    pub source: Box<dyn VideoSource>,
    pub format: VideoFormat,
    pub device_unique_id: String,
    pub selection_reason: String,
}

/// Error returned before the preview window opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewPrepareError {
    pub exit_code: u8,
    pub message: String,
}

/// Select a camera, negotiate its format and ensure permission for `--preview`.
pub fn prepare_preview(device: Option<&str>) -> Result<PreviewSource, PreviewPrepareError> {
    #[cfg(target_os = "macos")]
    {
        crate::macos_video::prepare_preview(device)
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_video::prepare_preview(device)
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux_video::prepare_preview(device)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = device;
        Err(PreviewPrepareError {
            exit_code: EXIT_UNSUPPORTED,
            message: "video preview is only implemented on macOS, Linux and Windows in this phase"
                .to_string(),
        })
    }
}

/// Native capture-device ids used by the hot-plug poller to detect camera
/// changes cheaply.
pub fn native_camera_ids() -> Vec<String> {
    #[cfg(target_os = "macos")]
    {
        openterface_kvm_essential_video::list_avf_devices()
            .into_iter()
            .map(|device| device.unique_id)
            .collect()
    }
    #[cfg(target_os = "windows")]
    {
        openterface_kvm_essential_video::list_mf_devices()
            .into_iter()
            .map(|device| device.unique_id)
            .collect()
    }
    #[cfg(target_os = "linux")]
    {
        openterface_kvm_essential_video::list_v4l2_devices()
            .into_iter()
            .map(|device| device.unique_id)
            .collect()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Vec::new()
    }
}

/// Re-open a source for an already selected preview device.
pub fn open_preview_source(device_unique_id: &str) -> Result<PreviewSource, String> {
    #[cfg(target_os = "macos")]
    {
        crate::macos_video::open_preview_source(device_unique_id)
    }
    #[cfg(target_os = "windows")]
    {
        crate::windows_video::open_preview_source(device_unique_id)
    }
    #[cfg(target_os = "linux")]
    {
        crate::linux_video::open_preview_source(device_unique_id)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = device_unique_id;
        Err("video preview is not supported on this platform".to_string())
    }
}

/// Map a [`VideoError`] to `(exit_code, error_kind, message)` for reports.
#[cfg(any(target_os = "macos", target_os = "linux", target_os = "windows", test))]
pub(crate) fn map_video_error(
    error: &openterface_kvm_essential_video::VideoError,
) -> (u8, &'static str, String) {
    use openterface_kvm_essential_video::VideoError;
    match error {
        VideoError::NotFound => (EXIT_NOT_FOUND, "not_found", error.to_string()),
        VideoError::PermissionDenied => (
            EXIT_PERMISSION,
            "permission_denied",
            camera_permission_message(error),
        ),
        VideoError::Busy => (
            EXIT_BACKEND,
            "busy",
            format!("{error}: the camera is in use by another application"),
        ),
        VideoError::Disconnected => (EXIT_NO_SIGNAL, "disconnected", error.to_string()),
        VideoError::Timeout => (EXIT_NO_SIGNAL, "timeout", error.to_string()),
        VideoError::UnsupportedFormat => {
            (EXIT_UNSUPPORTED, "unsupported_format", error.to_string())
        }
        VideoError::NotStarted => (EXIT_BACKEND, "not_started", error.to_string()),
        VideoError::Decode(message) => (EXIT_BACKEND, "decode_error", message.clone()),
        VideoError::InvalidFrame(message) => (EXIT_BACKEND, "invalid_frame", message.clone()),
        VideoError::Backend(message) => (EXIT_BACKEND, "backend_error", message.clone()),
    }
}

fn camera_permission_message(error: &openterface_kvm_essential_video::VideoError) -> String {
    #[cfg(target_os = "macos")]
    {
        format!(
            "{error}: grant Camera access in System Settings > Privacy & Security > Camera (or run the bundled app from scripts/macos-bundle.sh)"
        )
    }
    #[cfg(target_os = "windows")]
    {
        format!(
            "{error}: enable camera access for desktop apps in Windows Settings > Privacy & security > Camera"
        )
    }
    #[cfg(target_os = "linux")]
    {
        format!(
            "{error}: ensure the user can open the video device (add the user to the 'video' group or grant access to /dev/video* via udev)"
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        format!("{error}: camera permission is unavailable")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn sample_report() -> VideoReport {
        let mut report = VideoReport::new();
        report.authorization = Some("authorized".to_string());
        report.permission_requested = true;
        report.requested_device = None;
        report.selected_device = Some("0x200000345f2132".to_string());
        report.selection_reason = Some("matched:345f:2132@00200000".to_string());
        report.platform_cameras.push(PlatformCameraView {
            name: "USB3 Video".to_string(),
            unique_id: "0x200000345f2132".to_string(),
            vendor_id: Some(0x345f),
            product_id: Some(0x2132),
            usb_location: Some("0x200000".to_string()),
            matched_device: Some("345f:2132@00200000".to_string()),
        });
        report.avf_devices.push(AvfDeviceView {
            unique_id: "0x200000345f2132".to_string(),
            name: "USB3 Video".to_string(),
            model_id: "UVC Camera VendorID_13407 ProductID_8498".to_string(),
        });
        report.formats = vec![
            "1920x1080@30.000 YUY2".to_string(),
            "1920x1080@30.000 NV12".to_string(),
        ];
        report.negotiated_format = Some("1920x1080@30.000 YUY2".to_string());
        report.capture = Some(CaptureCounters {
            status: "streaming".to_string(),
            frames_requested: 30,
            frames_taken: 30,
            frames_delivered: 32,
            frames_dropped: 2,
            timeouts: 0,
            disconnects: 0,
            reconnects: 0,
            errors: 0,
            measured_fps: Some(29.97),
            average_frame_wait_ms: Some(11.25),
            last_frame_wait_ms: Some(9.5),
            frame_width: Some(1920),
            frame_height: Some(1080),
            frame_format: Some("Rgba8".to_string()),
            elapsed_ms: 1_021,
            saved_frame: Some("/tmp/frame.ppm".to_string()),
            saved_frame_bytes: Some(6_220_815),
        });
        report.succeed();
        report
    }

    #[test]
    fn text_renderer_contains_all_sections() {
        let text = render_text(&sample_report());
        assert!(text.contains("Openterface KVM Essential video diagnostics (AVFoundation)"));
        assert!(text.contains("authorization: authorized (permission requested: yes)"));
        assert!(text.contains("platform cameras: 1"));
        assert!(text.contains("unique_id=0x200000345f2132"));
        assert!(text.contains("matched=345f:2132@00200000"));
        assert!(text.contains("avf devices: 1"));
        assert!(text.contains("selected device: 0x200000345f2132 (matched:345f:2132@00200000)"));
        assert!(text.contains("negotiated format: 1920x1080@30.000 YUY2"));
        assert!(text.contains("capture: streaming"));
        assert!(text.contains("frames: 30/30 taken, 32 delivered, 2 dropped"));
        assert!(text.contains("measured fps: 29.97"));
        assert!(text.contains("frame wait: avg 11.25 ms, last 9.50 ms"));
        assert!(text.contains("timeouts=0 disconnects=0 reconnects=0 errors=0"));
        assert!(text.contains("frame: 1920x1080 Rgba8"));
        assert!(text.contains("saved frame: /tmp/frame.ppm (6220815 bytes)"));
        assert!(text.contains("result: OK"));
    }

    #[test]
    fn failed_report_text_and_json_include_error_kind() {
        let mut report = VideoReport::new();
        report.fail(
            EXIT_PERMISSION,
            "permission_denied",
            "camera access is denied",
        );
        let text = render_text(&report);
        assert!(text.contains("error [permission_denied]: camera access is denied"));
        assert!(text.contains("result: FAILED (exit code 3)"));

        let json: serde_json::Value =
            serde_json::from_str(&render_json(&report)).expect("valid report json");
        assert_eq!(json["ok"], false);
        assert_eq!(json["exit_code"], 3);
        assert_eq!(json["error_kind"], "permission_denied");
        assert_eq!(json["error"], "camera access is denied");
        assert_eq!(json["backend"], "AVFoundation");
    }

    #[test]
    fn json_report_serializes_nested_fields() {
        let json: serde_json::Value =
            serde_json::from_str(&render_json(&sample_report())).expect("valid report json");
        assert_eq!(json["ok"], true);
        assert_eq!(json["selected_device"], "0x200000345f2132");
        assert_eq!(
            json["platform_cameras"][0]["matched_device"],
            "345f:2132@00200000"
        );
        assert_eq!(
            json["avf_devices"][0]["model_id"],
            "UVC Camera VendorID_13407 ProductID_8498"
        );
        assert_eq!(json["formats"][0], "1920x1080@30.000 YUY2");
        assert_eq!(json["capture"]["frames_taken"], 30);
        assert_eq!(json["capture"]["frame_width"], 1920);
    }

    #[test]
    fn camera_candidates_prefer_gen3_and_chip_register_devices() {
        let candidates = vec![
            CameraCandidate {
                unique_id: "mini".to_string(),
                device_id: "534d:2109@00100000".to_string(),
                preferred_generation: false,
                has_chip_registers: true,
            },
            CameraCandidate {
                unique_id: "gen3".to_string(),
                device_id: "345f:2132@00200000".to_string(),
                preferred_generation: true,
                has_chip_registers: true,
            },
            CameraCandidate {
                unique_id: "other".to_string(),
                device_id: "0000:0000@00000000".to_string(),
                preferred_generation: false,
                has_chip_registers: false,
            },
        ];
        let ordered = order_camera_candidates(candidates);
        let ids: Vec<&str> = ordered.iter().map(|c| c.unique_id.as_str()).collect();
        assert_eq!(ids, vec!["gen3", "mini", "other"]);
    }

    #[test]
    fn write_ppm_converts_rgba_bgra_and_rgb24() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("openterface-kvm-essential-video-test-{unique}"));
        let path = dir.join("frame.ppm");
        let path_str = path.to_str().unwrap();

        let frame = Frame::new(
            1,
            2,
            1,
            FrameFormat::Rgba8,
            vec![10, 20, 30, 255, 40, 50, 60, 255],
        );
        let written = write_ppm(path_str, &frame).unwrap();
        let bytes = fs::read(&path).unwrap();
        assert_eq!(written, bytes.len());
        assert_eq!(&bytes[..11], b"P6\n2 1\n255\n");
        assert_eq!(&bytes[11..], &[10, 20, 30, 40, 50, 60]);

        let bgra = Frame::new(1, 1, 1, FrameFormat::Bgra8, vec![30, 20, 10, 255]);
        let bgra_path = dir.join("bgra.ppm");
        write_ppm(bgra_path.to_str().unwrap(), &bgra).unwrap();
        let bytes = fs::read(&bgra_path).unwrap();
        assert_eq!(&bytes[..11], b"P6\n1 1\n255\n");
        assert_eq!(&bytes[11..], &[10, 20, 30]);

        let rgb = Frame::new(1, 1, 1, FrameFormat::Rgb24, vec![1, 2, 3]);
        let rgb_path = dir.join("rgb.ppm");
        write_ppm(rgb_path.to_str().unwrap(), &rgb).unwrap();
        let bytes = fs::read(&rgb_path).unwrap();
        assert_eq!(&bytes[11..], &[1, 2, 3]);

        // Invalid buffer length is rejected without writing a file.
        let bad = Frame::new(1, 2, 2, FrameFormat::Rgba8, vec![0; 3]);
        let bad_path = dir.join("bad.ppm");
        assert!(write_ppm(bad_path.to_str().unwrap(), &bad).is_err());
        assert!(!bad_path.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mf_report_renders_mf_devices_and_json() {
        let mut report = VideoReport::new();
        report.backend = "Media Foundation".to_string();
        report.mf_devices.push(MfDeviceView {
            unique_id: r"\\?\usb#vid_345f&pid_2132&mi_00#1#{guid}".to_string(),
            name: "Openterface".to_string(),
        });
        report.platform_cameras.push(PlatformCameraView {
            name: "Openterface".to_string(),
            unique_id: report.mf_devices[0].unique_id.clone(),
            vendor_id: Some(0x345F),
            product_id: Some(0x2132),
            usb_location: None,
            matched_device: Some("345f:2132@8&1".to_string()),
        });
        report.succeed();
        let text = render_text(&report);
        assert!(text.contains("mf devices: 1"));
        assert!(text.contains("Openterface"));
        assert!(!text.contains("avf devices:"));
        let json: serde_json::Value = serde_json::from_str(&render_json(&report)).expect("json");
        assert_eq!(json["backend"], "Media Foundation");
        assert_eq!(json["mf_devices"][0]["name"], "Openterface");
        assert!(json["platform_cameras"][0]["matched_device"]
            .as_str()
            .unwrap()
            .starts_with("345f:2132"));
    }

    #[test]
    fn v4l2_report_renders_v4l2_devices_and_json() {
        let mut report = VideoReport::new();
        report.backend = "V4L2".to_string();
        report.v4l2_devices.push(V4l2DeviceView {
            unique_id: "/dev/video0".to_string(),
            name: "Openterface: Openterface".to_string(),
        });
        report.platform_cameras.push(PlatformCameraView {
            name: "Openterface: Openterface".to_string(),
            unique_id: "/dev/video0".to_string(),
            vendor_id: Some(0x534D),
            product_id: Some(0x2109),
            usb_location: None,
            matched_device: Some("534d:2109@2.1".to_string()),
        });
        report.succeed();
        let text = render_text(&report);
        assert!(text.contains("Openterface KVM Essential video diagnostics (V4L2)"));
        assert!(text.contains("v4l2 devices: 1"));
        assert!(text.contains("unique_id=/dev/video0"));
        assert!(!text.contains("avf devices:"));
        assert!(!text.contains("mf devices:"));
        let json: serde_json::Value = serde_json::from_str(&render_json(&report)).expect("json");
        assert_eq!(json["backend"], "V4L2");
        assert_eq!(json["v4l2_devices"][0]["unique_id"], "/dev/video0");
        assert_eq!(
            json["platform_cameras"][0]["matched_device"],
            "534d:2109@2.1"
        );
    }

    #[test]
    fn map_video_error_covers_every_variant() {
        use openterface_kvm_essential_video::VideoError;
        assert_eq!(map_video_error(&VideoError::NotFound).0, EXIT_NOT_FOUND);
        assert_eq!(
            map_video_error(&VideoError::PermissionDenied).0,
            EXIT_PERMISSION
        );
        assert_eq!(map_video_error(&VideoError::Busy).0, EXIT_BACKEND);
        assert_eq!(map_video_error(&VideoError::Disconnected).0, EXIT_NO_SIGNAL);
        assert_eq!(map_video_error(&VideoError::Timeout).0, EXIT_NO_SIGNAL);
        assert_eq!(
            map_video_error(&VideoError::UnsupportedFormat).0,
            EXIT_UNSUPPORTED
        );
        assert_eq!(map_video_error(&VideoError::NotStarted).0, EXIT_BACKEND);
        assert_eq!(
            map_video_error(&VideoError::Decode("bad jpeg".into())).0,
            EXIT_BACKEND
        );
        assert_eq!(
            map_video_error(&VideoError::InvalidFrame("bad".into())).0,
            EXIT_BACKEND
        );
        assert_eq!(
            map_video_error(&VideoError::Backend("oops".into())).0,
            EXIT_BACKEND
        );
    }
}
