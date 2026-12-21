//! egui preview window for the `--preview` command (macOS/Windows, Phases 3-6).
//!
//! The window is driven by [`SessionOrchestrator`]: a background hot-plug
//! thread polls HID/serial/camera/audio once per second, the orchestrator
//! debounces changes and opens/closes the serial transport, chip session,
//! video pipeline and audio loopback in a fixed order. The capture pipeline
//! runs on its own thread and only the latest frame is consumed each
//! repaint. Frames are uploaded as an RGBA texture and drawn with
//! aspect-preserving letterboxing; `F9` toggles pointer capture, `F10`/`F11`
//! toggle fullscreen (where the top toolbar auto-hides and only appears after
//! resting the pointer in the top strip) and `Esc` releases capture / exits
//! fullscreen.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui;
use openterface_audio::{LoopbackStats, LoopbackStatus};
use openterface_core::{UsbMode, VideoInputStatus};
use openterface_kvm::serial::{CH9329_BAUDRATE_HIGH, CH9329_BAUDRATE_LOW};
use openterface_kvm::{SessionConfig, SessionOrchestrator, SessionState, Subsystem};
use openterface_video::{letterbox, Frame, FrameFormat, PipelineStatus, VideoFormat};

use crate::clipboard::read_clipboard_text;
use crate::preview_input::VideoGeometry;
use crate::preview_session::{spawn_discovery_poll, DiscoveryPoller, PreviewBackend, RawSnapshot};
use crate::preview_settings::PreviewSettings;
use crate::preview_theme::{self, palette, IconKind};
use crate::video::PreviewSource;

const REPAINT_INTERVAL: Duration = Duration::from_millis(8);
const STATS_INTERVAL: Duration = Duration::from_millis(200);
const LOG_INTERVAL: Duration = Duration::from_secs(1);
const STATUS_INTERVAL: Duration = Duration::from_secs(1);
/// Approximate number of bytes sampled when fingerprinting a frame.
const HASH_SAMPLE_TARGET: usize = 4096;
/// Fullscreen toolbar stays hidden until the pointer rests in the top strip.
const FULLSCREEN_TOOLBAR_REVEAL_DELAY: Duration = Duration::from_millis(500);
/// How long the toolbar remains after the pointer leaves it.
const FULLSCREEN_TOOLBAR_HIDE_DELAY: Duration = Duration::from_millis(700);
/// Height of the reveal trigger strip along the top edge of the window.
const FULLSCREEN_TOOLBAR_TOP_ZONE: f32 = 12.0;
/// Fallback toolbar height used until the overlay has been measured.
const FULLSCREEN_TOOLBAR_DEFAULT_HEIGHT: f32 = 54.0;

#[derive(Debug)]
struct FullscreenToolbarState {
    visible: bool,
    hover_started_at: Option<Instant>,
    hide_started_at: Option<Instant>,
    height: f32,
}

impl Default for FullscreenToolbarState {
    fn default() -> Self {
        Self {
            visible: true,
            hover_started_at: None,
            hide_started_at: None,
            height: FULLSCREEN_TOOLBAR_DEFAULT_HEIGHT,
        }
    }
}

impl FullscreenToolbarState {
    /// Reset when entering/leaving fullscreen: hidden in fullscreen, visible
    /// otherwise.
    fn reset(&mut self, fullscreen: bool) {
        self.visible = !fullscreen;
        self.hover_started_at = None;
        self.hide_started_at = None;
    }

    fn set_height(&mut self, height: f32) {
        if height.is_finite() && height > 0.0 {
            self.height = height;
        }
    }

    /// Advance the auto-hide state machine. Returns `true` when the toolbar
    /// transitioned from visible to hidden so callers can close floating UI.
    fn update(
        &mut self,
        fullscreen: bool,
        capturing: bool,
        pointer: Option<egui::Pos2>,
        keep_visible: bool,
        now: Instant,
    ) -> bool {
        if !fullscreen {
            self.visible = true;
            self.hover_started_at = None;
            self.hide_started_at = None;
            return false;
        }
        if capturing {
            let became_hidden = self.visible;
            self.visible = false;
            self.hover_started_at = None;
            self.hide_started_at = None;
            return became_hidden;
        }
        if !self.visible {
            self.hide_started_at = None;
            let in_top_zone = pointer.is_some_and(|pos| pos.y <= FULLSCREEN_TOOLBAR_TOP_ZONE);
            if !in_top_zone {
                self.hover_started_at = None;
                return false;
            }
            let started = *self.hover_started_at.get_or_insert(now);
            if now.duration_since(started) >= FULLSCREEN_TOOLBAR_REVEAL_DELAY {
                self.visible = true;
                self.hover_started_at = None;
                return false;
            }
            return false;
        }

        self.hover_started_at = None;
        let inside_toolbar = pointer.is_some_and(|pos| pos.y <= self.height);
        if keep_visible || inside_toolbar {
            self.hide_started_at = None;
            return false;
        }
        let started = *self.hide_started_at.get_or_insert(now);
        if now.duration_since(started) >= FULLSCREEN_TOOLBAR_HIDE_DELAY {
            self.visible = false;
            self.hide_started_at = None;
            return true;
        }
        false
    }
}

/// Append-only diagnostic log for `--preview --log <path>`.
///
/// One line per second records whether the capture pipeline is still
/// delivering frames (`delivered`, `fps`, `status`), whether the UI consumes
/// and uploads them (`shown`, `ui_updates`), whether the image actually
/// changes (`hash`, `identical_streak`) plus session/hot-plug/audio/input
/// state. This separates a stalled capture from a static HDMI source without
/// needing a terminal attached to the bundled app.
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

fn load_no_device_texture(ctx: &egui::Context) -> Option<egui::TextureHandle> {
    const NO_DEVICE_PNG: &[u8] = include_bytes!("../assets/NoDevice.png");
    let decoded = image::load_from_memory(NO_DEVICE_PNG).ok()?.into_rgba8();
    let (width, height) = (decoded.width() as usize, decoded.height() as usize);
    if width == 0 || height == 0 {
        return None;
    }
    let image = egui::ColorImage::from_rgba_unmultiplied([width, height], decoded.as_raw());
    Some(ctx.load_texture("openterface-no-device", image, egui::TextureOptions::LINEAR))
}

fn load_window_icon() -> Option<egui::IconData> {
    const ICON_PNG: &[u8] = include_bytes!("../assets/AppIcon.png");
    let decoded = image::load_from_memory(ICON_PNG).ok()?.into_rgba8();
    let (width, height) = (decoded.width(), decoded.height());
    if width == 0 || height == 0 {
        return None;
    }
    let size = width.min(height).min(256);
    let rgba = if width == size && height == size {
        decoded.into_raw()
    } else {
        image::imageops::resize(&decoded, size, size, image::imageops::FilterType::Lanczos3)
            .into_raw()
    };
    Some(egui::IconData {
        rgba,
        width: size,
        height: size,
    })
}

pub fn run(prepared: PreviewSource, log_path: Option<&Path>) -> Result<(), String> {
    let log_path: Option<PathBuf> = log_path.map(Path::to_path_buf);
    let title = format!("Openterface KVM - {}", env!("CARGO_PKG_VERSION"));
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(title.clone())
        .with_inner_size([1280.0, 800.0])
        .with_min_inner_size([960.0, 600.0]);
    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        &title,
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
            status: PipelineStatus::Stopped,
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
    session: SessionOrchestrator<PreviewBackend>,
    poller: DiscoveryPoller,
    latest_snapshot: Option<RawSnapshot>,
    texture: Option<egui::TextureHandle>,
    no_device_texture: Option<egui::TextureHandle>,
    frame_size: Option<[usize; 2]>,
    frame_format: Option<FrameFormat>,
    rgba_scratch: Vec<u8>,
    stats: PreviewStats,
    last_stats_at: Instant,
    fullscreen: bool,
    fullscreen_toolbar: FullscreenToolbarState,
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
    audio_stats: Option<LoopbackStats>,
    audio_volume_percent: u8,
    audio_muted: bool,
    video_geometry: Option<VideoGeometry>,
    last_state: SessionState,
    last_status_poll_at: Instant,
    usb_mode_polled: bool,
    device_select_error: Option<String>,
    last_device_count: usize,
    last_presence: Option<(bool, bool, bool, bool)>,
    closing_cleanup_done: bool,
    diagnostics_open: bool,
    audio_popup_open: bool,
    audio_popup_anchor: Option<egui::Pos2>,
    serial_popup_open: bool,
    serial_popup_anchor: Option<egui::Pos2>,
    settings: PreviewSettings,
    serial_baud_error: Option<String>,
    paste_error: Option<String>,
    paste_notice: Option<(String, Instant)>,
    paste_overlay_rect: Option<egui::Rect>,
}

