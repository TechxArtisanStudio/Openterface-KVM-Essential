//! egui preview window for the `--preview` command (macOS, Phase 3).
//!
//! The capture pipeline runs on its own thread and only the latest frame is
//! consumed each repaint. Frames are uploaded as an RGBA texture and drawn with
//! aspect-preserving letterboxing; `F10`/`F11` toggles fullscreen.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui;
use openterface_audio::{LoopbackStats, LoopbackStatus};
use openterface_video::{
    letterbox, CapturePipeline, Frame, FrameFormat, PipelineOptions, PipelineStatus, VideoFormat,
};

use crate::audio::{prepare_preview_audio, PreviewAudio};
use crate::preview_input::{HostInput, VideoGeometry};
use crate::video::{map_video_error, PreviewSource};

const FRAME_TIMEOUT: Duration = Duration::from_millis(100);
const RECONNECT_DELAY: Duration = Duration::from_millis(150);
const NO_SIGNAL_AFTER_TIMEOUTS: u32 = 10;
const REPAINT_INTERVAL: Duration = Duration::from_millis(8);
const STATS_INTERVAL: Duration = Duration::from_millis(200);
const LOG_INTERVAL: Duration = Duration::from_secs(1);
/// First connect starts muted, then fades in after this delay (plan §3.6).
const AUDIO_FADE_IN_DELAY: Duration = Duration::from_millis(400);
/// Approximate number of bytes sampled when fingerprinting a frame.
const HASH_SAMPLE_TARGET: usize = 4096;

/// Append-only diagnostic log for `--preview --log <path>`.
///
/// One line per second records whether the capture pipeline is still
/// delivering frames (`delivered`, `fps`, `status`), whether the UI consumes
/// and uploads them (`shown`, `ui_updates`) and whether the image actually
/// changes (`hash`, `identical_streak`). This separates a stalled capture
/// from a static HDMI source without needing a terminal attached to the
/// bundled app.
struct DiagLog {
    file: Option<File>,
}

impl DiagLog {
    fn open(path: Option<&Path>) -> Self {
        let file = path.and_then(|path| {
            match std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                Ok(file) => Some(file),
                Err(error) => {
                    eprintln!("preview log {} unavailable: {error}", path.display());
                    None
                }
            }
        });
        Self { file }
    }

    fn line(&mut self, message: &str) {
        if let Some(file) = self.file.as_mut() {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs_f64())
                .unwrap_or(0.0);
            let _ = writeln!(file, "{stamp:.3} preview: {message}");
            let _ = file.flush();
        }
    }
}

