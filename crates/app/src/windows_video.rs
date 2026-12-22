//! Windows Media Foundation path for `--video` diagnostics and `--preview`
//! startup.

use std::time::{Duration, Instant};

use openterface_kvm_essential_platform::{
    enumerate_cameras, enumerate_hid_interfaces, enumerate_serial_ports, enumerate_usb,
    match_devices, CameraDescriptor, Generation, MatchedDevice,
};
use openterface_kvm_essential_video::{
    list_mf_devices, list_mf_formats, select_format, CapturePipeline, FrameFormat, MfDeviceInfo,
    MfVideoSource, PipelineOptions, PipelineStatus, VideoFormat,
};

use openterface_kvm_essential_kvm::chip::ChipSession;

use crate::video::{
    map_video_error, order_camera_candidates, write_ppm, CameraCandidate, CaptureCounters,
    MfDeviceView, PlatformCameraView, PreviewPrepareError, PreviewSource, VideoOptions,
    VideoReport, EXIT_BACKEND, EXIT_NOT_FOUND, EXIT_NO_SIGNAL, EXIT_UNSUPPORTED,
};

const PIPELINE_FRAME_TIMEOUT: Duration = Duration::from_millis(100);
const PIPELINE_RECONNECT_DELAY: Duration = Duration::from_millis(150);
const PIPELINE_NO_SIGNAL_AFTER: u32 = 10;

struct PlatformSnapshot {
    cameras: Vec<CameraDescriptor>,
    matched: Vec<MatchedDevice>,
}

fn platform_snapshot() -> PlatformSnapshot {
    let usb = enumerate_usb();
    let hid = enumerate_hid_interfaces();
    let cameras = enumerate_cameras();
    let serial_ports = enumerate_serial_ports();
    let matched = match_devices(&usb, &hid, &cameras, &serial_ports);
    PlatformSnapshot { cameras, matched }
}

fn platform_camera_views(snapshot: &PlatformSnapshot) -> Vec<PlatformCameraView> {
    snapshot
        .cameras
        .iter()
        .map(|camera| {
            let matched_device = snapshot
                .matched
                .iter()
                .find(|device| device.camera_path.as_deref() == Some(camera.unique_id.as_str()))
                .map(|device| device.device_id.clone());
            PlatformCameraView {
                name: camera.name.clone(),
                unique_id: camera.unique_id.clone(),
                vendor_id: camera.vendor_id,
                product_id: camera.product_id,
                usb_location: camera
                    .usb_location
                    .map(|location| format!("0x{location:06x}")),
                matched_device,
            }
        })
        .collect()
}

#[derive(Debug)]
struct DeviceSelection {
    unique_id: String,
    reason: String,
}

fn select_device(
    devices: &[MfDeviceInfo],
    matched: &[MatchedDevice],
    requested: Option<&str>,
) -> Result<DeviceSelection, PreviewPrepareError> {
    if let Some(requested) = requested {
        if devices.iter().any(|device| device.unique_id == requested) {
            return Ok(DeviceSelection {
                unique_id: requested.to_string(),
                reason: "requested".to_string(),
            });
        }
        let available: Vec<&str> = devices
            .iter()
            .map(|device| device.unique_id.as_str())
            .collect();
        return Err(PreviewPrepareError {
            exit_code: EXIT_NOT_FOUND,
            message: format!(
                "requested video device '{requested}' was not found by Media Foundation (available: {})",
                if available.is_empty() {
                    "none".to_string()
                } else {
                    available.join(", ")
                }
            ),
        });
    }
    if devices.is_empty() {
        return Err(PreviewPrepareError {
            exit_code: EXIT_NOT_FOUND,
            message: "no video capture device found (check the USB connection)".to_string(),
        });
    }

    let mut candidates = Vec::new();
    for device in matched {
        let Some(camera_path) = device.camera_path.as_deref() else {
            continue;
        };
        if !devices
            .iter()
            .any(|mf_device| mf_device.unique_id == camera_path)
        {
            continue;
        }
        candidates.push(CameraCandidate {
            unique_id: camera_path.to_string(),
            device_id: device.device_id.clone(),
            preferred_generation: device.generation == Generation::KvmGoGen3,
            has_chip_registers: device.supports_chip_registers(),
        });
    }
    if let Some(first) = order_camera_candidates(candidates).into_iter().next() {
        return Ok(DeviceSelection {
            unique_id: first.unique_id,
            reason: format!("matched:{}", first.device_id),
        });
    }

    Ok(DeviceSelection {
        unique_id: devices[0].unique_id.clone(),
        reason: "first-available".to_string(),
    })
}