impl PreviewApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        prepared: PreviewSource,
        log_path: Option<&Path>,
    ) -> Self {
        preview_theme::install(&cc.egui_ctx);
        let mut log = DiagLog::open(log_path);
        let _ = openterface_platform::register_host_backends();
        let config = SessionConfig::default();
        let format = prepared.format;
        let device_unique_id = prepared.device_unique_id.clone();
        let selection_reason = prepared.selection_reason.clone();
        let settings = PreviewSettings::load();
        let mut backend = PreviewBackend::new(prepared);
        backend.set_ch9329_baudrate_preference(settings.ch9329_baudrate);
        let session = SessionOrchestrator::new(config, backend);
        let poller = spawn_discovery_poll(config.hotplug_poll_ms);
        let now = Instant::now();
        log.line(&format!("input {}", session.backend().input().summary()));
        log.line(&format!(
            "start version={} device={} selection={} format={} log=enabled session_poll_ms={} debounce_ms={} reconnect_interval_ms={} max_reconnect_attempts={}",
            env!("CARGO_PKG_VERSION"),
            device_unique_id,
            selection_reason,
            format,
            config.hotplug_poll_ms,
            config.debounce_for_current_os(),
            config.reconnect_interval_ms,
            config.max_reconnect_attempts,
        ));
        Self {
            session,
            poller,
            latest_snapshot: None,
            texture: None,
            no_device_texture: load_no_device_texture(&cc.egui_ctx),
            frame_size: None,
            frame_format: None,
            rgba_scratch: Vec::new(),
            stats: PreviewStats::default(),
            last_stats_at: now,
            fullscreen: false,
            fullscreen_toolbar: FullscreenToolbarState::default(),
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
            audio_stats: None,
            audio_volume_percent: 80,
            audio_muted: true,
            video_geometry: None,
            last_state: SessionState::Discovering,
            last_status_poll_at: now,
            usb_mode_polled: false,
            device_select_error: None,
            last_device_count: 0,
            last_presence: None,
            closing_cleanup_done: false,
            diagnostics_open: false,
            audio_popup_open: false,
            audio_popup_anchor: None,
            serial_popup_open: false,
            serial_popup_anchor: None,
            settings,
            serial_baud_error: None,
            paste_error: None,
            paste_notice: None,
            paste_overlay_rect: None,
        }
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.fullscreen = !self.fullscreen;
        self.fullscreen_toolbar.reset(self.fullscreen);
        if self.fullscreen {
            self.audio_popup_open = false;
            self.serial_popup_open = false;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
    }

    fn consume_latest_frame(&mut self, ctx: &egui::Context) {
        let frame = match self.session.backend().pipeline() {
            Some(pipeline) => pipeline.slot().take(),
            None => None,
        };
        let Some(frame) = frame else {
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
        if let Some(audio) = self.session.backend().audio() {
            self.audio_stats = Some(audio.loopback.stats());
        } else {
            self.audio_stats = None;
        }
        let frame_age_ms = self
            .last_frame_at
            .map(|at| at.elapsed().as_secs_f32() * 1000.0);
        let last_sequence = self.last_sequence;
        let identical_streak = self.identical_streak;
        let pipeline_snapshot = self.session.backend().pipeline().map(|pipeline| {
            let stats = pipeline.stats();
            let slot_stats = pipeline.slot_stats();
            (
                pipeline.status(),
                pipeline.average_fps(),
                pipeline
                    .average_frame_wait()
                    .map(|wait| wait.as_secs_f32() * 1000.0),
                (stats.frames_delivered > 0)
                    .then_some(stats.last_frame_wait.as_secs_f32() * 1000.0),
                stats.frames_delivered,
                slot_stats.dropped,
                stats.timeouts,
                stats.disconnects,
                stats.reconnects,
                stats.errors,
                pipeline.last_error(),
            )
        });
        self.stats = match pipeline_snapshot {
            Some((
                status,
                measured_fps,
                average_wait_ms,
                last_wait_ms,
                frames_delivered,
                frames_dropped,
                timeouts,
                disconnects,
                reconnects,
                errors,
                last_error,
            )) => PreviewStats {
                status,
                measured_fps,
                average_wait_ms,
                last_wait_ms,
                frames_delivered,
                frames_dropped,
                timeouts,
                disconnects,
                reconnects,
                errors,
                last_error,
                last_sequence,
                frame_age_ms,
                identical_streak,
            },
            None => PreviewStats {
                status: PipelineStatus::Stopped,
                last_sequence,
                frame_age_ms,
                identical_streak,
                ..PreviewStats::default()
            },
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
        let audio_error = self.session.audio_error().map(str::to_string);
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
                audio_error.as_deref().unwrap_or("-")
            ),
        };
        let machine = self.session.machine();
        let backend = self.session.backend();
        let hdmi_summary = match backend.last_hdmi() {
            Some(status) => format!(
                "hdmi_connected={} hdmi_resolution={}x{} hdmi_fps_milli={}",
                status.hdmi_connected, status.width, status.height, status.fps_milli
            ),
            None => "hdmi_connected=- hdmi_resolution=- hdmi_fps_milli=-".to_string(),
        };
        let session_summary = format!(
            "session_state={} session_error={} session_error_class={} session_attempts={}/{} serial_open={} control_open={} video_started={} audio_started={} session_video_error={} session_audio_error={} device_count={} device_id={} generation={} profile={} chip={} firmware={} {} usb_mode={} usb_error={}",
            self.session.state().label(),
            machine.last_error().unwrap_or("-"),
            self.session
                .last_error_class()
                .map(|class| class.label())
                .unwrap_or("-"),
            machine.reconnect_attempts(),
            self.session.config().max_reconnect_attempts,
            self.session.serial_open(),
            self.session.control_open(),
            self.session.video_started(),
            self.session.audio_started(),
            self.session.video_error().unwrap_or("-"),
            self.session.audio_error().unwrap_or("-"),
            backend.devices().len(),
            backend.device_unique_id(),
            backend.generation().label(),
            backend.profile(),
            backend.chip_label().unwrap_or("-"),
            backend.firmware_label().as_deref().unwrap_or("-"),
            hdmi_summary,
            backend
                .usb_mode()
                .map(|mode| mode.label())
                .unwrap_or("-"),
            backend.usb_error().unwrap_or("-"),
        );
        let input_summary = backend.input().log_fields();
        let audio_devices = backend.audio_for_log();
        let line = format!(
            "t={:.1}s status={} delivered={} shown={} dropped={} timeouts={} disconnects={} reconnects={} errors={} fps={} avg_wait_ms={} last_wait_ms={} seq={} hash={:016x} identical_streak={} identical_total={} ({:.1}%) frame_age_ms={} ui_updates={} last_error={} {} {} {} {}",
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
            stats
                .last_wait_ms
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
            audio_devices,
            session_summary,
            input_summary,
        );
        self.log.line(&line);
    }

    fn status_color(status: &PipelineStatus) -> egui::Color32 {
        match status {
            PipelineStatus::Streaming => palette::SUCCESS,
            PipelineStatus::NoSignal | PipelineStatus::Disconnected => palette::WARNING,
            PipelineStatus::Failed(_) => palette::DANGER,
            _ => palette::TEXT_MUTED,
        }
    }

    fn session_color(state: SessionState) -> egui::Color32 {
        match state {
            SessionState::Ready => palette::SUCCESS,
            SessionState::Reconnecting => palette::WARNING,
            SessionState::Disconnected => palette::DANGER,
            _ => palette::TEXT_MUTED,
        }
    }

    fn audio_color(status: &LoopbackStatus) -> egui::Color32 {
        match status {
            LoopbackStatus::Streaming => palette::SUCCESS,
            LoopbackStatus::Reconnecting => palette::WARNING,
            LoopbackStatus::Failed(_) => palette::DANGER,
            _ => palette::TEXT_MUTED,
        }
    }

    fn error_banner_lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let state = self.session.state();
        match state {
            SessionState::Reconnecting => {
                let error = self
                    .session
                    .machine()
                    .last_error()
                    .unwrap_or("device disconnected");
                let mut text = format!("Reconnecting: {error}");
                if let Some(class) = self.session.last_error_class() {
                    text.push_str(&format!(" [{}]", class.label()));
                }
                let attempts = self.session.machine().reconnect_attempts();
                if attempts > 0 {
                    text.push_str(&format!(
                        " (attempt {}/{})",
                        attempts,
                        self.session.config().max_reconnect_attempts
                    ));
                }
                lines.push(text);
            }
            SessionState::Disconnected => {
                let error = self
                    .session
                    .machine()
                    .last_error()
                    .unwrap_or("session stopped");
                lines.push(format!(
                    "Session disconnected: {error}. Click Retry to reconnect."
                ));
            }
            _ => {}
        }
        if state == SessionState::Ready {
            if let Some(error) = self.session.video_error() {
                lines.push(format!("Video: {error}"));
            }
        }
        match &self.stats.status {
            PipelineStatus::Failed(message) => lines.push(format!("Video: {message}")),
            PipelineStatus::NoSignal if state == SessionState::Ready => lines.push(
                "No video signal: check the HDMI source and cable connected to the KVM device"
                    .to_string(),
            ),
            PipelineStatus::Disconnected if state == SessionState::Ready => {
                lines.push("Video device disconnected; attempting to reconnect...".to_string())
            }
            _ => {
                if let Some(error) = &self.stats.last_error {
                    if state == SessionState::Ready {
                        lines.push(format!("Video: {error}"));
                    }
                }
            }
        }
        let input = self.session.backend().input();
        if let Some(error) = input.serial_error() {
            lines.push(format!("Input: {error}"));
        }
        let snapshot = input.snapshot();
        if let Some(error) = &snapshot.send_error {
            lines.push(format!("Input: {error}"));
        }
        if let Some(error) = &self.device_select_error {
            lines.push(format!("Device: {error}"));
        }
        if let Some(error) = &self.serial_baud_error {
            lines.push(format!("Serial baudrate: {error}"));
        }
        if let Some(error) = &self.paste_error {
            lines.push(format!("Paste: {error}"));
        }
        lines
    }

    fn retry_session(&mut self) {
        self.session.restart();
        if self.latest_snapshot.is_some() {
            let presence = self.session.backend().presence();
            self.session.poll(Instant::now(), presence);
        }
        self.usb_mode_polled = false;
        self.device_select_error = None;
        self.serial_baud_error = None;
        self.paste_error = None;
        self.paste_notice = None;
        self.audio_stats = None;
        self.log.line("session restart requested (retry)");
    }

    fn switch_device(&mut self, device_id: &str) {
        match self.session.backend_mut().select_device(device_id) {
            Ok(()) => {
                self.session.restart();
                if let Some(raw) = self.latest_snapshot.clone() {
                    self.session.backend_mut().update_discovery(&raw);
                    let presence = self.session.backend().presence();
                    self.session.poll(Instant::now(), presence);
                }
                self.usb_mode_polled = false;
                self.device_select_error = None;
                self.serial_baud_error = None;
                self.paste_error = None;
                self.paste_notice = None;
                self.texture = None;
                self.frame_size = None;
                self.frame_format = None;
                self.stats = PreviewStats::default();
                self.last_frame_hash = None;
                self.identical_frames_total = 0;
                self.identical_streak = 0;
                self.last_sequence = 0;
                self.last_frame_at = None;
                self.audio_stats = None;
                self.log.line(&format!(
                    "device selected id={device_id} device={} format=pending",
                    self.session.backend().device_unique_id()
                ));
            }
            Err(error) => {
                self.device_select_error = Some(error.clone());
                self.log.line(&format!(
                    "device select failed id={device_id} error={error}"
                ));
            }
        }
    }

    fn apply_usb_mode(&mut self, mode: UsbMode) {
        match self.session.backend_mut().set_usb_mode(mode) {
            Ok(change) => self.log.line(&format!(
                "usb mode set mode={} route={} dtr_pulsed={:?}",
                change.mode.label(),
                change.route.label(),
                change.dtr_pulsed
            )),
            Err(error) => self.log.line(&format!(
                "usb mode failed mode={} error={error}",
                mode.label()
            )),
        }
    }

    fn draw_status_bar(&mut self, ctx: &egui::Context) {
        // While pointer capture is active the cursor is locked/hidden and
        // mouse buttons go to the target; disable interactive controls so a
        // click cannot also trigger the widget under the frozen cursor.
        let state = self.session.state();
        let machine_error = self.session.machine().last_error().map(str::to_string);
        let attempts = self.session.machine().reconnect_attempts();
        let max_attempts = self.session.config().max_reconnect_attempts;
        let error_class = self.session.last_error_class();
        let serial_open = self.session.serial_open();
        let control_open = self.session.control_open();
        let video_started = self.session.video_started();
        let audio_started = self.session.audio_started();
        let audio_error = self.session.audio_error().map(str::to_string);
        let hdmi: Option<VideoInputStatus> = self.session.backend().last_hdmi();
        let serial_port_path: Option<String> =
            self.session.backend().serial_port().map(str::to_string);
        let serial_baudrate: Option<u32> = self.session.backend().serial_baudrate();
        let serial_baud_error = self.serial_baud_error.clone();
        let is_ch9329 = self.session.backend().is_ch9329();
        let paste_progress = self.session.backend().input().paste_progress();
        let pasting = paste_progress.is_some();
        let pipeline_status_label = self.stats.status.label().to_string();
        let selected_device_id = self
            .session
            .backend()
            .target_device_id()
            .map(str::to_string);
        let devices = self.session.backend().devices().to_vec();
        let device_name = self.session.backend().device_name().to_string();
        let generation = self.session.backend().generation();
        let profile = self.session.backend().profile().to_string();
        let device_unique_id = self.session.backend().device_unique_id().to_string();
        let selection_reason = self.session.backend().selection_reason().to_string();
        let negotiated_format: Option<VideoFormat> = self.session.backend().video_format();
        let usb_mode = self.session.backend().usb_mode();
        let usb_error = self.session.backend().usb_error().map(str::to_string);
        let supports_usb = self.session.backend().supports_usb_switch();
        let chip_label = self.session.backend().chip_label().map(str::to_string);
        let firmware = self.session.backend().firmware_label();
        let target_chip = self.session.backend().target_chip_summary();
        let control_degraded = self.session.backend().control_degraded();
        let audio_available = self.session.backend().audio().is_some();
        let input = self.session.backend().input().snapshot();
        let video_format = negotiated_format
            .map(|format| format.to_string())
            .unwrap_or_else(|| "(pending)".to_string());
        let video_label = if video_started {
            match self.stats.measured_fps {
                Some(fps) => format!("{} ({fps:.1} fps)", self.stats.status.label()),
                None => self.stats.status.label().to_string(),
            }
        } else {
            "stopped".to_string()
        };
        let audio_label = if let Some(stats) = &self.audio_stats {
            stats.status.label().to_string()
        } else if audio_available {
            "starting".to_string()
        } else {
            "unavailable".to_string()
        };
        let audio_status_color = self
            .audio_stats
            .as_ref()
            .map(|stats| Self::audio_color(&stats.status))
            .unwrap_or(palette::TEXT_MUTED);
        let video_status_color = Self::status_color(&self.stats.status);
        let capturing = input.capture.active;
        let fullscreen = self.fullscreen;
        let toolbar_visible_in_fullscreen = self.fullscreen_toolbar.visible;
        let audio_popup_open = self.audio_popup_open;
        let serial_popup_open = self.serial_popup_open;
        let diagnostics_open = self.diagnostics_open;
        let frames_shown = self.frames_shown;
        let frames_delivered = self.stats.frames_delivered;
        let frames_dropped = self.stats.frames_dropped;
        let frame_size = self.frame_size;
        let frame_format = self.frame_format;
        let last_sequence = self.stats.last_sequence;
        let identical_streak = self.stats.identical_streak;
        let input_ready = state == SessionState::Ready && input.connected;

        let mut volume = self.audio_volume_percent;
        let mut muted = self.audio_muted;
        let mut user_toggled_mute = false;
        let mut request_toggle_capture = false;
        let mut request_toggle_relative = false;
        let mut request_fullscreen = false;
        let mut request_retry = false;
        let mut requested_device: Option<String> = None;
        let mut requested_baudrate: Option<u32> = None;
        let mut requested_usb_mode: Option<UsbMode> = None;
        let mut request_toggle_diagnostics = false;
        let mut request_paste = false;
        let mut request_cancel_paste = false;
        let mut audio_popup_toggle = false;
        let mut audio_anchor: Option<egui::Pos2> = None;
        let mut serial_popup_toggle = false;
        let mut serial_anchor: Option<egui::Pos2> = None;

        {
            let mut draw_toolbar = |ui: &mut egui::Ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                    preview_theme::brand(ui);
                    preview_theme::divider(ui);

                    // Session state + hover details (mirrors the macOS toolbar status items).
                    let mut session_text = state.label().to_string();
                    if state == SessionState::Reconnecting && attempts > 0 {
                        session_text.push_str(&format!(" {attempts}/{max_attempts}"));
                    }
                    let mut session_tip = format!(
                        "Session: {}\nDevice: {device_name} [{}]\nProfile: {profile}\nDevice ID: {device_unique_id}\nSelection: {selection_reason}",
                        state.label(),
                        generation.label()
                    );
                    if state != SessionState::Ready {
                        if let Some(class) = error_class {
                            session_tip.push_str(&format!("\nError class: {}", class.label()));
                        }
                    }
                    if let Some(error) = &machine_error {
                        if state == SessionState::Reconnecting
                            || state == SessionState::Disconnected
                        {
                            session_tip.push_str(&format!("\nLast error: {error}"));
                        }
                    }
                    preview_theme::pill(ui, Self::session_color(state), &session_text)
                        .on_hover_text(session_tip);
                    if state != SessionState::Ready {
                        if let Some(class) = error_class {
                            preview_theme::pill(ui, palette::WARNING, class.label());
                        }
                    }
                    if state == SessionState::Disconnected
                        && preview_theme::soft_button(ui, "Retry", palette::ACCENT_BRIGHT, true)
                            .clicked()
                    {
                        request_retry = true;
                    }

                    if devices.len() > 1 {
                        preview_theme::divider(ui);
                        let current = devices
                            .iter()
                            .find(|device| {
                                Some(device.device_id.as_str()) == selected_device_id.as_deref()
                            })
                            .map(|device| device.label())
                            .unwrap_or_else(|| format!("{device_name} [{}]", generation.label()));
                        ui.add_enabled_ui(!capturing, |ui| {
                            egui::ComboBox::from_id_salt("openterface-device-select")
                                .selected_text(
                                    egui::RichText::new(current).size(11.5).color(palette::TEXT),
                                )
                                .width(176.0)
                                .show_ui(ui, |ui| {
                                    for device in &devices {
                                        let selected = Some(device.device_id.as_str())
                                            == selected_device_id.as_deref();
                                        if ui.selectable_label(selected, device.label()).clicked()
                                            && !selected
                                        {
                                            requested_device = Some(device.device_id.clone());
                                        }
                                    }
                                });
                        });
                    }

                    preview_theme::divider(ui);

                    // Pointer capture + mouse mode.
                    if input.capture.active {
                        preview_theme::pill(ui, palette::DANGER, "Captured · F9 / Esc")
                            .on_hover_text("Pointer is captured — press F9 or Esc to release.");
                    } else if preview_theme::primary_button(ui, "Capture", input_ready && !pasting)
                        .on_hover_text(
                            "Capture the pointer and forward keyboard / mouse to the target (F9)",
                        )
                        .clicked()
                    {
                        request_toggle_capture = true;
                    }
                    let mode_label = if input.capture.want_relative {
                        "Relative"
                    } else {
                        "Absolute"
                    };
                    let relative_enabled =
                        input_ready && input.relative_supported && !input.capture.active;
                    if preview_theme::chip(
                        ui,
                        input.capture.want_relative,
                        mode_label,
                        relative_enabled,
                    )
                    .on_hover_text(if input.capture.want_relative {
                        "Mouse mode: Relative — click to switch to Absolute"
                    } else {
                        "Mouse mode: Absolute — click to switch to Relative"
                    })
                    .clicked()
                    {
                        request_toggle_relative = true;
                    }
                    if input.capture.fallback_active {
                        preview_theme::pill(ui, palette::WARNING, input.policy_reason);
                    }

                    // Host Paste: type the host clipboard to the target.
                    let paste_enabled = input_ready && !pasting && !capturing;
                    if preview_theme::soft_button(ui, "Paste", palette::TEXT, paste_enabled)
                        .on_hover_text(
                            "Paste host clipboard to target (types text as keyboard input)\nNewlines/tabs are supported; non-ASCII characters are skipped.",
                        )
                        .clicked()
                    {
                        request_paste = true;
                    }
                    if pasting {
                        preview_theme::pill(ui, palette::ACCENT_BRIGHT, "Pasting");
                    }

                    // Right-aligned macOS-style toolbar items.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                        let right_space = ui.available_width();

                        // USB Host / Target switch.
                        let usb_switch_enabled = state == SessionState::Ready
                            && control_open
                            && supports_usb
                            && !capturing;
                        let target_selected = usb_mode == Some(UsbMode::Target);
                        let usb_label = if target_selected {
                            "Target"
                        } else if usb_mode == Some(UsbMode::Host) {
                            "Host"
                        } else {
                            "USB"
                        };
                        let mut usb_tip = match usb_mode {
                            Some(UsbMode::Target) => {
                                "Switchable USB port (storage): Target — click to switch to Host"
                                    .to_string()
                            }
                            Some(UsbMode::Host) => {
                                "Switchable USB port (storage): Host — click to switch to Target"
                                    .to_string()
                            }
                            None if supports_usb
                                && state == SessionState::Ready
                                && control_open =>
                            {
                                "Switchable USB port (storage): role unknown — click to switch to Target"
                                    .to_string()
                            }
                            _ if !supports_usb => {
                                "USB role switch is not supported by this device".to_string()
                            }
                            _ => {
                                "USB role switch is unavailable until the session is ready"
                                    .to_string()
                            }
                        };
                        if supports_usb && !control_open && state == SessionState::Ready {
                            usb_tip.push_str("\nControl channel is offline.");
                        }
                        if let Some(error) = &usb_error {
                            usb_tip.push_str(&format!("\nUSB error: {error}"));
                        }
                        if preview_theme::toggle_switch(
                            ui,
                            target_selected,
                            usb_label,
                            usb_switch_enabled,
                        )
                        .on_hover_text(usb_tip.clone())
                        .clicked()
                        {
                            requested_usb_mode = Some(if target_selected {
                                UsbMode::Host
                            } else {
                                UsbMode::Target
                            });
                        }
                        if usb_error.is_some()
                            || (supports_usb && !control_open && state == SessionState::Ready)
                        {
                            preview_theme::icon(ui, IconKind::Warning, palette::DANGER)
                                .on_hover_text(usb_tip);
                        }

                        preview_theme::divider(ui);

                        // Audio: speaker button (colored by state) with a volume/mute popover.
                        let audio_button_enabled = audio_available && !capturing;
                        let speaker_muted = muted || !audio_available;
                        let speaker_color = if !audio_available {
                            palette::TEXT_FAINT
                        } else if muted {
                            palette::WARNING
                        } else {
                            audio_status_color
                        };
                        let speaker = preview_theme::icon_button(
                            ui,
                            IconKind::Speaker {
                                muted: speaker_muted,
                            },
                            speaker_color,
                            audio_popup_open,
                            audio_button_enabled,
                        )
                        .on_hover_text(format!("Audio: {audio_label} — click for volume & mute"));
                        if speaker.clicked() {
                            audio_popup_toggle = true;
                            audio_anchor = Some(speaker.rect.right_bottom() + egui::vec2(0.0, 6.0));
                        }

                        // Fullscreen.
                        let fs_color = if fullscreen {
                            palette::ACCENT_BRIGHT
                        } else {
                            palette::TEXT
                        };
                        if preview_theme::icon_button(
                            ui,
                            IconKind::Fullscreen,
                            fs_color,
                            fullscreen,
                            !capturing,
                        )
                        .on_hover_text(if fullscreen {
                            "Exit fullscreen (F10)"
                        } else {
                            "Enter fullscreen (F10)"
                        })
                        .clicked()
                        {
                            request_fullscreen = true;
                        }

                        // Diagnostics drawer toggle.
                        let diag_color = if diagnostics_open {
                            palette::ACCENT_BRIGHT
                        } else {
                            palette::TEXT
                        };
                        if preview_theme::icon_button(
                            ui,
                            IconKind::Info,
                            diag_color,
                            diagnostics_open,
                            !capturing,
                        )
                        .on_hover_text(if diagnostics_open {
                            "Hide diagnostics"
                        } else {
                            "Show diagnostics"
                        })
                        .clicked()
                        {
                            request_toggle_diagnostics = true;
                        }

                        // Keyboard / mouse link indicators (dropped when the
                        // toolbar is very tight, e.g. multi-device + error).
                        if right_space >= 305.0 {
                            preview_theme::divider(ui);
                            let input_color = if input.connected {
                                palette::SUCCESS
                            } else {
                                palette::TEXT_FAINT
                            };
                            let mouse_color = if input.connected
                                && input.capture.want_relative
                                && !input.relative_supported
                            {
                                palette::WARNING
                            } else {
                                input_color
                            };
                            preview_theme::icon(ui, IconKind::Mouse, mouse_color).on_hover_text(
                                format!(
                                    "Mouse: {}\nMode: {mode_label}\nCapture: {}",
                                    if input.connected {
                                        "connected"
                                    } else {
                                        "offline"
                                    },
                                    if input.capture.active {
                                        "active"
                                    } else {
                                        "released"
                                    }
                                ),
                            );
                            preview_theme::icon(ui, IconKind::Keyboard, input_color)
                                .on_hover_text(format!(
                                    "Keyboard: {}\nInput packets sent: {}",
                                    if input.connected {
                                        "connected"
                                    } else {
                                        "offline"
                                    },
                                    input.sent_packets
                                ));
                        }

                        // Serial info (two-line). On CH9329 the item is also the
                        // baudrate selector, mirroring the audio icon popover.
                        let serial_min_space = if is_ch9329 { 300.0 } else { 520.0 };
                        if right_space >= serial_min_space {
                            preview_theme::divider(ui);
                            let (serial_title, serial_subtitle, serial_color) =
                                match (&serial_port_path, serial_open) {
                                    (Some(path), true) => {
                                        let base = path.rsplit('/').next().unwrap_or(path.as_str());
                                        (
                                            preview_theme::truncate_mid(base, 19),
                                            serial_baudrate
                                                .map(|baud| format!("{baud} bps"))
                                                .unwrap_or_else(|| "open".to_string()),
                                            palette::SUCCESS,
                                        )
                                    }
                                    _ => (
                                        "serial".to_string(),
                                        "closed".to_string(),
                                        palette::TEXT_FAINT,
                                    ),
                                };
                            let mut serial_tip = format!(
                                "Serial: {} ({})",
                                serial_port_path.as_deref().unwrap_or("no port"),
                                if serial_open { "open" } else { "closed" }
                            );
                            if let Some(baud) = serial_baudrate {
                                serial_tip.push_str(&format!("\nBaudrate: {baud} bps"));
                            }
                            serial_tip.push_str(&format!(
                                "\nInput packets sent: {}",
                                input.sent_packets
                            ));
                            if is_ch9329 {
                                serial_tip.push_str(
                                    "\nClick to change baudrate (9600 / 115200)",
                                );
                            }
                            let response = if is_ch9329 {
                                let serial_click_enabled =
                                    serial_baudrate.is_some() && !capturing;
                                preview_theme::two_line_info_button(
                                    ui,
                                    IconKind::Cable,
                                    serial_color,
                                    &serial_title,
                                    &serial_subtitle,
                                    serial_popup_open,
                                    serial_click_enabled,
                                )
                            } else {
                                preview_theme::two_line_info(
                                    ui,
                                    IconKind::Cable,
                                    serial_color,
                                    &serial_title,
                                    &serial_subtitle,
                                )
                            };
                            let response = response.on_hover_text(serial_tip);
                            if is_ch9329 && response.clicked() {
                                serial_popup_toggle = true;
                                serial_anchor =
                                    Some(response.rect.right_bottom() + egui::vec2(0.0, 6.0));
                            }
                        }

                        // Resolution / HDMI info (two-line, mirrors macOS ResolutionView).
                        if right_space >= 370.0 {
                            let (res_title, res_subtitle, res_color, res_tip) = match hdmi {
                                Some(status) if status.hdmi_connected => {
                                    let title = format!("{}x{}", status.width, status.height);
                                    let subtitle =
                                        format!("{:.0} Hz", status.fps_milli as f32 / 1000.0);
                                    let tip = format!(
                                        "HDMI input: {}x{} @ {:.3} fps\nPixel clock: {:.2} MHz\nCapture: {video_format}\nPipeline: {pipeline_status_label}",
                                        status.width,
                                        status.height,
                                        status.fps_milli as f32 / 1000.0,
                                        status.pixel_clock_khz as f32 / 1000.0
                                    );
                                    (title, subtitle, palette::SUCCESS, tip)
                                }
                                Some(_) => (
                                    "no signal".to_string(),
                                    "HDMI".to_string(),
                                    palette::WARNING,
                                    "HDMI input has no signal".to_string(),
                                ),
                                None => {
                                    let (title, subtitle) = match frame_size {
                                        Some([width, height]) => (
                                            format!("{width}x{height}"),
                                            frame_format
                                                .map(|format| format!("{format:?}"))
                                                .unwrap_or_default(),
                                        ),
                                        None => ("—".to_string(), "video".to_string()),
                                    };
                                    let tip = format!(
                                        "HDMI status pending\nCapture: {video_format}\nPipeline: {pipeline_status_label}"
                                    );
                                    (title, subtitle, palette::TEXT_MUTED, tip)
                                }
                            };
                            preview_theme::two_line_info(
                                ui,
                                IconKind::Display,
                                res_color,
                                &res_title,
                                &res_subtitle,
                            )
                            .on_hover_text(res_tip);
                        } else {
                            let display_color = match hdmi {
                                Some(status) if status.hdmi_connected => palette::SUCCESS,
                                Some(_) => palette::WARNING,
                                None => video_status_color,
                            };
                            preview_theme::icon(ui, IconKind::Display, display_color)
                                .on_hover_text(format!(
                                    "HDMI / video: {video_label}\nCapture: {video_format}"
                                ));
                        }
                    });
                });
            };
            if fullscreen {
                if toolbar_visible_in_fullscreen {
                    let screen_width = ctx.screen_rect().width();
                    let bar_rect =
                        egui::Area::new(egui::Id::new("openterface-preview-toolbar-overlay"))
                            .order(egui::Order::Foreground)
                            .fixed_pos(egui::pos2(0.0, 0.0))
                            .show(ctx, |ui| {
                                egui::Frame::new()
                                    .fill(palette::BG_PANEL)
                                    .inner_margin(egui::Margin::symmetric(12, 8))
                                    .stroke(egui::Stroke::new(1.0_f32, palette::BORDER))
                                    .show(ui, |ui| {
                                        ui.set_width((screen_width - 24.0).max(0.0));
                                        draw_toolbar(ui);
                                    })
                                    .response
                                    .rect
                            })
                            .inner;
                    self.fullscreen_toolbar.set_height(bar_rect.height());
                }
            } else {
                egui::TopBottomPanel::top("openterface-preview-toolbar")
                    .frame(
                        egui::Frame::new()
                            .fill(palette::BG_PANEL)
                            .inner_margin(egui::Margin::symmetric(12, 8))
                            .stroke(egui::Stroke::new(1.0_f32, palette::BORDER)),
                    )
                    .show(ctx, |ui| {
                        draw_toolbar(ui);
                    });
            }
        }
        if audio_popup_toggle {
            self.audio_popup_open = !self.audio_popup_open;
            self.audio_popup_anchor = audio_anchor;
            if self.audio_popup_open {
                self.serial_popup_open = false;
            }
        }
        if serial_popup_toggle {
            self.serial_popup_open = !self.serial_popup_open;
            self.serial_popup_anchor = serial_anchor;
            if self.serial_popup_open {
                self.audio_popup_open = false;
            }
        }
        if request_toggle_diagnostics {
            self.diagnostics_open = !self.diagnostics_open;
        }

        if self.audio_popup_open {
            if let Some(anchor) = self.audio_popup_anchor {
                let popup = egui::Area::new(egui::Id::new("openterface-audio-popup"))
                    .order(egui::Order::Foreground)
                    .pivot(egui::Align2::RIGHT_TOP)
                    .fixed_pos(anchor)
                    .show(ctx, |ui| {
                        egui::Frame::new()
                            .fill(palette::BG_PANEL)
                            .stroke(egui::Stroke::new(1.0_f32, palette::BORDER_STRONG))
                            .corner_radius(10)
                            .inner_margin(egui::Margin::same(12))
                            .show(ui, |ui| {
                                ui.set_width(220.0);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new("Audio")
                                            .size(12.5)
                                            .strong()
                                            .color(palette::TEXT),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            preview_theme::pill(
                                                ui,
                                                audio_status_color,
                                                &audio_label,
                                            );
                                        },
                                    );
                                });
                                ui.add_space(4.0);
                                ui.add_enabled_ui(audio_available && !capturing, |ui| {
                                    ui.spacing_mut().slider_width = 138.0;
                                    ui.horizontal(|ui| {
                                        ui.label(
                                            egui::RichText::new("Volume")
                                                .size(11.0)
                                                .color(palette::TEXT_MUTED),
                                        );
                                        ui.add(egui::Slider::new(&mut volume, 0..=100).suffix("%"))
                                            .on_hover_text("Audio volume");
                                    });
                                    ui.add_space(2.0);
                                    ui.horizontal(|ui| {
                                        let mute_label = if muted { "Unmute" } else { "Mute" };
                                        if preview_theme::ghost_button(
                                            ui,
                                            mute_label,
                                            audio_available && !capturing,
                                        )
                                        .clicked()
                                        {
                                            muted = !muted;
                                            user_toggled_mute = true;
                                        }
                                        ui.label(
                                            egui::RichText::new(format!("{volume}%"))
                                                .size(10.5)
                                                .monospace()
                                                .color(palette::TEXT_MUTED),
                                        );
                                    });
                                });
                                if let Some(stats) = &self.audio_stats {
                                    ui.add_space(4.0);
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "peak {:.3} · underruns {} · reconnects {}",
                                            stats.output_peak, stats.underruns, stats.reconnects
                                        ))
                                        .size(9.5)
                                        .monospace()
                                        .color(palette::TEXT_FAINT),
                                    );
                                }
                                if let Some(error) = &audio_error {
                                    ui.add_space(4.0);
                                    ui.label(
                                        egui::RichText::new(format!("audio: {error}"))
                                            .size(10.5)
                                            .color(palette::WARNING),
                                    );
                                }
                            });
                    });
                let popup_rect = popup.response.rect;
                let clicked_outside = ctx.input(|input| {
                    input.pointer.any_click()
                        && input
                            .pointer
                            .interact_pos()
                            .is_some_and(|pos| !popup_rect.contains(pos))
                });
                if clicked_outside && !audio_popup_toggle {
                    self.audio_popup_open = false;
                }
                if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
                    self.audio_popup_open = false;
                }
            } else {
                self.audio_popup_open = false;
            }
        }

        if self.serial_popup_open {
            if let Some(anchor) = self.serial_popup_anchor {
                let mut close_serial_popup = false;
                let popup = egui::Area::new(egui::Id::new("openterface-serial-popup"))
                    .order(egui::Order::Foreground)
                    .pivot(egui::Align2::RIGHT_TOP)
                    .fixed_pos(anchor)
                    .show(ctx, |ui| {
                        egui::Frame::new()
                            .fill(palette::BG_PANEL)
                            .stroke(egui::Stroke::new(1.0_f32, palette::BORDER_STRONG))
                            .corner_radius(10)
                            .inner_margin(egui::Margin::same(12))
                            .show(ui, |ui| {
                                ui.set_width(220.0);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new("Serial")
                                            .size(12.5)
                                            .strong()
                                            .color(palette::TEXT),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            preview_theme::pill(
                                                ui,
                                                if serial_open {
                                                    palette::SUCCESS
                                                } else {
                                                    palette::TEXT_FAINT
                                                },
                                                "CH9329",
                                            );
                                        },
                                    );
                                });
                                ui.add_space(4.0);
                                preview_theme::meta(
                                    ui,
                                    "port",
                                    serial_port_path.as_deref().unwrap_or("-"),
                                    palette::TEXT_MUTED,
                                );
                                ui.add_space(4.0);
                                ui.label(
                                    egui::RichText::new("Baud rate")
                                        .size(11.0)
                                        .color(palette::TEXT_MUTED),
                                );
                                ui.add_space(2.0);
                                ui.add_enabled_ui(serial_baudrate.is_some() && !capturing, |ui| {
                                    for baudrate in [CH9329_BAUDRATE_LOW, CH9329_BAUDRATE_HIGH] {
                                        let selected = serial_baudrate == Some(baudrate);
                                        let label = if baudrate == CH9329_BAUDRATE_HIGH {
                                            format!("{baudrate} bps (recommended)")
                                        } else {
                                            format!("{baudrate} bps")
                                        };
                                        if ui.selectable_label(selected, label).clicked()
                                            && !selected
                                        {
                                            requested_baudrate = Some(baudrate);
                                            close_serial_popup = true;
                                        }
                                    }
                                });
                                if let Some(error) = &serial_baud_error {
                                    ui.add_space(4.0);
                                    ui.label(
                                        egui::RichText::new(format!("serial: {error}"))
                                            .size(10.5)
                                            .color(palette::WARNING),
                                    );
                                }
                            });
                    });
                let popup_rect = popup.response.rect;
                if close_serial_popup {
                    self.serial_popup_open = false;
                }
                let clicked_outside = ctx.input(|input| {
                    input.pointer.any_click()
                        && input
                            .pointer
                            .interact_pos()
                            .is_some_and(|pos| !popup_rect.contains(pos))
                });
                if clicked_outside && !serial_popup_toggle {
                    self.serial_popup_open = false;
                }
                if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
                    self.serial_popup_open = false;
                }
            } else {
                self.serial_popup_open = false;
            }
        }

        if self.diagnostics_open {
            egui::TopBottomPanel::bottom("openterface-preview-status")
            .frame(
                egui::Frame::new()
                    .fill(palette::BG_PANEL_ALT)
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .stroke(egui::Stroke::new(1.0_f32, palette::BORDER)),
            )
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
                    match hdmi {
                        Some(status) if status.hdmi_connected => {
                            preview_theme::pill(
                                ui,
                                palette::SUCCESS,
                                &format!(
                                    "HDMI {}x{} · {:.1} fps",
                                    status.width,
                                    status.height,
                                    status.fps_milli as f32 / 1000.0
                                ),
                            );
                        }
                        Some(_) => {
                            preview_theme::pill(ui, palette::WARNING, "HDMI no signal");
                        }
                        None => {
                            preview_theme::pill(ui, palette::TEXT_FAINT, "HDMI -");
                        }
                    }
                    preview_theme::meta(
                        ui,
                        "chip",
                        chip_label.as_deref().unwrap_or("-"),
                        palette::TEXT_MUTED,
                    );
                    if control_degraded {
                        preview_theme::pill(ui, palette::WARNING, "degraded");
                    }
                    ui.separator();
                    preview_theme::meta(
                        ui,
                        "firmware",
                        firmware.as_deref().unwrap_or("-"),
                        palette::TEXT_MUTED,
                    );
                    ui.separator();
                    preview_theme::pill(
                        ui,
                        if serial_open {
                            palette::SUCCESS
                        } else {
                            palette::TEXT_FAINT
                        },
                        if serial_open {
                            "serial open"
                        } else {
                            "serial closed"
                        },
                    );
                    ui.separator();
                    preview_theme::meta(ui, "video", &video_label, video_status_color);
                    ui.separator();
                    preview_theme::meta(
                        ui,
                        "audio",
                        &audio_label,
                        if audio_started || audio_available {
                            audio_status_color
                        } else {
                            palette::TEXT_MUTED
                        },
                    );
                    ui.separator();
                    preview_theme::meta(
                        ui,
                        "profile",
                        &format!("{profile} · {target_chip}"),
                        palette::TEXT_MUTED,
                    );
                });
                ui.add_space(3.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
                    let frame_text = match (frame_size, frame_format) {
                        (Some([width, height]), Some(format)) => format!(
                            "{width}x{height} {format:?} · seq {last_sequence} · identical {identical_streak}"
                        ),
                        _ => "waiting".to_string(),
                    };
                    preview_theme::meta(ui, "frame", &frame_text, palette::TEXT_MUTED);
                    ui.separator();
                    preview_theme::meta(
                        ui,
                        "frames",
                        &format!(
                            "shown {frames_shown} · delivered {frames_delivered} · dropped {frames_dropped}"
                        ),
                        palette::TEXT_MUTED,
                    );
                    ui.separator();
                    preview_theme::meta(ui, "format", &video_format, palette::TEXT_MUTED);
                    ui.separator();
                    preview_theme::meta(
                        ui,
                        "input",
                        &format!(
                            "{} · sent {}",
                            if input.connected {
                                "connected"
                            } else {
                                "offline"
                            },
                            input.sent_packets
                        ),
                        if input.connected {
                            palette::SUCCESS
                        } else {
                            palette::TEXT_MUTED
                        },
                    );
                    ui.separator();
                    preview_theme::meta(ui, "device", &device_unique_id, palette::TEXT_FAINT);
                    if !selection_reason.is_empty() {
                        ui.separator();
                        preview_theme::meta(
                            ui,
                            "selection",
                            &selection_reason,
                            palette::TEXT_FAINT,
                        );
                    }
                    if let Some(error) = &machine_error {
                        if state == SessionState::Reconnecting
                            || state == SessionState::Disconnected
                        {
                            ui.separator();
                            ui.colored_label(palette::DANGER, error.clone());
                        }
                    }
                });
            });
        }

        let cancel_clicked = self.draw_paste_overlay(ctx);
        if cancel_clicked {
            request_cancel_paste = true;
        }

        if request_toggle_capture {
            // The click that enabled capture belongs to the toolbar; do not
            // forward it (or any motion from this frame) to the target.
            self.audio_popup_open = false;
            self.session
                .backend_mut()
                .input_mut()
                .suppress_next_pointer_frame();
            let _ = self.session.backend_mut().input_mut().set_capture(true);
        }
        if request_toggle_relative {
            self.session
                .backend_mut()
                .input_mut()
                .suppress_next_pointer_frame();
            let _ = self.session.backend_mut().input_mut().toggle_relative();
        }
        if request_fullscreen {
            self.session
                .backend_mut()
                .input_mut()
                .suppress_next_pointer_frame();
            self.toggle_fullscreen(ctx);
        }
        if request_retry {
            self.retry_session();
        }
        if let Some(device_id) = requested_device {
            self.switch_device(&device_id);
        }
        if let Some(baudrate) = requested_baudrate {
            self.session
                .backend_mut()
                .input_mut()
                .suppress_next_pointer_frame();
            match self.session.backend_mut().set_serial_baudrate(baudrate) {
                Ok(actual) => {
                    self.serial_baud_error = None;
                    self.settings.ch9329_baudrate = Some(actual);
                    if let Err(error) = self.settings.save() {
                        self.log
                            .line(&format!("settings save failed error={error}"));
                    }
                    self.log.line(&format!(
                        "serial baudrate changed chip=CH9329 baudrate={actual}"
                    ));
                }
                Err(error) => {
                    self.serial_baud_error = Some(error.clone());
                    self.log.line(&format!(
                        "serial baudrate change failed target={baudrate} error={error}"
                    ));
                }
            }
        }
        if request_paste {
            self.paste_error = None;
            match read_clipboard_text() {
                Ok(text) => {
                    self.session
                        .backend_mut()
                        .input_mut()
                        .suppress_next_pointer_frame();
                    let now = Instant::now();
                    match self
                        .session
                        .backend_mut()
                        .input_mut()
                        .start_paste(&text, now)
                    {
                        Ok(()) => {
                            let progress = self.session.backend().input().paste_progress();
                            let (total, skipped) = progress
                                .map(|progress| (progress.total_chars, progress.skipped_chars))
                                .unwrap_or((0, 0));
                            self.paste_notice = None;
                            self.log
                                .line(&format!("paste started total={total} skipped={skipped}"));
                        }
                        Err(error) => {
                            self.paste_error = Some(error.clone());
                            self.log.line(&format!("paste failed error={error}"));
                        }
                    }
                }
                Err(error) => {
                    self.paste_error = Some(error.clone());
                    self.log
                        .line(&format!("paste clipboard read failed error={error}"));
                }
            }
        }
        if request_cancel_paste {
            self.session
                .backend_mut()
                .input_mut()
                .suppress_next_pointer_frame();
            if self.session.backend_mut().input_mut().cancel_paste() {
                self.paste_notice = Some((
                    "Paste stopped".to_string(),
                    Instant::now() + Duration::from_millis(1500),
                ));
                self.log.line("paste cancelled by user");
            }
        }
        if let Some(mode) = requested_usb_mode {
            self.apply_usb_mode(mode);
        }
        if volume != self.audio_volume_percent {
            self.audio_volume_percent = volume;
            self.session.backend_mut().set_audio_volume_percent(volume);
        }
        if muted != self.audio_muted {
            self.audio_muted = muted;
            self.session.backend_mut().set_audio_muted(muted);
            if user_toggled_mute {
                self.session.backend_mut().cancel_audio_auto_unmute();
            }
        }
    }

    fn draw_paste_overlay(&mut self, ctx: &egui::Context) -> bool {
        let progress = self.session.backend().input().paste_progress();
        if let Some((_, until)) = &self.paste_notice {
            if Instant::now() >= *until {
                self.paste_notice = None;
            }
        }
        let notice = self.paste_notice.as_ref().map(|(text, _)| text.clone());
        self.paste_overlay_rect = None;
        let mut cancel_clicked = false;
        let top_offset = if self.fullscreen && self.fullscreen_toolbar.visible {
            self.fullscreen_toolbar.height + 16.0
        } else if self.fullscreen {
            16.0
        } else {
            64.0
        };

        if let Some(progress) = progress {
            let response = egui::Area::new(egui::Id::new("openterface-paste-overlay"))
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, top_offset))
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(palette::BG_PANEL)
                        .stroke(egui::Stroke::new(1.0_f32, palette::BORDER_STRONG))
                        .corner_radius(10)
                        .inner_margin(egui::Margin::same(12))
                        .show(ui, |ui| {
                            ui.set_width(280.0);
                            ui.label(
                                egui::RichText::new("Pasting to target")
                                    .size(12.5)
                                    .strong()
                                    .color(palette::TEXT),
                            );
                            ui.add_space(4.0);
                            ui.add(
                                egui::ProgressBar::new(progress.ratio())
                                    .desired_width(256.0)
                                    .show_percentage(),
                            );
                            ui.add_space(2.0);
                            let mut detail = format!(
                                "{} / {} characters sent",
                                progress.typed_chars, progress.total_chars
                            );
                            if progress.skipped_chars > 0 {
                                detail.push_str(&format!(
                                    " · {} unsupported skipped",
                                    progress.skipped_chars
                                ));
                            }
                            ui.label(
                                egui::RichText::new(detail)
                                    .size(10.5)
                                    .color(palette::TEXT_MUTED),
                            );
                            if preview_theme::soft_button(ui, "Stop", palette::DANGER, true)
                                .clicked()
                            {
                                cancel_clicked = true;
                            }
                        });
                });
            self.paste_overlay_rect = Some(response.response.rect);
        } else if let Some(text) = notice {
            egui::Area::new(egui::Id::new("openterface-paste-notice"))
                .order(egui::Order::Foreground)
                .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, top_offset))
                .interactable(false)
                .show(ctx, |ui| {
                    egui::Frame::new()
                        .fill(palette::BG_PANEL)
                        .stroke(egui::Stroke::new(1.0_f32, palette::BORDER_STRONG))
                        .corner_radius(16)
                        .inner_margin(egui::Margin::symmetric(14, 8))
                        .show(ui, |ui| {
                            ui.label(egui::RichText::new(text).size(11.5).color(palette::TEXT));
                        });
                });
        }
        cancel_clicked
    }

    fn draw_video(&mut self, ctx: &egui::Context) {
        let banner_lines = self.error_banner_lines();
        let capturing = self.session.backend().input().snapshot().capture.active;
        let state = self.session.state();
        let attempts = self.session.machine().reconnect_attempts();
        let max_attempts = self.session.config().max_reconnect_attempts;
        let mut overlay_retry = false;
        let no_device = !self.session.backend().has_current_device();
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(palette::BG_DEEP))
            .show(ctx, |ui| {
                let available = ui.available_size();
                let (rect, _response) = ui.allocate_exact_size(available, egui::Sense::hover());
                let show_video =
                    !no_device && self.texture.is_some() && self.frame_size.is_some();
                self.video_geometry = if show_video {
                    self.frame_size.map(|[width, height]| {
                        VideoGeometry::new(
                            [rect.min.x, rect.min.y],
                            [rect.width(), rect.height()],
                            [width as u32, height as u32],
                        )
                    })
                } else {
                    None
                };
                let painter = ui.painter_at(rect);
                painter.rect_filled(rect, 0.0, palette::BG_DEEP);

                let mut placeholder_rect: Option<egui::Rect> = None;
                if show_video {
                    let texture = self.texture.as_ref();
                    if let (Some(texture), Some([width, height])) = (texture, self.frame_size) {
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
                } else {
                    if no_device {
                        if let Some(texture) = &self.no_device_texture {
                            let size = texture.size();
                            if let Some(layout) = letterbox(
                                size[0] as u32,
                                size[1] as u32,
                                rect.width(),
                                rect.height(),
                            ) {
                                let target = egui::Rect::from_min_size(
                                    rect.min + egui::vec2(layout.x, layout.y),
                                    egui::vec2(layout.width, layout.height),
                                );
                                let uv = egui::Rect::from_min_max(
                                    egui::pos2(0.0, 0.0),
                                    egui::pos2(1.0, 1.0),
                                );
                                painter.image(
                                    texture.id(),
                                    target,
                                    uv,
                                    egui::Color32::WHITE,
                                );
                                placeholder_rect = Some(target);
                            }
                        }
                    }
                    if placeholder_rect.is_none() {
                        // macOS-style centered overlay: icon + headline + subtitle
                        // drawn directly on the canvas (no card).
                        let (title, subtitle, icon, icon_color): (
                            &str,
                            String,
                            IconKind,
                            egui::Color32,
                        ) = match state {
                            SessionState::Ready => (
                                "Waiting for video frames",
                                "The device is connected; the preview starts as soon as the first frame arrives.".to_string(),
                                IconKind::Display,
                                palette::TEXT_MUTED,
                            ),
                            SessionState::Discovering => (
                                "Looking for an Openterface device",
                                "Connect a KVM device to this computer to begin.".to_string(),
                                IconKind::Display,
                                palette::TEXT_MUTED,
                            ),
                            SessionState::Reconnecting => {
                                let detail = if attempts > 0 {
                                    format!(
                                        "The session resumes automatically once the device is back. (attempt {attempts}/{max_attempts})"
                                    )
                                } else {
                                    "The session resumes automatically once the device is back."
                                        .to_string()
                                };
                                (
                                    "Device reconnecting",
                                    detail,
                                    IconKind::DisplayWarning,
                                    palette::WARNING,
                                )
                            }
                            SessionState::Disconnected => (
                                "Device Disconnected",
                                "Reconnect your Openterface KVM device".to_string(),
                                IconKind::DisplayWarning,
                                palette::TEXT,
                            ),
                            _ => (
                                "Opening device",
                                "Preparing capture and control channels.".to_string(),
                                IconKind::Display,
                                palette::TEXT_MUTED,
                            ),
                        };
                        let icon_rect = egui::Rect::from_center_size(
                            rect.center() - egui::vec2(0.0, 62.0),
                            egui::vec2(48.0, 48.0),
                        );
                        preview_theme::paint_icon(&painter, icon_rect, icon, icon_color);
                        painter.text(
                            rect.center() - egui::vec2(0.0, 8.0),
                            egui::Align2::CENTER_CENTER,
                            title,
                            egui::FontId::proportional(16.0),
                            palette::TEXT,
                        );
                        let wrap_width = (rect.width() - 96.0).max(200.0);
                        let galley = painter.layout(
                            subtitle,
                            egui::FontId::proportional(12.0),
                            palette::TEXT_MUTED,
                            wrap_width,
                        );
                        let subtitle_pos = egui::pos2(
                            rect.center().x - galley.size().x / 2.0,
                            rect.center().y + 8.0,
                        );
                        painter.galley(subtitle_pos, galley, palette::TEXT_MUTED);
                    }
                    if state == SessionState::Disconnected {
                        let button_size = egui::vec2(92.0, 28.0);
                        let center = match placeholder_rect {
                            Some(image_rect) => image_rect.center()
                                + egui::vec2(0.0, image_rect.height() * 0.30),
                            None => rect.center() + egui::vec2(0.0, 58.0),
                        };
                        let button_rect =
                            egui::Rect::from_center_size(center, button_size);
                        let button = ui.put(
                            button_rect,
                            egui::Button::new(
                                egui::RichText::new("Retry")
                                    .size(12.5)
                                    .strong()
                                    .color(palette::ON_ACCENT),
                            )
                            .fill(palette::ACCENT)
                            .stroke(egui::Stroke::NONE)
                            .corner_radius(6)
                            .min_size(button_size),
                        );
                        if button.clicked() {
                            overlay_retry = true;
                        }
                    }
                }

                if !banner_lines.is_empty() {
                    let wrap_width = (rect.width() - 76.0).max(160.0);
                    let font = egui::FontId::proportional(12.5);
                    let text_color = egui::Color32::from_rgb(255, 228, 228);
                    let mut galleys = Vec::new();
                    let mut content_height = 0.0f32;
                    for line in &banner_lines {
                        let galley = ctx.fonts(|fonts| {
                            fonts.layout(
                                line.clone(),
                                font.clone(),
                                text_color,
                                wrap_width,
                            )
                        });
                        content_height += galley.size().y + 4.0;
                        galleys.push(galley);
                    }
                    let banner_height = content_height + 16.0;
                    let banner_top = if self.fullscreen && self.fullscreen_toolbar.visible {
                        self.fullscreen_toolbar.height + 10.0
                    } else {
                        18.0
                    };
                    let banner = egui::Rect::from_min_size(
                        rect.min + egui::vec2(18.0, banner_top),
                        egui::vec2((rect.width() - 36.0).max(160.0), banner_height),
                    );
                    painter.rect_filled(
                        banner,
                        10.0,
                        egui::Color32::from_rgba_unmultiplied(54, 20, 22, 244),
                    );
                    painter.rect_stroke(
                        banner,
                        10.0,
                        egui::Stroke::new(1.0_f32, preview_theme::tint(palette::DANGER, 110)),
                        egui::StrokeKind::Inside,
                    );
                    let accent = egui::Rect::from_min_size(
                        egui::pos2(banner.min.x + 9.0, banner.min.y + 10.0),
                        egui::vec2(3.0, (banner_height - 20.0).max(6.0)),
                    );
                    painter.rect_filled(accent, 1.5, palette::DANGER);
                    let mut y = banner.min.y + 8.0;
                    for galley in galleys {
                        let height = galley.size().y;
                        painter.galley(
                            egui::pos2(banner.min.x + 24.0, y),
                            galley,
                            text_color,
                        );
                        y += height + 4.0;
                    }
                }

                if capturing {
                    let text = "Pointer captured · press F9 or Esc to release";
                    let font = egui::FontId::proportional(11.5);
                    let galley = painter.layout_no_wrap(text.to_owned(), font, palette::TEXT);
                    let dot = 7.0;
                    let gap = 7.0;
                    let pad_x = 12.0;
                    let width = pad_x * 2.0 + dot + gap + galley.size().x;
                    let height = 28.0;
                    let center = egui::pos2(rect.center().x, rect.max.y - 24.0);
                    let pill_rect =
                        egui::Rect::from_center_size(center, egui::vec2(width, height));
                    painter.rect_filled(
                        pill_rect,
                        height / 2.0,
                        egui::Color32::from_rgba_unmultiplied(28, 28, 32, 240),
                    );
                    painter.rect_stroke(
                        pill_rect,
                        height / 2.0,
                        egui::Stroke::new(1.0_f32, preview_theme::tint(palette::ACCENT, 160)),
                        egui::StrokeKind::Inside,
                    );
                    painter.circle_filled(
                        egui::pos2(pill_rect.min.x + pad_x + dot / 2.0, center.y),
                        dot / 2.0,
                        palette::ACCENT,
                    );
                    painter.galley(
                        egui::pos2(
                            pill_rect.min.x + pad_x + dot + gap,
                            center.y - galley.size().y / 2.0,
                        ),
                        galley,
                        palette::TEXT,
                    );
                }
            });
        if overlay_retry {
            self.retry_session();
        }
    }
}