pub fn run(prepared: PreviewSource, log_path: Option<&Path>) -> Result<(), String> {
    let log_path: Option<PathBuf> = log_path.map(Path::to_path_buf);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Openterface Preview")
            .with_inner_size([1280.0, 720.0])
            .with_min_inner_size([480.0, 320.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Openterface Preview",
        options,
        Box::new(move |cc| Ok(Box::new(PreviewApp::new(cc, prepared, log_path.as_deref())))),
    )
    .map_err(|error| error.to_string())
}

#[derive(Debug, Clone)]
struct PreviewStats {
    status: PipelineStatus,
    measured_fps: Option<f32>,
    average_wait_ms: Option<f32>,
    last_wait_ms: Option<f32>,
    frames_delivered: u64,
    frames_dropped: u64,
    timeouts: u64,
    disconnects: u64,
    reconnects: u64,
    errors: u64,
    last_error: Option<String>,
    /// Sequence number of the newest frame uploaded to the texture.
    last_sequence: u64,
    /// Age of the newest consumed frame (milliseconds since it was taken).
    frame_age_ms: Option<f32>,
    /// Consecutive frames whose fingerprint matched the previous frame.
    identical_streak: u64,
}

impl Default for PreviewStats {
    fn default() -> Self {
        Self {
            status: PipelineStatus::Starting,
            measured_fps: None,
            average_wait_ms: None,
            last_wait_ms: None,
            frames_delivered: 0,
            frames_dropped: 0,
            timeouts: 0,
            disconnects: 0,
            reconnects: 0,
            errors: 0,
            last_error: None,
            last_sequence: 0,
            frame_age_ms: None,
            identical_streak: 0,
        }
    }
}

struct PreviewApp {
    pipeline: Option<CapturePipeline>,
    startup_error: Option<String>,
    texture: Option<egui::TextureHandle>,
    frame_size: Option<[usize; 2]>,
    frame_format: Option<FrameFormat>,
    rgba_scratch: Vec<u8>,
    device_unique_id: String,
    selection_reason: String,
    negotiated_format: VideoFormat,
    stats: PreviewStats,
    last_stats_at: Instant,
    fullscreen: bool,
    frames_shown: u64,
    log: DiagLog,
    started: Instant,
    last_log_at: Instant,
    ui_updates: u64,
    last_frame_hash: Option<u64>,
    identical_frames_total: u64,
    identical_streak: u64,
    last_sequence: u64,
    last_frame_at: Option<Instant>,
    audio: Option<PreviewAudio>,
    audio_error: Option<String>,
    audio_stats: Option<LoopbackStats>,
    audio_volume_percent: u8,
    audio_muted: bool,
    audio_auto_unmute_at: Option<Instant>,
    input: HostInput,
    video_geometry: Option<VideoGeometry>,
}

impl PreviewApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        prepared: PreviewSource,
        log_path: Option<&Path>,
    ) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
        let mut log = DiagLog::open(log_path);
        let pipeline_options = PipelineOptions {
            frame_timeout: FRAME_TIMEOUT,
            reconnect_delay: RECONNECT_DELAY,
            no_signal_after_timeouts: NO_SIGNAL_AFTER_TIMEOUTS,
        };
        let (pipeline, startup_error) =
            match CapturePipeline::start(prepared.source, prepared.format, pipeline_options) {
                Ok(pipeline) => (Some(pipeline), None),
                Err(error) => {
                    let (_, _, message) = map_video_error(&error);
                    (None, Some(message))
                }
            };
        let now = Instant::now();
        let (audio, audio_error) = match prepare_preview_audio() {
            Ok(audio) => {
                audio.loopback.set_volume(0.8);
                audio.loopback.set_muted(true);
                (Some(audio), None)
            }
            Err(error) => (None, Some(error)),
        };
        let audio_auto_unmute_at = audio.as_ref().map(|_| now + AUDIO_FADE_IN_DELAY);
        let input = HostInput::connect(Some(&prepared.device_unique_id));
        log.line(&format!("input {}", input.summary()));
        log.line(&format!(
            "start version={} device={} selection={} format={} log=enabled",
            env!("CARGO_PKG_VERSION"),
            prepared.device_unique_id,
            prepared.selection_reason,
            prepared.format
        ));
        if let Some(error) = &startup_error {
            log.line(&format!("pipeline start failed: {error}"));
        }
        match &audio {
            Some(audio) => log.line(&format!(
                "audio start input={} ({}) output={} input_format={} output_format={}",
                audio.input_uid,
                audio.loopback.options().chunk_frames,
                audio.output_uid,
                audio.input_format,
                audio.output_format
            )),
            None => log.line(&format!(
                "audio unavailable (staying silent): {}",
                audio_error.as_deref().unwrap_or("-")
            )),
        }
        Self {
            pipeline,
            startup_error,
            texture: None,
            frame_size: None,
            frame_format: None,
            rgba_scratch: Vec::new(),
            device_unique_id: prepared.device_unique_id,
            selection_reason: prepared.selection_reason,
            negotiated_format: prepared.format,
            stats: PreviewStats::default(),
            last_stats_at: now,
            fullscreen: false,
            frames_shown: 0,
            log,
            started: now,
            last_log_at: now,
            ui_updates: 0,
            last_frame_hash: None,
            identical_frames_total: 0,
            identical_streak: 0,
            last_sequence: 0,
            last_frame_at: None,
            audio,
            audio_error,
            audio_stats: None,
            audio_volume_percent: 80,
            audio_muted: true,
            audio_auto_unmute_at,
            input,
            video_geometry: None,
        }
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.fullscreen = !self.fullscreen;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
    }

    fn consume_latest_frame(&mut self, ctx: &egui::Context) {
        let Some(pipeline) = self.pipeline.as_ref() else {
            return;
        };
        let Some(frame) = pipeline.slot().take() else {
            return;
        };
        let width = frame.width as usize;
        let height = frame.height as usize;
        if width == 0 || height == 0 {
            return;
        }
        let expected = Frame::expected_len(frame.width, frame.height, frame.format);
        if frame.data.len() != expected {
            return;
        }

        // Rgba8 is used directly; Bgra8/Rgb24 are expanded into the scratch
        // buffer so the texture upload always receives tightly packed RGBA.
        let rgba: &[u8] = match frame.format {
            FrameFormat::Rgba8 => &frame.data,
            FrameFormat::Bgra8 => {
                expand_bgra(&frame, &mut self.rgba_scratch);
                &self.rgba_scratch
            }
            FrameFormat::Rgb24 => {
                expand_rgb24(&frame.data, &mut self.rgba_scratch);
                &self.rgba_scratch
            }
        };
        let image = egui::ColorImage::from_rgba_unmultiplied([width, height], rgba);
        let hash = frame_hash(rgba);
        let options = egui::TextureOptions::LINEAR;
        match &mut self.texture {
            Some(texture) => texture.set(image, options),
            None => {
                self.texture = Some(ctx.load_texture("openterface-video-frame", image, options));
            }
        }
        if self.last_frame_hash == Some(hash) {
            self.identical_frames_total += 1;
            self.identical_streak += 1;
        } else {
            self.identical_streak = 0;
        }
        self.last_frame_hash = Some(hash);
        self.last_sequence = frame.sequence;
        self.last_frame_at = Some(Instant::now());
        self.frame_size = Some([width, height]);
        self.frame_format = Some(frame.format);
        self.frames_shown += 1;
    }

    fn refresh_stats(&mut self) {
        if self.last_stats_at.elapsed() < STATS_INTERVAL {
            return;
        }
        self.last_stats_at = Instant::now();
        if let Some(audio) = self.audio.as_ref() {
            self.audio_stats = Some(audio.loopback.stats());
        }
        let frame_age_ms = self
            .last_frame_at
            .map(|at| at.elapsed().as_secs_f32() * 1000.0);
        let last_sequence = self.last_sequence;
        let identical_streak = self.identical_streak;
        let Some(pipeline) = self.pipeline.as_ref() else {
            self.stats.frame_age_ms = frame_age_ms;
            self.stats.last_sequence = last_sequence;
            self.stats.identical_streak = identical_streak;
            return;
        };
        let stats = pipeline.stats();
        let slot_stats = pipeline.slot_stats();
        self.stats = PreviewStats {
            status: pipeline.status(),
            measured_fps: pipeline.average_fps(),
            average_wait_ms: pipeline
                .average_frame_wait()
                .map(|wait| wait.as_secs_f32() * 1000.0),
            last_wait_ms: (stats.frames_delivered > 0)
                .then_some(stats.last_frame_wait.as_secs_f32() * 1000.0),
            frames_delivered: stats.frames_delivered,
            frames_dropped: slot_stats.dropped,
            timeouts: stats.timeouts,
            disconnects: stats.disconnects,
            reconnects: stats.reconnects,
            errors: stats.errors,
            last_error: pipeline.last_error(),
            last_sequence,
            frame_age_ms,
            identical_streak,
        };
    }

    /// Write the once-per-second diagnostic line for `--log`.
    fn log_tick(&mut self) {
        if self.last_log_at.elapsed() < LOG_INTERVAL {
            return;
        }
        self.last_log_at = Instant::now();
        let stats = &self.stats;
        let identical_percent = if self.frames_shown > 0 {
            self.identical_frames_total as f32 * 100.0 / self.frames_shown as f32
        } else {
            0.0
        };
        let audio_summary = match &self.audio_stats {
            Some(stats) => format!(
                "audio_status={} audio_frames_written={} audio_peak={} audio_underruns={} audio_reconnects={} audio_volume={:.2} audio_muted={}",
                stats.status.label(),
                stats.frames_written,
                stats.output_peak,
                stats.underruns,
                stats.reconnects,
                stats.volume,
                stats.muted
            ),
            None => format!(
                "audio_status=unavailable audio_error={}",
                self.audio_error.as_deref().unwrap_or("-")
            ),
        };
        let line = format!(
            "t={:.1}s status={} delivered={} shown={} dropped={} timeouts={} disconnects={} reconnects={} errors={} fps={} avg_wait_ms={} seq={} hash={:016x} identical_streak={} identical_total={} ({:.1}%) frame_age_ms={} ui_updates={} last_error={} {} {}",
            self.started.elapsed().as_secs_f32(),
            stats.status.label(),
            stats.frames_delivered,
            self.frames_shown,
            stats.frames_dropped,
            stats.timeouts,
            stats.disconnects,
            stats.reconnects,
            stats.errors,
            stats
                .measured_fps
                .map(|fps| format!("{fps:.2}"))
                .unwrap_or_else(|| "-".to_string()),
            stats
                .average_wait_ms
                .map(|wait| format!("{wait:.2}"))
                .unwrap_or_else(|| "-".to_string()),
            self.last_sequence,
            self.last_frame_hash.unwrap_or(0),
            self.identical_streak,
            self.identical_frames_total,
            identical_percent,
            stats
                .frame_age_ms
                .map(|age| format!("{age:.1}"))
                .unwrap_or_else(|| "-".to_string()),
            self.ui_updates,
            stats.last_error.as_deref().unwrap_or("-"),
            audio_summary,
            self.input.log_fields(),
        );
        self.log.line(&line);
    }

    fn status_color(status: &PipelineStatus) -> egui::Color32 {
        match status {
            PipelineStatus::Streaming => egui::Color32::from_rgb(90, 200, 120),
            PipelineStatus::NoSignal | PipelineStatus::Disconnected => {
                egui::Color32::from_rgb(230, 190, 80)
            }
            PipelineStatus::Failed(_) => egui::Color32::from_rgb(235, 100, 100),
            _ => egui::Color32::from_gray(170),
        }
    }

    fn error_banner(&self) -> Option<String> {
        if let Some(error) = &self.startup_error {
            return Some(error.clone());
        }
        match &self.stats.status {
            PipelineStatus::Failed(message) => Some(message.clone()),
            PipelineStatus::NoSignal => Some(
                "No video signal: check the HDMI source and cable connected to the KVM device"
                    .to_string(),
            ),
            PipelineStatus::Disconnected => {
                Some("Video device disconnected; attempting to reconnect...".to_string())
            }
            _ => self.stats.last_error.clone(),
        }
    }

    fn draw_status_bar(&mut self, ctx: &egui::Context) {
        // While pointer capture is active the cursor is locked/hidden and
        // mouse buttons go to the target; disable interactive controls so a
        // click cannot also trigger the widget under the frozen cursor.
        let capturing = self.input.capture_state().active;
        egui::TopBottomPanel::top("openterface-preview-status").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.strong("Openterface Preview");
                ui.separator();
                ui.label(format!("device: {}", self.device_unique_id));
                ui.separator();
                ui.label(format!("format: {}", self.negotiated_format));
                ui.separator();
                let color = Self::status_color(&self.stats.status);
                ui.colored_label(color, format!("status: {}", self.stats.status.label()));
                if let Some(age) = self.stats.frame_age_ms {
                    if age > 1000.0 {
                        ui.colored_label(
                            egui::Color32::from_rgb(230, 190, 80),
                            format!("no frame for {:.1}s", age / 1000.0),
                        );
                    }
                }
                ui.separator();
                match self.stats.measured_fps {
                    Some(fps) => ui.label(format!("fps: {fps:.1}")),
                    None => ui.label("fps: -"),
                };
                ui.separator();
                match self.stats.average_wait_ms {
                    Some(wait) => ui.label(format!("frame wait: {wait:.1} ms avg")),
                    None => ui.label("frame wait: -"),
                };
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = if self.fullscreen {
                        "Exit fullscreen (F10)"
                    } else {
                        "Fullscreen (F10)"
                    };
                    if ui
                        .add_enabled(!capturing, egui::Button::new(label))
                        .clicked()
                    {
                        self.toggle_fullscreen(ctx);
                    }
                    if !self.selection_reason.is_empty() {
                        ui.label(format!("selected: {}", self.selection_reason));
                    }
                });
            });
        });

        let mut volume = self.audio_volume_percent;
        let mut muted = self.audio_muted;
        let mut user_toggled_mute = false;
        let input = self.input.snapshot();
        let mut request_toggle_capture = false;
        let mut request_toggle_relative = false;
        let mut request_reconnect_input = false;
        egui::TopBottomPanel::bottom("openterface-preview-footer").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(format!(
                    "shown {}  delivered {}  dropped {}",
                    self.frames_shown, self.stats.frames_delivered, self.stats.frames_dropped
                ));
                ui.separator();
                ui.label(format!(
                    "timeouts {}  disconnects {}  reconnects {}  errors {}",
                    self.stats.timeouts,
                    self.stats.disconnects,
                    self.stats.reconnects,
                    self.stats.errors
                ));
                ui.separator();
                match (self.frame_size, self.frame_format) {
                    (Some([width, height]), Some(format)) => {
                        ui.label(format!(
                            "frame: {width}x{height} {format:?}  seq {}  identical {}",
                            self.stats.last_sequence, self.stats.identical_streak
                        ));
                    }
                    _ => {
                        ui.label("frame: waiting");
                    }
                }
                ui.separator();
                if let Some(last) = self.stats.last_wait_ms {
                    ui.label(format!("last frame wait: {last:.1} ms"));
                }
                if let Some(age) = self.stats.frame_age_ms {
                    ui.label(format!("age: {age:.0} ms"));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label("F10/F11: fullscreen  Esc: exit fullscreen");
                });
            });
            ui.horizontal(|ui| {
                let audio_available = self.audio.is_some();
                ui.label("audio:");
                match (&self.audio_stats, audio_available) {
                    (Some(stats), true) => {
                        let color = match &stats.status {
                            LoopbackStatus::Streaming => egui::Color32::from_rgb(90, 200, 120),
                            LoopbackStatus::Reconnecting => egui::Color32::from_rgb(230, 190, 80),
                            LoopbackStatus::Failed(_) => egui::Color32::from_rgb(235, 100, 100),
                            _ => egui::Color32::from_gray(170),
                        };
                        ui.colored_label(color, stats.status.label());
                    }
                    (None, true) => {
                        ui.label("starting");
                    }
                    _ => {
                        ui.colored_label(egui::Color32::from_rgb(230, 190, 80), "unavailable");
                    }
                }
                ui.add_enabled(
                    audio_available && !capturing,
                    egui::Slider::new(&mut volume, 0..=100)
                        .suffix("%")
                        .text("volume"),
                );
                let mute_label = if muted { "Unmute" } else { "Mute" };
                if ui
                    .add_enabled(audio_available && !capturing, egui::Button::new(mute_label))
                    .clicked()
                {
                    muted = !muted;
                    user_toggled_mute = true;
                }
                if let Some(stats) = &self.audio_stats {
                    ui.separator();
                    ui.label(format!(
                        "written {} frames  peak {}  underruns {}  reconnects {}",
                        stats.frames_written, stats.output_peak, stats.underruns, stats.reconnects
                    ));
                    if let Some(error) = &stats.last_error {
                        ui.colored_label(
                            egui::Color32::from_rgb(230, 190, 80),
                            format!("audio error: {error}"),
                        );
                    }
                } else if let Some(error) = &self.audio_error {
                    ui.colored_label(
                        egui::Color32::from_rgb(230, 190, 80),
                        format!("audio silent: {error}"),
                    );
                }
            });
            ui.horizontal(|ui| {
                ui.label("input:");
                if input.connected {
                    ui.colored_label(egui::Color32::from_rgb(90, 200, 120), "connected");
                    let capture_label = if input.capture.active {
                        "Release mouse (F9)"
                    } else {
                        "Capture mouse (F9)"
                    };
                    if ui
                        .add_enabled(!input.capture.active, egui::Button::new(capture_label))
                        .clicked()
                    {
                        request_toggle_capture = true;
                    }
                    let mode_label = if input.capture.want_relative {
                        "Relative"
                    } else {
                        "Absolute"
                    };
                    if ui
                        .add_enabled(
                            input.relative_supported && !input.capture.active,
                            egui::Button::new(format!("Mouse: {mode_label}")),
                        )
                        .clicked()
                    {
                        request_toggle_relative = true;
                    }
                    ui.separator();
                    ui.label(format!(
                        "mode {}  grab {}",
                        input.capture.mouse_mode.label(),
                        input.capture.grab.label()
                    ));
                    if input.capture.fallback_active {
                        ui.colored_label(
                            egui::Color32::from_rgb(230, 190, 80),
                            input.policy_reason,
                        );
                    }
                    ui.separator();
                    let stats = input.stats;
                    ui.label(format!(
                        "sent {}  kbd {}  abs {}  rel {}  keys {}  repeats {}  dropped_px {}  releases {}",
                        input.sent_packets,
                        stats.keyboard_packets,
                        stats.mouse_absolute_packets,
                        stats.mouse_relative_packets,
                        stats.keys_pressed,
                        stats.repeats_ignored,
                        stats.relative_dropped_pixels,
                        stats.release_all_count,
                    ));
                    if let Some(error) = &input.send_error {
                        ui.colored_label(egui::Color32::from_rgb(235, 100, 100), error);
                        if ui.button("Reconnect input").clicked() {
                            request_reconnect_input = true;
                        }
                    }
                } else {
                    ui.colored_label(egui::Color32::from_rgb(230, 190, 80), "unavailable");
                    if ui.button("Reconnect input").clicked() {
                        request_reconnect_input = true;
                    }
                    if let Some(error) = &input.serial_error {
                        ui.label(error);
                    }
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label("F9: capture/release mouse  Esc: release capture");
                });
            });
        });

        if request_toggle_capture {
            self.input.toggle_capture();
        }
        if request_toggle_relative {
            self.input.toggle_relative();
        }
        if request_reconnect_input {
            self.input.reconnect(Some(&self.device_unique_id));
        }

        if volume != self.audio_volume_percent {
            self.audio_volume_percent = volume;
            if let Some(audio) = self.audio.as_ref() {
                audio.loopback.set_volume(f32::from(volume) / 100.0);
            }
        }
        if muted != self.audio_muted {
            self.audio_muted = muted;
            if user_toggled_mute {
                self.audio_auto_unmute_at = None;
            }
            if let Some(audio) = self.audio.as_ref() {
                audio.loopback.set_muted(muted);
            }
        }
    }

    fn draw_video(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(egui::Color32::BLACK))
            .show(ctx, |ui| {
                let available = ui.available_size();
                let (rect, _response) = ui.allocate_exact_size(available, egui::Sense::hover());
                self.video_geometry = self.frame_size.map(|[width, height]| {
                    VideoGeometry::new(
                        [rect.min.x, rect.min.y],
                        [rect.width(), rect.height()],
                        [width as u32, height as u32],
                    )
                });
                let painter = ui.painter_at(rect);
                painter.rect_filled(rect, 0.0, egui::Color32::BLACK);

                match (&self.texture, self.frame_size) {
                    (Some(texture), Some([width, height])) => {
                        if let Some(layout) =
                            letterbox(width as u32, height as u32, rect.width(), rect.height())
                        {
                            let target = egui::Rect::from_min_size(
                                rect.min + egui::vec2(layout.x, layout.y),
                                egui::vec2(layout.width, layout.height),
                            );
                            let uv = egui::Rect::from_min_max(
                                egui::pos2(0.0, 0.0),
                                egui::pos2(1.0, 1.0),
                            );
                            painter.image(texture.id(), target, uv, egui::Color32::WHITE);
                        }
                    }
                    _ => {
                        painter.text(
                            rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "Waiting for video frames...",
                            egui::FontId::proportional(18.0),
                            egui::Color32::from_gray(160),
                        );
                    }
                }

                if let Some(message) = self.error_banner() {
                    let banner = egui::Rect::from_min_size(
                        rect.min + egui::vec2(16.0, 16.0),
                        egui::vec2((rect.width() - 32.0).max(120.0), 44.0),
                    );
                    painter.rect_filled(
                        banner,
                        6.0,
                        egui::Color32::from_rgba_unmultiplied(130, 24, 24, 230),
                    );
                    painter.text(
                        banner.left_center() + egui::vec2(12.0, 0.0),
                        egui::Align2::LEFT_CENTER,
                        message,
                        egui::FontId::proportional(15.0),
                        egui::Color32::WHITE,
                    );
                }
            });
    }
}