/// Fill `report` with enumeration/capture results from Media Foundation.
pub fn fill_and_capture(report: &mut VideoReport, options: &VideoOptions) {
    report.backend = "Media Foundation".to_string();
    report.requested_device = options.device.clone();

    let snapshot = platform_snapshot();
    report.platform_cameras = platform_camera_views(&snapshot);

    let mf_devices = list_mf_devices();
    report.mf_devices = mf_devices
        .iter()
        .map(|device| MfDeviceView {
            unique_id: device.unique_id.clone(),
            name: device.name.clone(),
        })
        .collect();

    let selection = match select_device(&mf_devices, &snapshot.matched, options.device.as_deref()) {
        Ok(selection) => selection,
        Err(error) => {
            report.fail(EXIT_NOT_FOUND, "not_found", error.message);
            return;
        }
    };
    report.selected_device = Some(selection.unique_id.clone());
    report.selection_reason = Some(selection.reason.clone());

    let formats = match list_mf_formats(&selection.unique_id) {
        Ok(formats) => formats,
        Err(error) => {
            let (code, kind, message) = map_video_error(&error);
            report.fail(code, kind, message);
            return;
        }
    };
    report.formats = formats.iter().map(|format| format.to_string()).collect();
    let Some(negotiated) = select_format(None, &formats) else {
        report.fail(
            EXIT_UNSUPPORTED,
            "unsupported_format",
            format!(
                "device {} exposes no supported capture format ({})",
                selection.unique_id,
                if report.formats.is_empty() {
                    "none".to_string()
                } else {
                    report.formats.join(", ")
                }
            ),
        );
        return;
    };
    report.negotiated_format = Some(negotiated.to_string());

    initialize_chip_if_matched(&snapshot.matched, &selection.reason);

    let source = match MfVideoSource::open(&selection.unique_id) {
        Ok(source) => source,
        Err(error) => {
            let (code, kind, message) = map_video_error(&error);
            report.fail(code, kind, message);
            return;
        }
    };

    let outcome = capture_stream(source, negotiated, options);
    report.capture = Some(outcome.counters);
    match outcome.error {
        Some((code, kind, message)) => report.fail(code, kind, message),
        None => report.succeed(),
    }
}