impl eframe::App for PreviewApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.ui_updates += 1;

        // Closing the window while pointer capture is active must restore the
        // OS cursor association/visibility and release held keys before the
        // window disappears (macOS keeps `CGAssociateMouseAndMouseCursorPosition(false)`
        // even after the process exits). Viewport commands queued here are
        // still processed by eframe in this closing frame.
        if ctx.input(|input| input.viewport().close_requested()) && !self.closing_cleanup_done {
            self.closing_cleanup_done = true;
            if self.session.backend().input().capture_state().active {
                self.session.backend_mut().input_mut().release_input();
                self.session.backend_mut().input_mut().sync_viewport(ctx);
            }
        }

        let was_fullscreen = self.fullscreen;
        let toggle_requested = ctx
            .input(|input| input.key_pressed(egui::Key::F10) || input.key_pressed(egui::Key::F11));
        if toggle_requested {
            self.toggle_fullscreen(ctx);
        }
        if self.session.backend().input().paste_progress().is_some()
            && ctx.input(|input| input.key_pressed(egui::Key::Escape))
            && self.session.backend_mut().input_mut().cancel_paste()
        {
            self.paste_notice = Some((
                "Paste stopped".to_string(),
                Instant::now() + Duration::from_millis(1500),
            ));
            self.log.line("paste cancelled by user");
        }
        if self.fullscreen && ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.toggle_fullscreen(ctx);
        }

        // 1. Drain the latest discovery snapshot and drive the session.
        let mut got_snapshot = false;
        while let Ok(raw) = self.poller.receiver.try_recv() {
            self.latest_snapshot = Some(raw);
            got_snapshot = true;
        }
        if got_snapshot {
            if let Some(raw) = self.latest_snapshot.clone() {
                self.session.backend_mut().update_discovery(&raw);
                let presence = self.session.backend().presence();
                let flags = (
                    presence.has(Subsystem::Hid),
                    presence.has(Subsystem::Serial),
                    presence.has(Subsystem::Camera),
                    presence.has(Subsystem::Audio),
                );
                if self.last_presence != Some(flags) {
                    self.last_presence = Some(flags);
                    self.log.line(&format!(
                        "hotplug hid={} serial={} camera={} audio={} devices={}",
                        flags.0,
                        flags.1,
                        flags.2,
                        flags.3,
                        self.session.backend().devices().len()
                    ));
                }
                let device_count = self.session.backend().devices().len();
                if device_count != self.last_device_count {
                    self.last_device_count = device_count;
                    self.log.line(&format!(
                        "discovery devices={} target={} device={}",
                        device_count,
                        self.session.backend().target_device_id().unwrap_or("-"),
                        self.session.backend().device_unique_id()
                    ));
                }
                self.session.poll(Instant::now(), presence);
            }
        }
        let now = Instant::now();
        // Re-observe a pending snapshot so the debounce window commits even
        // between 1 s enumeration polls.
        if let Some(pending) = self.session.pending_presence() {
            self.session.poll(now, pending);
        }
        self.session.tick(now);

        // 2. Log state transitions and adapt UI-side session state.
        let state = self.session.state();
        if state != self.last_state {
            let machine = self.session.machine();
            self.log.line(&format!(
                "session transition {} -> {} attempts={} error_class={} error={} serial_open={} video_started={} audio_started={}",
                self.last_state.label(),
                state.label(),
                machine.reconnect_attempts(),
                self.session
                    .last_error_class()
                    .map(|class| class.label())
                    .unwrap_or("-"),
                machine.last_error().unwrap_or("-"),
                self.session.serial_open(),
                self.session.video_started(),
                self.session.audio_started(),
            ));
            self.last_state = state;
            if state == SessionState::Ready {
                self.usb_mode_polled = false;
                self.last_status_poll_at = Instant::now()
                    .checked_sub(STATUS_INTERVAL)
                    .unwrap_or_else(Instant::now);
            } else {
                self.usb_mode_polled = false;
            }
        }

        // 3. Periodic HID status poll (HDMI/resolution) and USB role query.
        if state == SessionState::Ready && self.session.control_open() {
            if now.duration_since(self.last_status_poll_at) >= STATUS_INTERVAL {
                self.last_status_poll_at = now;
                let _ = self.session.backend_mut().poll_hdmi_status();
            }
            if !self.usb_mode_polled {
                self.usb_mode_polled = true;
                let _ = self.session.backend_mut().query_usb_mode();
            }
        }

        // 4. Fatal capture pipeline errors rebuild the video subsystem while
        //    the rest of the session stays up.
        let video_failed = self
            .session
            .backend()
            .pipeline()
            .is_some_and(|pipeline| matches!(pipeline.status(), PipelineStatus::Failed(_)));
        if video_failed && state == SessionState::Ready {
            let message = self
                .session
                .backend()
                .pipeline()
                .and_then(|pipeline| pipeline.last_error())
                .unwrap_or_else(|| "capture pipeline failed".to_string());
            self.log.line(&format!(
                "video pipeline failed ({message}); restarting video"
            ));
            self.session.restart_video();
        }

        // 5. Audio first-connect fade-in and manual volume/mute state.
        let now = Instant::now();
        self.session.backend_mut().schedule_audio_fade_in(now);
        if self.session.backend_mut().take_due_audio_unmute(now) {
            self.audio_muted = false;
        }

        let paste_before = self.session.backend().input().paste_progress();
        self.session.backend_mut().input_mut().pump_paste(now);
        if let Some(progress) = paste_before {
            if self.session.backend().input().paste_progress().is_none() {
                let notice = if progress.skipped_chars > 0 {
                    format!(
                        "Pasted {} characters ({} skipped)",
                        progress.total_chars, progress.skipped_chars
                    )
                } else {
                    format!("Pasted {} characters", progress.total_chars)
                };
                self.paste_notice = Some((notice, now + Duration::from_millis(1800)));
                self.log.line(&format!(
                    "paste complete total={} skipped={}",
                    progress.total_chars, progress.skipped_chars
                ));
            }
        }

        self.refresh_stats();
        let capturing_now = self.session.backend().input().snapshot().capture.active;
        let popup_open =
            self.audio_popup_open || self.serial_popup_open || egui::Popup::is_any_open(ctx);
        let became_hidden = self.fullscreen_toolbar.update(
            self.fullscreen,
            capturing_now,
            ctx.input(|input| input.pointer.hover_pos()),
            popup_open,
            now,
        );
        if became_hidden {
            self.audio_popup_open = false;
            self.serial_popup_open = false;
        }
        self.draw_status_bar(ctx);

        // 6. Forward input events before uploading/drawing the next video frame
        //    so the serial packet leaves as early as possible in the UI frame.
        //    `video_geometry` is taken from the previously drawn frame (stable
        //    after the first paint; the video area is unchanged by input).
        let (events, modifiers, focused, pointer) = ctx.input(|input| {
            (
                input.events.clone(),
                input.modifiers,
                input.focused,
                input.pointer.latest_pos(),
            )
        });
        let input_ready = self.session.state() == SessionState::Ready
            && self.session.backend().input().connected();
        if input_ready {
            // The fullscreen toolbar floats above the video, so the full-screen
            // video geometry still covers the bar area. Drop absolute pointer
            // mapping while the pointer is over the overlay/popups so toolbar
            // clicks and hovers never leak to the target.
            let pointer_over_paste = pointer.is_some_and(|pos| {
                self.paste_overlay_rect
                    .is_some_and(|rect| rect.contains(pos))
            });
            let overlay_captures_pointer = pointer_over_paste
                || (self.fullscreen
                    && self.fullscreen_toolbar.visible
                    && ctx.wants_pointer_input());
            let geometry = if overlay_captures_pointer {
                None
            } else {
                self.video_geometry
            };
            self.session.backend_mut().input_mut().handle_frame(
                &events,
                modifiers,
                focused,
                was_fullscreen || self.fullscreen,
                geometry,
                pointer,
            );
        }
        self.session.backend_mut().input_mut().sync_viewport(ctx);

        self.consume_latest_frame(ctx);
        self.log_tick();
        self.draw_video(ctx);
        if input_ready {
            // Toolbar widgets must not keep egui keyboard focus: Space/Enter
            // (or arrow keys on a focused slider) would otherwise re-activate
            // the last clicked control while those keys are forwarded to the
            // target.
            if let Some(focused_id) = ctx.memory(|memory| memory.focused()) {
                ctx.memory_mut(|memory| memory.surrender_focus(focused_id));
            }
        }

        ctx.request_repaint_after(REPAINT_INTERVAL);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.session.shutdown();
        let state = self.session.state();
        let input_summary = self.session.backend().input().summary();
        self.log.line(&format!(
            "exit t={:.1}s session={} shown={} ui_updates={} identical_total={} last_sequence={} audio_volume={} audio_muted={} input {}",
            self.started.elapsed().as_secs_f32(),
            state.label(),
            self.frames_shown,
            self.ui_updates,
            self.identical_frames_total,
            self.last_sequence,
            self.audio_volume_percent,
            self.audio_muted,
            input_summary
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
    fn no_device_placeholder_decodes_to_expected_dimensions() {
        const PNG: &[u8] = include_bytes!("../assets/NoDevice.png");
        let decoded = image::load_from_memory(PNG)
            .expect("NoDevice.png decodes")
            .into_rgba8();
        assert_eq!((decoded.width(), decoded.height()), (1600, 1000));
    }

    #[test]
    fn expanders_convert_bgra_and_rgb24_to_rgba() {
        let mut scratch = Vec::new();
        let bgra = Frame::new(1, 1, 1, FrameFormat::Bgra8, vec![30, 20, 10, 255]);
        expand_bgra(&bgra, &mut scratch);
        assert_eq!(scratch, vec![10, 20, 30, 255]);

        expand_rgb24(&[1, 2, 3, 4, 5, 6], &mut scratch);
        assert_eq!(scratch, vec![1, 2, 3, 255, 4, 5, 6, 255]);
    }

    fn at(base: Instant, millis: u64) -> Instant {
        base + Duration::from_millis(millis)
    }

    #[test]
    fn fullscreen_toolbar_requires_sustained_top_hover_to_reveal() {
        let mut state = FullscreenToolbarState::default();
        let t0 = Instant::now();
        state.reset(true);
        assert!(!state.visible);

        // Resting away from the top strip never reveals the toolbar.
        for millis in [0, 500, 1000] {
            assert!(!state.update(
                true,
                false,
                Some(egui::pos2(100.0, 200.0)),
                false,
                at(t0, millis)
            ));
        }
        assert!(!state.visible);

        // A brief hover followed by leaving resets the timer.
        state.update(
            true,
            false,
            Some(egui::pos2(100.0, 4.0)),
            false,
            at(t0, 1100),
        );
        state.update(
            true,
            false,
            Some(egui::pos2(100.0, 4.0)),
            false,
            at(t0, 1550),
        );
        assert!(!state.visible);
        state.update(
            true,
            false,
            Some(egui::pos2(100.0, 200.0)),
            false,
            at(t0, 1551),
        );
        state.update(
            true,
            false,
            Some(egui::pos2(100.0, 4.0)),
            false,
            at(t0, 1600),
        );
        state.update(
            true,
            false,
            Some(egui::pos2(100.0, 4.0)),
            false,
            at(t0, 2099),
        );
        assert!(!state.visible);
        state.update(
            true,
            false,
            Some(egui::pos2(100.0, 4.0)),
            false,
            at(t0, 2100),
        );
        assert!(state.visible);
    }

    #[test]
    fn fullscreen_toolbar_hides_after_pointer_leaves_and_respects_pins() {
        let mut state = FullscreenToolbarState::default();
        let t0 = Instant::now();
        state.reset(true);
        state.set_height(52.0);
        state.update(true, false, Some(egui::pos2(10.0, 4.0)), false, at(t0, 0));
        state.update(true, false, Some(egui::pos2(10.0, 4.0)), false, at(t0, 500));
        assert!(state.visible);

        // Pointer inside the toolbar keeps it visible.
        assert!(!state.update(
            true,
            false,
            Some(egui::pos2(10.0, 40.0)),
            false,
            at(t0, 1000)
        ));
        assert!(state.visible);

        // Leaving schedules a delayed hide, not an instant one.
        assert!(!state.update(
            true,
            false,
            Some(egui::pos2(10.0, 200.0)),
            false,
            at(t0, 1100)
        ));
        assert!(!state.update(
            true,
            false,
            Some(egui::pos2(10.0, 200.0)),
            false,
            at(t0, 1799)
        ));
        assert!(state.visible);

        // Re-entering cancels the pending hide.
        assert!(!state.update(
            true,
            false,
            Some(egui::pos2(10.0, 30.0)),
            false,
            at(t0, 1800)
        ));

        // An open popup (keep_visible) pins the toolbar.
        assert!(!state.update(
            true,
            false,
            Some(egui::pos2(10.0, 200.0)),
            true,
            at(t0, 3000)
        ));
        assert!(state.visible);

        // Unpinned leave hides after the delay and reports the transition once.
        assert!(!state.update(
            true,
            false,
            Some(egui::pos2(10.0, 200.0)),
            false,
            at(t0, 3000)
        ));
        assert!(state.update(
            true,
            false,
            Some(egui::pos2(10.0, 200.0)),
            false,
            at(t0, 3700)
        ));
        assert!(!state.visible);
        assert!(!state.update(
            true,
            false,
            Some(egui::pos2(10.0, 200.0)),
            false,
            at(t0, 5000)
        ));
        assert!(!state.visible);
    }

    #[test]
    fn fullscreen_toolbar_hides_immediately_on_capture_and_resets_on_exit() {
        let mut state = FullscreenToolbarState::default();
        let t0 = Instant::now();
        state.reset(true);
        state.set_height(52.0);
        state.update(true, false, Some(egui::pos2(0.0, 0.0)), false, at(t0, 0));
        state.update(true, false, Some(egui::pos2(0.0, 0.0)), false, at(t0, 500));
        assert!(state.visible);

        // Pointer capture hides the toolbar immediately and blocks reveal.
        assert!(state.update(true, true, Some(egui::pos2(0.0, 0.0)), false, at(t0, 600)));
        assert!(!state.visible);
        assert!(!state.update(true, true, Some(egui::pos2(0.0, 0.0)), false, at(t0, 2000)));
        assert!(!state.visible);

        // Leaving fullscreen forces it visible again.
        assert!(!state.update(false, false, None, false, at(t0, 2001)));
        assert!(state.visible);

        // Pointer leaving the window counts as leaving the toolbar.
        state.reset(true);
        state.update(true, false, Some(egui::pos2(0.0, 0.0)), false, at(t0, 2002));
        state.update(true, false, Some(egui::pos2(0.0, 0.0)), false, at(t0, 2502));
        assert!(state.visible);
        assert!(!state.update(true, false, None, false, at(t0, 2502)));
        assert!(state.update(true, false, None, false, at(t0, 3202)));
        assert!(!state.visible);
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