impl eframe::App for PreviewApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.ui_updates += 1;
        let was_fullscreen = self.fullscreen;
        let toggle_requested = ctx
            .input(|input| input.key_pressed(egui::Key::F10) || input.key_pressed(egui::Key::F11));
        if toggle_requested {
            self.toggle_fullscreen(ctx);
        }
        if self.fullscreen && ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.toggle_fullscreen(ctx);
        }

        let (events, modifiers, focused, pointer) = ctx.input(|input| {
            (
                input.events.clone(),
                input.modifiers,
                input.focused,
                input.pointer.latest_pos(),
            )
        });
        if self.input.connected() {
            self.input.handle_frame(
                &events,
                modifiers,
                focused,
                was_fullscreen || self.fullscreen,
                self.video_geometry,
                pointer,
            );
        }

        if let Some(at) = self.audio_auto_unmute_at {
            if Instant::now() >= at {
                self.audio_auto_unmute_at = None;
                if self.audio_muted {
                    self.audio_muted = false;
                    if let Some(audio) = self.audio.as_ref() {
                        audio.loopback.set_muted(false);
                    }
                }
            }
        }

        self.consume_latest_frame(ctx);
        self.refresh_stats();
        self.log_tick();
        self.draw_status_bar(ctx);
        self.input.sync_viewport(ctx);
        self.draw_video(ctx);

        ctx.request_repaint_after(REPAINT_INTERVAL);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(pipeline) = self.pipeline.as_mut() {
            pipeline.stop();
        }
        if let Some(audio) = self.audio.as_mut() {
            audio.loopback.stop();
        }
        self.input.shutdown();
        self.log.line(&format!(
            "exit t={:.1}s shown={} ui_updates={} identical_total={} last_sequence={} audio_volume={} audio_muted={} input {}",
            self.started.elapsed().as_secs_f32(),
            self.frames_shown,
            self.ui_updates,
            self.identical_frames_total,
            self.last_sequence,
            self.audio_volume_percent,
            self.audio_muted,
            self.input.summary()
        ));
    }
}