struct CaptureOutcome {
    counters: CaptureCounters,
    error: Option<(u8, &'static str, String)>,
}

fn capture_stream(
    source: MfVideoSource,
    negotiated: VideoFormat,
    options: &VideoOptions,
) -> CaptureOutcome {
    let pipeline_options = PipelineOptions {
        frame_timeout: PIPELINE_FRAME_TIMEOUT,
        reconnect_delay: PIPELINE_RECONNECT_DELAY,
        no_signal_after_timeouts: PIPELINE_NO_SIGNAL_AFTER,
    };
    let mut pipeline = match CapturePipeline::start(Box::new(source), negotiated, pipeline_options)
    {
        Ok(pipeline) => pipeline,
        Err(error) => {
            let (code, kind, message) = map_video_error(&error);
            return CaptureOutcome {
                counters: CaptureCounters {
                    status: "failed".to_string(),
                    frames_requested: options.frames,
                    ..CaptureCounters::default()
                },
                error: Some((code, kind, message)),
            };
        }
    };

    let started = Instant::now();
    let deadline = started + Duration::from_millis(options.timeout_ms.max(1));
    let frames_to_take = options.frames;
    let mut taken = 0u32;
    let mut frame_info: Option<(u32, u32, FrameFormat)> = None;
    let mut saved: Option<(String, usize)> = None;
    let mut save_error: Option<String> = None;

    while taken < frames_to_take && Instant::now() < deadline {
        if let Some(frame) = pipeline.slot().take_timeout(Duration::from_millis(25)) {
            frame_info.get_or_insert((frame.width, frame.height, frame.format));
            if taken == options.save_frame_index {
                if let Some(path) = &options.save_frame {
                    match write_ppm(path, &frame) {
                        Ok(bytes) => saved = Some((path.clone(), bytes)),
                        Err(error) => save_error = Some(error),
                    }
                }
            }
            taken += 1;
        }
        if matches!(
            pipeline.status(),
            PipelineStatus::Failed(_) | PipelineStatus::NoSignal | PipelineStatus::Stopped
        ) {
            break;
        }
    }

    let elapsed = started.elapsed();
    let status = pipeline.status();
    let stats = pipeline.stats();
    let slot_stats = pipeline.slot_stats();
    let measured_fps = pipeline.average_fps();
    let average_wait = pipeline.average_frame_wait();
    pipeline.stop();

    let counters = CaptureCounters {
        status: status.label().to_string(),
        frames_requested: frames_to_take,
        frames_taken: taken,
        frames_delivered: stats.frames_delivered,
        frames_dropped: slot_stats.dropped,
        timeouts: stats.timeouts,
        disconnects: stats.disconnects,
        reconnects: stats.reconnects,
        errors: stats.errors,
        measured_fps,
        average_frame_wait_ms: average_wait.map(duration_ms),
        last_frame_wait_ms: (stats.frames_delivered > 0)
            .then(|| duration_ms(stats.last_frame_wait)),
        frame_width: frame_info.map(|(width, _, _)| width),
        frame_height: frame_info.map(|(_, height, _)| height),
        frame_format: frame_info.map(|(_, _, format)| format!("{format:?}")),
        elapsed_ms: elapsed.as_millis() as u64,
        saved_frame: saved.as_ref().map(|(path, _)| path.clone()),
        saved_frame_bytes: saved.as_ref().map(|(_, bytes)| *bytes),
    };

    let error = if let Some(save_error) = save_error {
        Some((EXIT_BACKEND, "save_frame_failed", save_error))
    } else if let PipelineStatus::Failed(message) = &status {
        let (code, kind) = if message.to_lowercase().contains("unsupported") {
            (EXIT_UNSUPPORTED, "unsupported_format")
        } else if message.to_lowercase().contains("busy")
            || message.to_lowercase().contains("another")
        {
            (EXIT_BACKEND, "busy")
        } else {
            (EXIT_BACKEND, "capture_failed")
        };
        Some((code, kind, message.clone()))
    } else if taken >= frames_to_take {
        None
    } else if status == PipelineStatus::NoSignal {
        Some((
            EXIT_NO_SIGNAL,
            "no_signal",
            format!(
                "no video frames arrived from {} (pipeline status no-signal): check the HDMI source/cable connected to the KVM device",
                options
                    .device
                    .as_deref()
                    .unwrap_or("the selected video device")
            ),
        ))
    } else if taken == 0 {
        Some((
            EXIT_NO_SIGNAL,
            "timeout",
            format!(
                "no video frames received within {} ms (pipeline status {})",
                options.timeout_ms,
                status.label()
            ),
        ))
    } else {
        Some((
            EXIT_NO_SIGNAL,
            "timeout",
            format!(
                "captured {taken}/{frames_to_take} frames before the {} ms timeout expired",
                options.timeout_ms
            ),
        ))
    };

    CaptureOutcome { counters, error }
}

fn duration_ms(duration: Duration) -> f32 {
    duration.as_secs_f64() as f32 * 1000.0
}

/// Synchronize the video chip SPDIFOUT before capture (GPIO0 -> SPDIFOUT),
/// otherwise some devices output valid but all-black frames. Best effort:
/// failures are ignored so unrelated cameras still capture normally.
fn initialize_chip_if_matched(matched: &[MatchedDevice], selection_reason: &str) {
    let Some(device_id) = selection_reason.strip_prefix("matched:") else {
        return;
    };
    let Some(device) = matched.iter().find(|device| device.device_id == device_id) else {
        return;
    };
    let Some(info) = device.control_device_info() else {
        return;
    };
    let _ = openterface_kvm_essential_platform::register_host_backends();
    let trace = std::env::var_os("OPENTERFACE_KVM_ESSENTIAL_VIDEO_TRACE").is_some();
    match ChipSession::open_initialized(&info) {
        Ok(session) => {
            if trace {
                eprintln!(
                    "[openterface-mf] chip init: chip={:?} startup={:?}",
                    session.chip(),
                    session.startup_state()
                );
            }
            let _ = session.close();
        }
        Err(error) => {
            if trace {
                eprintln!("[openterface-mf] chip init failed: {error}");
            }
        }
    }
}

/// Prepare a Media Foundation source and negotiated format for `--preview`.
pub fn prepare_preview(device: Option<&str>) -> Result<PreviewSource, PreviewPrepareError> {
    let snapshot = platform_snapshot();
    let mf_devices = list_mf_devices();
    let selection = select_device(&mf_devices, &snapshot.matched, device)?;
    let formats = list_mf_formats(&selection.unique_id).map_err(|error| {
        let (code, _, message) = map_video_error(&error);
        PreviewPrepareError {
            exit_code: code,
            message,
        }
    })?;
    let negotiated = select_format(None, &formats).ok_or_else(|| PreviewPrepareError {
        exit_code: EXIT_UNSUPPORTED,
        message: format!(
            "device {} exposes no supported capture format",
            selection.unique_id
        ),
    })?;
    initialize_chip_if_matched(&snapshot.matched, &selection.reason);
    let source = MfVideoSource::open(&selection.unique_id).map_err(|error| {
        let (code, _, message) = map_video_error(&error);
        PreviewPrepareError {
            exit_code: code,
            message,
        }
    })?;
    Ok(PreviewSource {
        source: Box::new(source),
        format: negotiated,
        device_unique_id: selection.unique_id,
        selection_reason: selection.reason,
    })
}

/// Re-open a Media Foundation source for an already selected preview device.
pub fn open_preview_source(device_unique_id: &str) -> Result<PreviewSource, String> {
    let formats = list_mf_formats(device_unique_id).map_err(|error| {
        let (_, _, message) = map_video_error(&error);
        message
    })?;
    let negotiated = select_format(None, &formats)
        .ok_or_else(|| format!("device {device_unique_id} exposes no supported capture format"))?;
    let source = MfVideoSource::open(device_unique_id).map_err(|error| {
        let (_, _, message) = map_video_error(&error);
        message
    })?;
    Ok(PreviewSource {
        source: Box::new(source),
        format: negotiated,
        device_unique_id: device_unique_id.to_string(),
        selection_reason: "reopen".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use openterface_kvm_essential_core::VideoChipKind;
    use openterface_kvm_essential_platform::UsbDevice;

    fn mf_devices() -> Vec<MfDeviceInfo> {
        vec![
            MfDeviceInfo {
                unique_id: r"\\?\usb#vid_345f&pid_2132&mi_00#9&1&0&0000#{guid}".to_string(),
                name: "Openterface".to_string(),
            },
            MfDeviceInfo {
                unique_id: r"\\?\usb#vid_322e&pid_202c&mi_00#5&2&0&0000#{guid}".to_string(),
                name: "Built-in Camera".to_string(),
            },
        ]
    }

    #[test]
    fn select_device_uses_requested_id_or_first_available() {
        let devices = mf_devices();
        let requested = r"\\?\usb#vid_322e&pid_202c&mi_00#5&2&0&0000#{guid}";
        let selected = select_device(&devices, &[], Some(requested)).unwrap();
        assert_eq!(selected.unique_id, requested);
        assert_eq!(selected.reason, "requested");

        let selected = select_device(&devices, &[], None).unwrap();
        assert_eq!(selected.unique_id, devices[0].unique_id);
        assert_eq!(selected.reason, "first-available");
    }

    #[test]
    fn select_device_prefers_matched_kvm_go_camera() {
        let devices = mf_devices();
        let usb = UsbDevice {
            vendor_id: 0x345F,
            product_id: 0x2132,
            name: "Openterface".into(),
            manufacturer: "MACROSILICON".into(),
            serial_number: String::new(),
            location: "8&1&0&0000".into(),
            backend: "setupapi".into(),
        };
        let matched = match_devices(
            &[usb],
            &[],
            &[CameraDescriptor {
                name: "Openterface".into(),
                vendor_id: Some(0x345F),
                product_id: Some(0x2132),
                unique_id: devices[0].unique_id.clone(),
                usb_location: None,
            }],
            &[],
        );
        assert!(matched
            .iter()
            .any(|device| device.video_chip == VideoChipKind::Ms2130s));
        let selected = select_device(&devices, &matched, None).unwrap();
        assert_eq!(selected.unique_id, devices[0].unique_id);
        assert!(selected.reason.starts_with("matched:"));
    }

    #[test]
    fn select_device_reports_missing_requested_and_empty_list() {
        let devices = mf_devices();
        let error = select_device(&devices, &[], Some("no-such-device")).unwrap_err();
        assert_eq!(error.exit_code, EXIT_NOT_FOUND);
        assert!(error.message.contains("no-such-device"));
        let error = select_device(&[], &[], None).unwrap_err();
        assert_eq!(error.exit_code, EXIT_NOT_FOUND);
    }
}