/// Cheap FNV-1a fingerprint over roughly [`HASH_SAMPLE_TARGET`] evenly spaced
/// bytes of a frame, used to tell a static source from a stalled pipeline.
fn frame_hash(data: &[u8]) -> u64 {
    if data.is_empty() {
        return 0;
    }
    let stride = (data.len() / HASH_SAMPLE_TARGET).max(1);
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mut index = 0usize;
    while index < data.len() {
        hash ^= u64::from(data[index]);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        index += stride;
    }
    hash ^ data.len() as u64
}

fn expand_bgra(frame: &Frame, scratch: &mut Vec<u8>) {
    scratch.clear();
    scratch.reserve(frame.data.len());
    for pixel in frame.data.chunks_exact(4) {
        scratch.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
    }
}

fn expand_rgb24(data: &[u8], scratch: &mut Vec<u8>) {
    scratch.clear();
    scratch.reserve(data.len() / 3 * 4);
    for pixel in data.chunks_exact(3) {
        scratch.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expanders_convert_bgra_and_rgb24_to_rgba() {
        let mut scratch = Vec::new();
        let bgra = Frame::new(1, 1, 1, FrameFormat::Bgra8, vec![30, 20, 10, 255]);
        expand_bgra(&bgra, &mut scratch);
        assert_eq!(scratch, vec![10, 20, 30, 255]);

        expand_rgb24(&[1, 2, 3, 4, 5, 6], &mut scratch);
        assert_eq!(scratch, vec![1, 2, 3, 255, 4, 5, 6, 255]);
    }

    #[test]
    fn frame_hash_is_stable_and_detects_changed_frames() {
        let mut frame = vec![0u8; 1920 * 1080 * 4];
        let baseline = frame_hash(&frame);
        assert_eq!(baseline, frame_hash(&frame));
        assert_eq!(frame_hash(&[]), 0);

        // A changed sampled byte changes the hash.
        frame[0] = 1;
        assert_ne!(frame_hash(&frame), baseline);

        // Different sizes never collide.
        assert_ne!(frame_hash(&frame[..8]), frame_hash(&frame[..4]));
    }
}
