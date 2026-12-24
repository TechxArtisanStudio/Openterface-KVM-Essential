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
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui;
use openterface_kvm_essential_audio::{LoopbackStats, LoopbackStatus};
use openterface_kvm_essential_core::{UsbMode, VideoInputStatus};
use openterface_kvm_essential_input::{LayoutCatalog, DEFAULT_LAYOUT_ID};
use openterface_kvm_essential_kvm::serial::{CH9329_BAUDRATE_HIGH, CH9329_BAUDRATE_LOW};
use openterface_kvm_essential_kvm::{ErrorClass, SessionConfig, SessionOrchestrator, SessionState};
use openterface_kvm_essential_platform::Generation;
use openterface_kvm_essential_video::{
    encode_snapshot_with_age, frame_to_rgba_into, letterbox, Frame, FrameFormat, PipelineStatus,
    SnapshotRequest, VideoFormat,
};

use crate::clipboard::read_clipboard_text;
use crate::firmware::ui::{FirmwareDeviceInfo, FirmwareUi};
use crate::i18n::{resolve_language, Catalog, Language, LanguagePreference};
use crate::kvm_host::{DiscoveryUpdate, KvmHost};
use crate::preview_fonts;
use crate::preview_input::VideoGeometry;
use crate::preview_session::{spawn_discovery_poll, DiscoveryPoller, PreviewBackend};
use crate::preview_settings::PreviewSettings;
use crate::preview_theme::{self, palette, IconKind};
use crate::video::PreviewSource;

/// Display label for the screenshot shortcut (`⌘⇧S` on macOS, Ctrl+Shift+S elsewhere).
#[cfg(target_os = "macos")]
const SCREENSHOT_SHORTCUT_LABEL: &str = "⌘⇧S";
/// Display label for the screenshot shortcut (`⌘⇧S` on macOS, Ctrl+Shift+S elsewhere).
#[cfg(not(target_os = "macos"))]
const SCREENSHOT_SHORTCUT_LABEL: &str = "Ctrl+Shift+S";
const SCREENSHOT_NOTICE_DURATION: Duration = Duration::from_millis(2200);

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

/// Localized display text for a session state (the crate `label()` stays English).
fn session_state_text(catalog: &Catalog, state: SessionState) -> &str {
    catalog.t(match state {
        SessionState::Discovering => "state.session.discovering",
        SessionState::Opening => "state.session.opening",
        SessionState::Initializing => "state.session.initializing",
        SessionState::Ready => "state.session.ready",
        SessionState::Reconnecting => "state.session.reconnecting",
        SessionState::Disconnected => "state.session.disconnected",
    })
}

/// Localized display text for an error class classification.
fn error_class_text(catalog: &Catalog, class: ErrorClass) -> &str {
    catalog.t(match class {
        ErrorClass::Transient => "state.error.transient",
        ErrorClass::Unplugged => "state.error.unplugged",
        ErrorClass::Permission => "state.error.permission",
        ErrorClass::Unsupported => "state.error.unsupported",
    })
}

/// Localized display text for a capture pipeline status.
fn pipeline_status_text<'a>(catalog: &'a Catalog, status: &PipelineStatus) -> &'a str {
    catalog.t(match status {
        PipelineStatus::Starting => "state.pipeline.starting",
        PipelineStatus::Streaming => "state.pipeline.streaming",
        PipelineStatus::Disconnected => "state.pipeline.disconnected",
        PipelineStatus::NoSignal => "state.pipeline.no_signal",
        PipelineStatus::Failed(_) => "state.pipeline.failed",
        PipelineStatus::Stopped => "state.pipeline.stopped",
    })
}

/// Localized display text for an audio loopback status.
fn loopback_status_text<'a>(catalog: &'a Catalog, status: &LoopbackStatus) -> &'a str {
    catalog.t(match status {
        LoopbackStatus::Starting => "state.loopback.starting",
        LoopbackStatus::Streaming => "state.loopback.streaming",
        LoopbackStatus::Reconnecting => "state.loopback.reconnecting",
        LoopbackStatus::Stopped => "state.loopback.stopped",
        LoopbackStatus::Failed(_) => "state.loopback.failed",
    })
}

/// Localize the outer template of known user-facing error strings coming from
/// the input/session/clipboard modules while keeping the underlying English
/// detail as `{error}` / `{detail}`.
fn localize_error(catalog: &Catalog, error: &str) -> String {
    let exact = match error {
        "serial session is not open" => Some("error.serial_not_open"),
        "control session is not open" => Some("error.control_not_open"),
        "clipboard is empty" => Some("error.clipboard_empty"),
        "clipboard text is empty" => Some("error.clipboard_text_empty"),
        "baudrate selection is only supported on CH9329" => Some("error.baudrate_ch9329_only"),
        "serial reset is only supported on CH9329" => Some("error.serial_reset_ch9329_only"),
        "no matched Openterface serial device" => Some("error.no_serial_device"),
        "no serial port device found" => Some("error.no_serial_port"),
        "matched device has no serial node" => Some("error.no_serial_node"),
        "no matched Openterface control device" => Some("error.no_control_device"),
        "clipboard lock poisoned" => Some("error.clipboard_lock"),
        "clipboard has no text" => Some("error.clipboard_no_text"),
        "lock clipboard memory failed" => Some("error.clipboard_lock_memory"),
        _ => None,
    };
    if let Some(key) = exact {
        return catalog.t(key).to_string();
    }
    if let Some(rest) = error.strip_prefix("clipboard has no typeable ASCII characters (") {
        if let Some(skipped) = rest.strip_suffix(" skipped)") {
            return catalog.tf("error.clipboard_no_ascii", &[("skipped", skipped)]);
        }
    }
    if let Some(baudrate) = error.strip_prefix("unsupported CH9329 baudrate ") {
        return catalog.tf("error.unsupported_baudrate", &[("baudrate", baudrate)]);
    }
    if let Some(detail) = error.strip_prefix("input send failed: ") {
        return catalog.tf("error.send_failed", &[("error", detail)]);
    }
    if let Some(detail) = error.strip_prefix("control init failed: ") {
        return catalog.tf("error.control_init", &[("error", detail)]);
    }
    // Check the more specific "open clipboard: ..." before the generic
    // "open <port>: ..." template.
    if let Some(detail) = error.strip_prefix("open clipboard: ") {
        return catalog.tf("error.clipboard_open", &[("error", detail)]);
    }
    if let Some(rest) = error.strip_prefix("open ") {
        if let Some((port, detail)) = rest.split_once(": ") {
            return catalog.tf("error.open_serial", &[("port", port), ("error", detail)]);
        }
    }
    if let Some(rest) = error.strip_prefix("device ") {
        if let Some(device) = rest.strip_suffix(" is no longer present") {
            return catalog.tf("error.device_not_present", &[("device", device)]);
        }
        if let Some(device) = rest.strip_suffix(" has no video capture device") {
            return catalog.tf("error.device_no_video", &[("device", device)]);
        }
    }
    if let Some(detail) = error.strip_prefix("get clipboard data: ") {
        return catalog.tf("error.clipboard_get_data", &[("error", detail)]);
    }
    if let Some(detail) = error.strip_prefix("pbpaste failed to start: ") {
        return catalog.tf("error.pbpaste_start", &[("error", detail)]);
    }
    if let Some(rest) = error.strip_prefix("pbpaste failed (") {
        if let Some(detail) = rest.strip_suffix(')') {
            return catalog.tf("error.pbpaste_failed", &[("error", detail)]);
        }
    }
    error.to_string()
}

/// Localized display text for a device generation (model names stay brand-like,
/// `unknown` is translated).
fn generation_text(catalog: &Catalog, generation: Generation) -> &str {
    catalog.t(match generation {
        Generation::MiniKvm => "state.generation.mini_kvm",
        Generation::KvmGoGen3 => "state.generation.kvm_go_gen3",
        Generation::V3 => "state.generation.v3",
        Generation::Unknown => "state.generation.unknown",
    })
}

/// Localize the fallback warning pill shown when relative pointer capture is
/// unavailable on this platform.
fn pointer_policy_text(catalog: &Catalog, reason: &str) -> String {
    let key = match reason {
        "macOS supports CursorGrabMode::Locked" => "input.policy.macos_locked",
        "Windows supports CursorGrabMode::Locked" => "input.policy.windows_locked",
        "X11 uses CursorGrabMode::Confined (winit 0.30 rejects Locked)" => {
            "input.policy.x11_confined"
        }
        "Wayland pointer lock is unavailable; using absolute mode" => {
            "input.policy.wayland_unavailable"
        }
        "relative pointer capture is unsupported on this platform" => "input.policy.unsupported",
        _ => return reason.to_string(),
    };
    catalog.t(key).to_string()
}

/// Resolve the target keyboard layout at startup.
///
/// Priority: explicit CLI id > saved preference > built-in default. Unknown
/// ids are skipped (settings are sanitized on load and the CLI validates
/// before the window opens), so a stale setting never leaves the session
/// without a layout.
fn resolve_keyboard_layout(
    cli: Option<&str>,
    saved: Option<&str>,
    catalog: &LayoutCatalog,
) -> (String, &'static str) {
    for (candidate, source) in [(cli, "cli"), (saved, "settings")] {
        if let Some(id) = candidate.map(str::trim).filter(|id| !id.is_empty()) {
            if catalog.contains(id) {
                return (id.to_string(), source);
            }
        }
    }
    let default = if catalog.contains(DEFAULT_LAYOUT_ID) {
        DEFAULT_LAYOUT_ID
    } else {
        catalog.default_layout().id.as_str()
    };
    (default.to_string(), "default")
}

pub fn run(
    prepared: PreviewSource,
    log_path: Option<&Path>,
    language: Option<LanguagePreference>,
    keyboard_layout: Option<String>,
) -> Result<(), String> {
    let log_path: Option<PathBuf> = log_path.map(Path::to_path_buf);
    let title = format!("Openterface KVM Essential - {}", env!("CARGO_PKG_VERSION"));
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
        Box::new(move |cc| {
            Ok(Box::new(PreviewApp::new(
                cc,
                prepared,
                log_path.as_deref(),
                language,
                keyboard_layout,
            )))
        }),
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

/// Inputs needed to construct a [`PreviewApp`]. Production fills this from
/// `eframe` + persisted settings; screenshot tests inject deterministic
/// settings, a detached poller and no user layout directory.
struct PreviewStartup<'a> {
    prepared: PreviewSource,
    log_path: Option<&'a Path>,
    language: Option<LanguagePreference>,
    keyboard_layout: Option<String>,
    settings: PreviewSettings,
    system_language: Option<Language>,
    user_layouts_dir: Option<&'a Path>,
    poller: Option<DiscoveryPoller>,
    /// When false, runtime preference changes are kept in memory only
    /// (headless tests must never touch the user's settings file).
    persist_settings: bool,
}

/// Popup anchors recorded from an actual toolbar layout pass so headless
/// screenshot tests can open popovers directly under their toolbar buttons.
#[cfg(test)]
#[derive(Debug, Default, Clone, Copy)]
struct TestToolbarAnchors {
    audio: Option<egui::Pos2>,
    serial: Option<egui::Pos2>,
    language: Option<egui::Pos2>,
    layout: Option<egui::Pos2>,
}

struct PreviewApp {
    host: KvmHost,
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
    last_presence: Option<[bool; 4]>,
    closing_cleanup_done: bool,
    diagnostics_open: bool,
    /// Firmware flashing tool window (WCH control chip and MS video chip
    /// pages) plus the host-session pause state used while an MS device
    /// operation owns the control HID interface.
    firmware_ui: FirmwareUi,
    firmware_host_suspended: bool,
    audio_popup_open: bool,
    audio_popup_anchor: Option<egui::Pos2>,
    serial_popup_open: bool,
    serial_popup_anchor: Option<egui::Pos2>,
    settings: PreviewSettings,
    serial_baud_error: Option<String>,
    serial_reset_error: Option<String>,
    paste_error: Option<String>,
    screenshot_error: Option<String>,
    /// Most recent frame rendered to the preview texture (identity check keeps
    /// the shared slot untouched while avoiding redundant texture uploads).
    last_consumed_frame: Option<Arc<Frame>>,
    notice: Option<(String, Instant)>,
    paste_overlay_rect: Option<egui::Rect>,
    i18n: Catalog,
    system_language: Option<Language>,
    /// `true` when the current language is an explicit choice rather than
    /// following the system locale (controls the language menu highlight).
    language_explicit: bool,
    language_popup_open: bool,
    language_popup_anchor: Option<egui::Pos2>,
    keyboard_layout_popup_open: bool,
    keyboard_layout_popup_anchor: Option<egui::Pos2>,
    /// When false, preference changes stay in memory (headless tests).
    persist_settings: bool,
    #[cfg(test)]
    test_anchors: TestToolbarAnchors,
}

impl PreviewApp {
    fn new(
        cc: &eframe::CreationContext<'_>,
        prepared: PreviewSource,
        log_path: Option<&Path>,
        language: Option<LanguagePreference>,
        keyboard_layout: Option<String>,
    ) -> Self {
        Self::build(
            &cc.egui_ctx,
            PreviewStartup {
                prepared,
                log_path,
                language,
                keyboard_layout,
                settings: PreviewSettings::load(),
                system_language: crate::i18n::system_language(),
                user_layouts_dir: PreviewSettings::keyboards_dir().as_deref(),
                poller: None,
                persist_settings: true,
            },
        )
    }

    fn build(ctx: &egui::Context, startup: PreviewStartup<'_>) -> Self {
        let PreviewStartup {
            prepared,
            log_path,
            language,
            keyboard_layout,
            mut settings,
            system_language,
            user_layouts_dir,
            poller,
            persist_settings,
        } = startup;
        preview_theme::install(ctx);
        let mut log = DiagLog::open(log_path);
        let font_report = preview_fonts::install(ctx);
        log.line(&font_report.log_line());
        // Under `cfg(test)` the headless harness installs mock backends for
        // input tests; registering the real host backends here would replace
        // those process-wide registrations and race with parallel tests.
        #[cfg(not(test))]
        let _ = openterface_kvm_essential_platform::register_host_backends();
        let config = SessionConfig::default();
        let format = prepared.format;
        let device_unique_id = prepared.device_unique_id.clone();
        let selection_reason = prepared.selection_reason.clone();
        if matches!(language, Some(LanguagePreference::Auto)) && settings.ui_language.is_some() {
            // `--language auto` stores the automatic preference explicitly.
            settings.ui_language = None;
            if persist_settings {
                if let Err(error) = settings.save() {
                    log.line(&format!("settings save failed error={error}"));
                }
            }
        }
        let language_explicit = match language {
            Some(LanguagePreference::Auto) => false,
            Some(LanguagePreference::Fixed(_)) => true,
            None => settings.ui_language.is_some(),
        };
        let effective_language =
            resolve_language(language, settings.language_setting(), system_language);
        let i18n = Catalog::new(effective_language);
        let mut backend = PreviewBackend::new(prepared);
        backend.set_ch9329_baudrate_preference(settings.ch9329_baudrate);
        let mut session = SessionOrchestrator::new(config, backend);

        // Load user layouts from `<config>/keyboards/*.json` before resolving
        // the active layout; bad files are logged and skipped.
        if let Some(dir) = user_layouts_dir {
            let report = session.backend_mut().input_mut().load_custom_layouts(dir);
            for warning in &report.warnings {
                log.line(&format!("keyboard layout warning {warning}"));
            }
            for error in &report.errors {
                log.line(&format!(
                    "keyboard layout error path={} error={}",
                    error.path.display(),
                    error.error
                ));
            }
            let loaded_ids = if report.loaded_ids.is_empty() {
                "-".to_string()
            } else {
                report.loaded_ids.join(",")
            };
            log.line(&format!(
                "keyboard layouts dir={} loaded={} errors={} warnings={}",
                dir.display(),
                loaded_ids,
                report.errors.len(),
                report.warnings.len()
            ));
        }
        let (initial_layout, layout_source) = resolve_keyboard_layout(
            keyboard_layout.as_deref(),
            settings.keyboard_layout_setting(),
            session.backend().input().layout_catalog(),
        );
        if let Err(error) = session
            .backend_mut()
            .input_mut()
            .set_keyboard_layout(&initial_layout)
        {
            log.line(&format!(
                "keyboard layout init failed id={initial_layout} error={error}"
            ));
        }
        let active_layout_id = session.backend().input().keyboard_layout_id().to_string();
        log.line(&format!(
            "keyboard layout resolved id={active_layout_id} source={layout_source}"
        ));

        let poller = poller.unwrap_or_else(|| spawn_discovery_poll(config.hotplug_poll_ms));
        let now = Instant::now();
        log.line(&format!("input {}", session.backend().input().summary()));
        log.line(&format!(
            "start version={} device={} selection={} format={} log=enabled session_poll_ms={} debounce_ms={} reconnect_interval_ms={} max_reconnect_attempts={} ui_language={} keyboard_layout={} layout_source={}",
            env!("CARGO_PKG_VERSION"),
            device_unique_id,
            selection_reason,
            format,
            config.hotplug_poll_ms,
            config.debounce_for_current_os(),
            config.reconnect_interval_ms,
            config.max_reconnect_attempts,
            effective_language.code(),
            active_layout_id,
            layout_source,
        ));
        let host = KvmHost::new(session, poller);
        Self {
            host,
            texture: None,
            no_device_texture: load_no_device_texture(ctx),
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
            firmware_ui: FirmwareUi::default(),
            firmware_host_suspended: false,
            audio_popup_open: false,
            audio_popup_anchor: None,
            serial_popup_open: false,
            serial_popup_anchor: None,
            settings,
            serial_baud_error: None,
            serial_reset_error: None,
            paste_error: None,
            screenshot_error: None,
            last_consumed_frame: None,
            notice: None,
            paste_overlay_rect: None,
            i18n,
            system_language,
            language_explicit,
            language_popup_open: false,
            language_popup_anchor: None,
            keyboard_layout_popup_open: false,
            keyboard_layout_popup_anchor: None,
            persist_settings,
            #[cfg(test)]
            test_anchors: TestToolbarAnchors::default(),
        }
    }

    /// Persist preview preferences unless persistence is disabled for a
    /// headless test fixture.
    fn save_settings(&self) -> Result<(), String> {
        if !self.persist_settings {
            return Ok(());
        }
        self.settings.save()
    }

    /// Translate `key` with the current UI language.
    fn t(&self, key: &'static str) -> &str {
        self.i18n.t(key)
    }

    /// Translate `key` and substitute `{name}` placeholders.
    fn tf(&self, key: &'static str, args: &[(&str, &str)]) -> String {
        self.i18n.tf(key, args)
    }

    /// Switch the UI language at runtime and persist the explicit choice.
    fn set_ui_language(&mut self, language: Option<Language>) {
        let effective = match language {
            Some(language) => language,
            None => self.system_language.unwrap_or(Language::En),
        };
        self.i18n = Catalog::new(effective);
        self.language_explicit = language.is_some();
        self.settings.ui_language = language.map(|language| language.code().to_string());
        let save_result = self.save_settings();
        let preference = if language.is_some() {
            "explicit"
        } else {
            "system"
        };
        self.log.line(&format!(
            "ui language changed preference={preference} code={}",
            effective.code()
        ));
        if let Err(error) = save_result {
            self.log
                .line(&format!("settings save failed error={error}"));
        }
    }

    /// Switch the target keyboard layout at runtime, persist the explicit
    /// choice and log it. The router releases held keys/buttons first, and an
    /// in-flight Host Paste is cancelled.
    fn change_keyboard_layout(&mut self, id: &str) {
        let was_pasting = self
            .host
            .session
            .backend()
            .input()
            .paste_progress()
            .is_some();
        self.host
            .session
            .backend_mut()
            .input_mut()
            .suppress_next_pointer_frame();
        match self
            .host
            .session
            .backend_mut()
            .input_mut()
            .set_keyboard_layout(id)
        {
            Ok(packets) => {
                let (actual_id, name) = {
                    let input = self.host.session.backend().input();
                    (
                        input.keyboard_layout_id().to_string(),
                        input.keyboard_layout().name.clone(),
                    )
                };
                self.settings.keyboard_layout = Some(actual_id.clone());
                let save_result = self.save_settings();
                if was_pasting {
                    self.paste_error = None;
                    self.log.line(&format!(
                        "paste cancelled by keyboard layout change id={actual_id}"
                    ));
                }
                self.log.line(&format!(
                    "keyboard layout changed id={actual_id} name={name:?} packets={} source=ui",
                    packets.len()
                ));
                if let Err(error) = save_result {
                    self.log
                        .line(&format!("settings save failed error={error}"));
                }
                let notice = self.tf("layout.switched", &[("name", &name), ("id", &actual_id)]);
                self.notice = Some((notice, Instant::now() + Duration::from_millis(1500)));
            }
            Err(error) => {
                self.log.line(&format!(
                    "keyboard layout change failed id={id} error={error}"
                ));
            }
        }
    }

    fn toggle_fullscreen(&mut self, ctx: &egui::Context) {
        self.fullscreen = !self.fullscreen;
        self.fullscreen_toolbar.reset(self.fullscreen);
        if self.fullscreen {
            self.audio_popup_open = false;
            self.serial_popup_open = false;
            self.language_popup_open = false;
            self.keyboard_layout_popup_open = false;
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.fullscreen));
    }

    fn consume_latest_frame(&mut self, ctx: &egui::Context) {
        // Read the retained shared frame without consuming it, so screenshot
        // and MCP capture readers can share the same frame.
        let frame = match self.host.session.backend().pipeline() {
            Some(pipeline) => pipeline.slot().latest_arc(),
            None => None,
        };
        let Some(frame) = frame else {
            return;
        };
        if self
            .last_consumed_frame
            .as_ref()
            .is_some_and(|last| Arc::ptr_eq(last, &frame))
        {
            return;
        }
        let width = frame.width as usize;
        let height = frame.height as usize;
        if width == 0 || height == 0 {
            return;
        }
        let expected = Frame::expected_len(frame.width, frame.height, frame.format);
        if frame.data.len() != expected {
            return;
        }

        // Rgba8 is used directly; Bgra8/Rgb24 are normalized into the scratch
        // buffer so the texture upload always receives tightly packed RGBA.
        let rgba: &[u8] = match frame.format {
            FrameFormat::Rgba8 => &frame.data,
            FrameFormat::Bgra8 | FrameFormat::Rgb24 => {
                if frame_to_rgba_into(
                    frame.format,
                    &frame.data,
                    frame.width,
                    frame.height,
                    &mut self.rgba_scratch,
                )
                .is_err()
                {
                    return;
                }
                &self.rgba_scratch
            }
        };
        let image = egui::ColorImage::from_rgba_unmultiplied([width, height], rgba);
        let hash = frame_hash(rgba);
        let options = egui::TextureOptions::LINEAR;
        match &mut self.texture {
            Some(texture) => texture.set(image, options),
            None => {
                self.texture =
                    Some(ctx.load_texture("openterface-kvm-essential-video-frame", image, options));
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
        self.last_consumed_frame = Some(frame);
    }

    /// Encode the newest preview frame as PNG and save it under the screenshot
    /// directory, showing a toast on success and an error banner on failure.
    fn capture_screenshot(&mut self) {
        self.screenshot_error = None;
        let latest = self
            .host
            .session
            .backend()
            .pipeline()
            .and_then(|pipeline| pipeline.slot().latest_arc_with_age());
        let Some((frame, age)) = latest else {
            let error = self.t("screenshot.no_frame").to_string();
            self.log.line(&format!("screenshot failed error={error}"));
            self.screenshot_error = Some(error);
            return;
        };
        let request = SnapshotRequest::default();
        let snapshot = match encode_snapshot_with_age(&frame, Some(age), &request) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let error = error.to_string();
                self.log.line(&format!("screenshot failed error={error}"));
                self.screenshot_error = Some(error);
                return;
            }
        };
        let dir = crate::snapshots::resolve_screenshot_dir(self.settings.screenshot_dir_setting());
        let now_ms = crate::snapshots::now_unix_ms();
        let saved = match crate::snapshots::save_screenshot(
            &snapshot.bytes,
            snapshot.format,
            &dir,
            snapshot.width,
            snapshot.height,
            now_ms,
        ) {
            Ok(saved) => saved,
            Err(error) => {
                self.log.line(&format!("screenshot failed error={error}"));
                self.screenshot_error = Some(error);
                return;
            }
        };
        if let Some(config_dir) = PreviewSettings::config_dir() {
            if let Err(error) = crate::snapshots::record_last_screenshot(&config_dir, &saved) {
                self.log
                    .line(&format!("screenshot record failed error={error}"));
            }
        }
        self.log.line(&format!(
            "screenshot saved path={} bytes={} format={} width={} height={} sequence={}",
            saved.path, saved.bytes, saved.format, saved.width, saved.height, snapshot.sequence
        ));
        let notice = self.tf("screenshot.saved", &[("path", saved.path.as_str())]);
        self.notice = Some((notice, Instant::now() + SCREENSHOT_NOTICE_DURATION));
    }

    fn refresh_stats(&mut self) {
        if self.last_stats_at.elapsed() < STATS_INTERVAL {
            return;
        }
        self.last_stats_at = Instant::now();
        self.audio_stats = self.host.session.backend().audio_stats();
        let frame_age_ms = self
            .last_frame_at
            .map(|at| at.elapsed().as_secs_f32() * 1000.0);
        let last_sequence = self.last_sequence;
        let identical_streak = self.identical_streak;
        let pipeline_snapshot = self.host.session.backend().pipeline().map(|pipeline| {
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
        let audio_error = self.host.session.audio_error().map(str::to_string);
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
        let machine = self.host.session.machine();
        let backend = self.host.session.backend();
        let hdmi_summary = match backend.last_hdmi() {
            Some(status) => format!(
                "hdmi_connected={} hdmi_resolution={}x{} hdmi_fps_milli={}",
                status.hdmi_connected, status.width, status.height, status.fps_milli
            ),
            None => "hdmi_connected=- hdmi_resolution=- hdmi_fps_milli=-".to_string(),
        };
        let session_summary = format!(
            "session_state={} session_error={} session_error_class={} session_attempts={}/{} serial_open={} control_open={} video_started={} audio_started={} session_video_error={} session_audio_error={} device_count={} device_id={} generation={} profile={} chip={} firmware={} {} usb_mode={} usb_error={}",
            self.host.session.state().label(),
            machine.last_error().unwrap_or("-"),
            self.host.session
                .last_error_class()
                .map(|class| class.label())
                .unwrap_or("-"),
            machine.reconnect_attempts(),
            self.host.session.config().max_reconnect_attempts,
            self.host.session.serial_open(),
            self.host.session.control_open(),
            self.host.session.video_started(),
            self.host.session.audio_started(),
            self.host.session.video_error().unwrap_or("-"),
            self.host.session.audio_error().unwrap_or("-"),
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
        let state = self.host.session.state();
        match state {
            SessionState::Reconnecting => {
                let error = self
                    .host
                    .session
                    .machine()
                    .last_error()
                    .unwrap_or_else(|| self.t("error.device_disconnected"));
                let mut text = self.tf("banner.reconnecting", &[("error", error)]);
                if let Some(class) = self.host.session.last_error_class() {
                    text.push_str(&self.tf(
                        "banner.error_class_suffix",
                        &[("class", error_class_text(&self.i18n, class))],
                    ));
                }
                let attempts = self.host.session.machine().reconnect_attempts();
                if attempts > 0 {
                    let attempts = attempts.to_string();
                    let max = self
                        .host
                        .session
                        .config()
                        .max_reconnect_attempts
                        .to_string();
                    text.push_str(&self.tf(
                        "banner.attempt_suffix",
                        &[("attempts", &attempts), ("max", &max)],
                    ));
                }
                lines.push(text);
            }
            SessionState::Disconnected => {
                let error = self
                    .host
                    .session
                    .machine()
                    .last_error()
                    .unwrap_or_else(|| self.t("error.session_stopped"));
                lines.push(self.tf("banner.disconnected", &[("error", error)]));
            }
            _ => {}
        }
        if state == SessionState::Ready {
            if let Some(error) = self.host.session.video_error() {
                lines.push(self.tf("banner.video", &[("error", error)]));
            }
        }
        match &self.stats.status {
            PipelineStatus::Failed(message) => {
                lines.push(self.tf("banner.video", &[("error", message)]));
            }
            PipelineStatus::NoSignal if state == SessionState::Ready => {
                lines.push(self.t("banner.no_signal").to_string());
            }
            PipelineStatus::Disconnected if state == SessionState::Ready => {
                lines.push(self.t("banner.video_disconnected").to_string());
            }
            _ => {
                if let Some(error) = &self.stats.last_error {
                    if state == SessionState::Ready {
                        lines.push(self.tf("banner.video", &[("error", error)]));
                    }
                }
            }
        }
        let input = self.host.session.backend().input();
        if let Some(error) = input.serial_error() {
            let detail = localize_error(&self.i18n, error);
            lines.push(self.tf("banner.input", &[("error", &detail)]));
        }
        let snapshot = input.snapshot();
        if let Some(error) = &snapshot.send_error {
            let detail = localize_error(&self.i18n, error);
            lines.push(self.tf("banner.input", &[("error", &detail)]));
        }
        if let Some(error) = &self.device_select_error {
            let detail = localize_error(&self.i18n, error);
            lines.push(self.tf("banner.device", &[("error", &detail)]));
        }
        if let Some(error) = &self.serial_baud_error {
            let detail = localize_error(&self.i18n, error);
            lines.push(self.tf("banner.serial_baudrate", &[("error", &detail)]));
        }
        if let Some(error) = &self.serial_reset_error {
            let detail = localize_error(&self.i18n, error);
            lines.push(self.tf("banner.serial_reset", &[("error", &detail)]));
        }
        if let Some(error) = &self.paste_error {
            let detail = localize_error(&self.i18n, error);
            lines.push(self.tf("banner.paste", &[("error", &detail)]));
        }
        if let Some(error) = &self.screenshot_error {
            lines.push(self.tf("banner.screenshot", &[("error", error)]));
        }
        lines
    }

    /// Restart the host session after an MS firmware operation released the
    /// control HID interface. Applies the freshest discovery snapshot first so
    /// the device list and presence reflect any re-enumeration while paused.
    fn resume_session_after_firmware(&mut self) {
        if !self.firmware_host_suspended {
            return;
        }
        self.firmware_host_suspended = false;
        if let Some(raw) = self.host.latest_snapshot.clone() {
            self.host.session.backend_mut().update_discovery(&raw);
        }
        let auto_selected = self.host.session.backend_mut().take_auto_selected_target();
        self.host.session.restart();
        if auto_selected.is_some() {
            self.reset_device_view_state();
        }
        if self.host.latest_snapshot.is_some() {
            let presence = self.host.session.backend().presence();
            self.host.session.poll(Instant::now(), presence);
        }
        if let Some(device_id) = auto_selected {
            self.log.line(&format!(
                "device auto-selected after firmware id={device_id} device={} format=pending",
                self.host.session.backend().device_unique_id()
            ));
        }
        self.usb_mode_polled = false;
        self.device_select_error = None;
        self.serial_baud_error = None;
        self.serial_reset_error = None;
        self.paste_error = None;
        self.screenshot_error = None;
        self.log.line("session restarted after firmware operation");
    }

    fn retry_session(&mut self) {
        self.host.session.restart();
        if self.host.latest_snapshot.is_some() {
            let presence = self.host.session.backend().presence();
            self.host.session.poll(Instant::now(), presence);
        }
        self.usb_mode_polled = false;
        self.device_select_error = None;
        self.serial_baud_error = None;
        self.serial_reset_error = None;
        self.paste_error = None;
        self.screenshot_error = None;
        self.notice = None;
        self.audio_stats = None;
        self.log.line("session restart requested (retry)");
    }

    fn reset_device_view_state(&mut self) {
        self.usb_mode_polled = false;
        self.device_select_error = None;
        self.serial_baud_error = None;
        self.serial_reset_error = None;
        self.paste_error = None;
        self.screenshot_error = None;
        self.notice = None;
        self.texture = None;
        self.last_consumed_frame = None;
        self.frame_size = None;
        self.frame_format = None;
        self.stats = PreviewStats::default();
        self.last_frame_hash = None;
        self.identical_frames_total = 0;
        self.identical_streak = 0;
        self.last_sequence = 0;
        self.last_frame_at = None;
        self.audio_stats = None;
    }

    fn switch_device(&mut self, device_id: &str) {
        match self.host.session.backend_mut().select_device(device_id) {
            Ok(()) => {
                self.host.session.restart();
                if let Some(raw) = self.host.latest_snapshot.clone() {
                    self.host.session.backend_mut().update_discovery(&raw);
                    let presence = self.host.session.backend().presence();
                    self.host.session.poll(Instant::now(), presence);
                }
                self.reset_device_view_state();
                self.log.line(&format!(
                    "device selected id={device_id} device={} format=pending",
                    self.host.session.backend().device_unique_id()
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
        match self.host.session.backend_mut().set_usb_mode(mode) {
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
        let state = self.host.session.state();
        let machine_error = self.host.session.machine().last_error().map(str::to_string);
        let attempts = self.host.session.machine().reconnect_attempts();
        let max_attempts = self.host.session.config().max_reconnect_attempts;
        let error_class = self.host.session.last_error_class();
        let serial_open = self.host.session.serial_open();
        let control_open = self.host.session.control_open();
        let video_started = self.host.session.video_started();
        let audio_started = self.host.session.audio_started();
        let audio_error = self.host.session.audio_error().map(str::to_string);
        let hdmi: Option<VideoInputStatus> = self.host.session.backend().last_hdmi();
        let serial_port_path: Option<String> = self
            .host
            .session
            .backend()
            .serial_port()
            .map(str::to_string);
        let serial_baudrate: Option<u32> = self.host.session.backend().serial_baudrate();
        let serial_baud_error = self.serial_baud_error.clone();
        let serial_reset_error = self.serial_reset_error.clone();
        let is_ch9329 = self.host.session.backend().is_ch9329();
        let paste_progress = self.host.session.backend().input().paste_progress();
        let pasting = paste_progress.is_some();
        let active_layout_id = self
            .host
            .session
            .backend()
            .input()
            .keyboard_layout_id()
            .to_string();
        let active_layout_name = self
            .host
            .session
            .backend()
            .input()
            .keyboard_layout()
            .name
            .clone();
        let layout_options: Vec<(String, String)> = self
            .host
            .session
            .backend()
            .input()
            .layout_catalog()
            .layouts()
            .map(|layout| (layout.id.clone(), layout.name.clone()))
            .collect();
        let layout_summary = format!("{active_layout_name} ({active_layout_id})");
        let pipeline_status_label =
            pipeline_status_text(&self.i18n, &self.stats.status).to_string();
        let selected_device_id = self
            .host
            .session
            .backend()
            .target_device_id()
            .map(str::to_string);
        let devices = self.host.session.backend().devices().to_vec();
        let device_name = self.host.session.backend().device_name().to_string();
        let generation = self.host.session.backend().generation();
        let profile = self.host.session.backend().profile().to_string();
        let device_unique_id = self.host.session.backend().device_unique_id().to_string();
        let selection_reason = self.host.session.backend().selection_reason().to_string();
        let negotiated_format: Option<VideoFormat> = self.host.session.backend().video_format();
        let usb_mode = self.host.session.backend().usb_mode();
        let usb_error = self.host.session.backend().usb_error().map(str::to_string);
        let supports_usb = self.host.session.backend().supports_usb_switch();
        let chip_label = self.host.session.backend().chip_label().map(str::to_string);
        let firmware = self.host.session.backend().firmware_label();
        let target_chip = self.host.session.backend().target_chip_summary();
        let control_degraded = self.host.session.backend().control_degraded();
        let audio_available = self.host.session.backend().audio_available();
        let input = self.host.session.backend().input().snapshot();
        let video_format = negotiated_format
            .map(|format| format.to_string())
            .unwrap_or_else(|| self.t("status.pending").to_string());
        let video_status_text = pipeline_status_text(&self.i18n, &self.stats.status);
        let video_label = if video_started {
            match self.stats.measured_fps {
                Some(fps) => format!("{video_status_text} ({fps:.1} fps)"),
                None => video_status_text.to_string(),
            }
        } else {
            self.t("state.pipeline.stopped").to_string()
        };
        let audio_label = if let Some(stats) = &self.audio_stats {
            loopback_status_text(&self.i18n, &stats.status).to_string()
        } else if audio_available {
            self.t("state.loopback.starting").to_string()
        } else {
            self.t("status.audio_unavailable").to_string()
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
        let language_popup_open = self.language_popup_open;
        let layout_popup_open = self.keyboard_layout_popup_open;
        let current_language = self.i18n.language();
        let diagnostics_open = self.diagnostics_open;
        let firmware_open = self.firmware_ui.is_open();
        let firmware_suspended = self.firmware_host_suspended;
        let frames_shown = self.frames_shown;
        let frames_delivered = self.stats.frames_delivered;
        let frames_dropped = self.stats.frames_dropped;
        let frame_size = self.frame_size;
        let frame_format = self.frame_format;
        let last_sequence = self.stats.last_sequence;
        let identical_streak = self.stats.identical_streak;
        let input_ready = state == SessionState::Ready && input.connected;
        let connected_label = if input.connected {
            self.t("status.connected").to_string()
        } else {
            self.t("status.offline").to_string()
        };

        let mut volume = self.audio_volume_percent;
        let mut muted = self.audio_muted;
        let mut user_toggled_mute = false;
        let mut request_toggle_capture = false;
        let mut request_toggle_relative = false;
        let mut request_fullscreen = false;
        let mut request_retry = false;
        let mut requested_device: Option<String> = None;
        let mut requested_baudrate: Option<u32> = None;
        let mut request_reset_serial = false;
        let mut requested_usb_mode: Option<UsbMode> = None;
        let mut request_toggle_diagnostics = false;
        let mut request_firmware_toggle = false;
        let mut request_screenshot = false;
        let mut request_paste = false;
        let mut request_cancel_paste = false;
        let mut audio_popup_toggle = false;
        let mut audio_anchor: Option<egui::Pos2> = None;
        let mut serial_popup_toggle = false;
        let mut serial_anchor: Option<egui::Pos2> = None;
        let mut language_popup_toggle = false;
        let mut language_anchor: Option<egui::Pos2> = None;
        // Outer `Some` = a language choice was made; inner `None` = follow system.
        let mut requested_language: Option<Option<Language>> = None;
        let mut layout_popup_toggle = false;
        let mut layout_anchor: Option<egui::Pos2> = None;
        let mut requested_layout: Option<String> = None;

        {
            let mut draw_toolbar = |ui: &mut egui::Ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                    preview_theme::brand(ui);
                    preview_theme::divider(ui);

                    // Session state + hover details (mirrors the macOS toolbar status items).
                    let state_label = session_state_text(&self.i18n, state);
                    let mut session_text = state_label.to_string();
                    if state == SessionState::Reconnecting && attempts > 0 {
                        session_text.push_str(&format!(" {attempts}/{max_attempts}"));
                    }
                    let mut session_tip = self.tf(
                        "toolbar.session_tip",
                        &[
                            ("state", state_label),
                            ("device", &device_name),
                            ("generation", generation_text(&self.i18n, generation)),
                            ("profile", &profile),
                            ("device_id", &device_unique_id),
                            ("selection", &selection_reason),
                        ],
                    );
                    if state != SessionState::Ready {
                        if let Some(class) = error_class {
                            let class_label = error_class_text(&self.i18n, class);
                            session_tip.push_str(
                                &self.tf(
                                    "toolbar.session_tip_error_class",
                                    &[("class", class_label)],
                                ),
                            );
                        }
                    }
                    if let Some(error) = &machine_error {
                        if state == SessionState::Reconnecting
                            || state == SessionState::Disconnected
                        {
                            session_tip.push_str(
                                &self.tf("toolbar.session_tip_last_error", &[("error", error)]),
                            );
                        }
                    }
                    preview_theme::pill(ui, Self::session_color(state), &session_text)
                        .on_hover_text(session_tip);
                    if state != SessionState::Ready {
                        if let Some(class) = error_class {
                            preview_theme::pill(
                                ui,
                                palette::WARNING,
                                error_class_text(&self.i18n, class),
                            );
                        }
                    }
                    if state == SessionState::Disconnected
                        && preview_theme::soft_button(
                            ui,
                            self.t("toolbar.retry"),
                            palette::ACCENT_BRIGHT,
                            !firmware_suspended,
                        )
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
                            .unwrap_or_else(|| {
                                format!(
                                    "{device_name} [{}]",
                                    generation_text(&self.i18n, generation)
                                )
                            });
                        ui.add_enabled_ui(!capturing && !firmware_suspended, |ui| {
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
                        preview_theme::pill(ui, palette::DANGER, self.t("toolbar.captured"))
                            .on_hover_text(self.t("toolbar.captured_tip"));
                    } else if preview_theme::primary_button(
                        ui,
                        self.t("toolbar.capture"),
                        input_ready && !pasting && !firmware_open && !firmware_suspended,
                    )
                    .on_hover_text(self.t("toolbar.capture_tip"))
                    .clicked()
                    {
                        request_toggle_capture = true;
                    }
                    let mode_label = if input.capture.want_relative {
                        self.t("toolbar.mouse_relative")
                    } else {
                        self.t("toolbar.mouse_absolute")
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
                        self.t("toolbar.mouse_mode_relative_tip")
                    } else {
                        self.t("toolbar.mouse_mode_absolute_tip")
                    })
                    .clicked()
                    {
                        request_toggle_relative = true;
                    }
                    if input.capture.fallback_active {
                        let reason = pointer_policy_text(&self.i18n, input.policy_reason);
                        preview_theme::pill(ui, palette::WARNING, &reason);
                    }

                    // Host Paste: type the host clipboard to the target.
                    let paste_enabled = input_ready
                        && !pasting
                        && !capturing
                        && !firmware_open
                        && !firmware_suspended;
                    if preview_theme::soft_button(
                        ui,
                        self.t("toolbar.paste"),
                        palette::TEXT,
                        paste_enabled,
                    )
                    .on_hover_text(self.t("toolbar.paste_tip"))
                    .clicked()
                    {
                        request_paste = true;
                    }
                    if pasting {
                        preview_theme::pill(ui, palette::ACCENT_BRIGHT, self.t("toolbar.pasting"));
                    }

                    // Right-aligned macOS-style toolbar items.
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);

                        // USB Host / Target switch.
                        let usb_switch_enabled = state == SessionState::Ready
                            && control_open
                            && supports_usb
                            && !capturing;
                        let target_selected = usb_mode == Some(UsbMode::Target);
                        let usb_label = if target_selected {
                            self.t("toolbar.usb_target")
                        } else if usb_mode == Some(UsbMode::Host) {
                            self.t("toolbar.usb_host")
                        } else {
                            self.t("toolbar.usb_usb")
                        };
                        let mut usb_tip = match usb_mode {
                            Some(UsbMode::Target) => self.t("toolbar.usb_tip_target").to_string(),
                            Some(UsbMode::Host) => self.t("toolbar.usb_tip_host").to_string(),
                            None if supports_usb
                                && state == SessionState::Ready
                                && control_open =>
                            {
                                self.t("toolbar.usb_tip_unknown").to_string()
                            }
                            _ if !supports_usb => self.t("toolbar.usb_tip_unsupported").to_string(),
                            _ => self.t("toolbar.usb_tip_unavailable").to_string(),
                        };
                        if supports_usb && !control_open && state == SessionState::Ready {
                            usb_tip.push('\n');
                            usb_tip.push_str(self.t("toolbar.usb_tip_control_offline"));
                        }
                        if let Some(error) = &usb_error {
                            usb_tip.push('\n');
                            usb_tip
                                .push_str(&self.tf("toolbar.usb_tip_error", &[("error", error)]));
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
                        .on_hover_text(self.tf("toolbar.audio_tip", &[("status", &audio_label)]));
                        audio_anchor = Some(speaker.rect.right_bottom() + egui::vec2(0.0, 6.0));
                        if speaker.clicked() {
                            audio_popup_toggle = true;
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
                            self.t("toolbar.fullscreen_exit_tip")
                        } else {
                            self.t("toolbar.fullscreen_enter_tip")
                        })
                        .clicked()
                        {
                            request_fullscreen = true;
                        }

                        // Screenshot: save the current target frame as an image.
                        let snapshot_tip = self.tf(
                            "toolbar.snapshot_tip",
                            &[("shortcut", SCREENSHOT_SHORTCUT_LABEL)],
                        );
                        if preview_theme::icon_button(
                            ui,
                            IconKind::Snapshot,
                            palette::TEXT,
                            false,
                            !capturing,
                        )
                        .on_hover_text(snapshot_tip)
                        .clicked()
                        {
                            request_screenshot = true;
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
                            self.t("toolbar.diagnostics_hide_tip")
                        } else {
                            self.t("toolbar.diagnostics_show_tip")
                        })
                        .clicked()
                        {
                            request_toggle_diagnostics = true;
                        }

                        // Firmware flashing tool (WCH control chip + MS video chip).
                        let firmware_color = if firmware_open {
                            palette::ACCENT_BRIGHT
                        } else {
                            palette::TEXT
                        };
                        if preview_theme::icon_button(
                            ui,
                            IconKind::Firmware,
                            firmware_color,
                            firmware_open,
                            !capturing,
                        )
                        .on_hover_text(self.t("burn.toolbar_tip"))
                        .clicked()
                        {
                            request_firmware_toggle = true;
                        }

                        // Language picker: native names and instant switching.
                        let lang_color = if language_popup_open {
                            palette::ACCENT_BRIGHT
                        } else {
                            palette::TEXT
                        };
                        let language_tip = self.tf(
                            "toolbar.language_tip",
                            &[("language", current_language.native_name())],
                        );
                        let language_button = preview_theme::icon_button(
                            ui,
                            IconKind::Language,
                            lang_color,
                            language_popup_open,
                            !capturing,
                        )
                        .on_hover_text(language_tip);
                        language_anchor =
                            Some(language_button.rect.right_bottom() + egui::vec2(0.0, 6.0));
                        if language_button.clicked() {
                            language_popup_toggle = true;
                        }

                        // Keyboard layout picker: shows the active target layout
                        // name/id and opens the list of built-in + user layouts.
                        preview_theme::divider(ui);
                        let layout_color = if layout_popup_open {
                            palette::ACCENT_BRIGHT
                        } else if input.connected {
                            palette::TEXT
                        } else {
                            palette::TEXT_MUTED
                        };
                        let sent_packets_tip = input.sent_packets.to_string();
                        let layout_tip = self.tf(
                            "toolbar.keyboard_layout_tip",
                            &[
                                ("layout", active_layout_name.as_str()),
                                ("id", active_layout_id.as_str()),
                                ("state", connected_label.as_str()),
                                ("count", sent_packets_tip.as_str()),
                            ],
                        );
                        let layout_button = preview_theme::icon_button(
                            ui,
                            IconKind::Keyboard,
                            layout_color,
                            layout_popup_open,
                            !capturing,
                        )
                        .on_hover_text(layout_tip);
                        layout_anchor =
                            Some(layout_button.rect.right_bottom() + egui::vec2(0.0, 6.0));
                        if layout_button.clicked() {
                            layout_popup_toggle = true;
                        }

                        // Mouse link indicator (dropped when the
                        // toolbar is very tight, e.g. multi-device + error).
                        if ui.available_width() >= 40.0 {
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
                            let capture_state = if input.capture.active {
                                self.t("status.capture_active")
                            } else {
                                self.t("status.capture_released")
                            };
                            preview_theme::icon(ui, IconKind::Mouse, mouse_color).on_hover_text(
                                self.tf(
                                    "toolbar.mouse_tip",
                                    &[
                                        ("state", connected_label.as_str()),
                                        ("mode", mode_label),
                                        ("capture", capture_state),
                                    ],
                                ),
                            );
                        }

                        // Serial info (two-line). On CH9329 the item is also the
                        // baudrate selector, mirroring the audio icon popover.
                        let (serial_title, serial_subtitle, serial_color) =
                            match (&serial_port_path, serial_open) {
                                (Some(path), true) => {
                                    let base = path.rsplit('/').next().unwrap_or(path.as_str());
                                    (
                                        preview_theme::truncate_mid(base, 19),
                                        serial_baudrate
                                            .map(|baud| format!("{baud} bps"))
                                            .unwrap_or_else(|| self.t("status.open").to_string()),
                                        palette::SUCCESS,
                                    )
                                }
                                _ => (
                                    self.t("toolbar.serial").to_string(),
                                    self.t("status.closed").to_string(),
                                    palette::TEXT_FAINT,
                                ),
                            };
                        let serial_width = if is_ch9329 {
                            preview_theme::two_line_info_button_width(
                                ui,
                                &serial_title,
                                &serial_subtitle,
                            )
                        } else {
                            preview_theme::two_line_info_width(ui, &serial_title, &serial_subtitle)
                        };
                        // Keep room for the compact display/HDMI indicator that
                        // sits to the left of the serial block so the serial info
                        // cannot squeeze the video status out completely.
                        let serial_gap = 15.0;
                        let compact_display_width = 22.0;
                        if ui.available_width() >= serial_width + serial_gap + compact_display_width
                        {
                            preview_theme::divider(ui);
                            let serial_state = if serial_open {
                                self.t("status.open")
                            } else {
                                self.t("status.closed")
                            };
                            let serial_port_text = serial_port_path
                                .as_deref()
                                .unwrap_or_else(|| self.t("toolbar.serial_no_port"));
                            let mut serial_tip = self.tf(
                                "toolbar.serial_tip",
                                &[("port", serial_port_text), ("state", serial_state)],
                            );
                            if let Some(baud) = serial_baudrate {
                                let baud = baud.to_string();
                                serial_tip.push('\n');
                                serial_tip.push_str(
                                    &self.tf("toolbar.serial_tip_baud", &[("baud", &baud)]),
                                );
                            }
                            let sent_packets = input.sent_packets.to_string();
                            serial_tip.push('\n');
                            serial_tip.push_str(
                                &self.tf("toolbar.input_packets_sent", &[("count", &sent_packets)]),
                            );
                            if is_ch9329 {
                                serial_tip.push('\n');
                                serial_tip.push_str(self.t("toolbar.serial_tip_baud_click"));
                            }
                            let response = if is_ch9329 {
                                let serial_click_enabled = serial_baudrate.is_some() && !capturing;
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
                            serial_anchor =
                                Some(response.rect.right_bottom() + egui::vec2(0.0, 6.0));
                            if is_ch9329 && response.clicked() {
                                serial_popup_toggle = true;
                            }
                        }

                        // Resolution / HDMI info (two-line, mirrors macOS ResolutionView).
                        let (res_title, res_subtitle, res_color, res_tip) = match hdmi {
                            Some(status) if status.hdmi_connected => {
                                let title = format!("{}x{}", status.width, status.height);
                                let subtitle =
                                    format!("{:.0} Hz", status.fps_milli as f32 / 1000.0);
                                let width = status.width.to_string();
                                let height = status.height.to_string();
                                let fps = format!("{:.3}", status.fps_milli as f32 / 1000.0);
                                let mhz = format!("{:.2}", status.pixel_clock_khz as f32 / 1000.0);
                                let tip = self.tf(
                                    "toolbar.hdmi_tip",
                                    &[
                                        ("width", &width),
                                        ("height", &height),
                                        ("fps", &fps),
                                        ("mhz", &mhz),
                                        ("capture", &video_format),
                                        ("pipeline", &pipeline_status_label),
                                    ],
                                );
                                (title, subtitle, palette::SUCCESS, tip)
                            }
                            Some(_) => (
                                self.t("toolbar.hdmi_no_signal").to_string(),
                                "HDMI".to_string(),
                                palette::WARNING,
                                self.t("toolbar.hdmi_no_signal_tip").to_string(),
                            ),
                            None => {
                                let (title, subtitle) = match frame_size {
                                    Some([width, height]) => (
                                        format!("{width}x{height}"),
                                        frame_format
                                            .map(|format| format!("{format:?}"))
                                            .unwrap_or_default(),
                                    ),
                                    None => ("—".to_string(), self.t("toolbar.video").to_string()),
                                };
                                let tip = self.tf(
                                    "toolbar.hdmi_pending_tip",
                                    &[
                                        ("capture", &video_format),
                                        ("pipeline", &pipeline_status_label),
                                    ],
                                );
                                (title, subtitle, palette::TEXT_MUTED, tip)
                            }
                        };
                        let res_width =
                            preview_theme::two_line_info_width(ui, &res_title, &res_subtitle);
                        let available = ui.available_width();
                        if available >= res_width + 14.0 {
                            preview_theme::two_line_info(
                                ui,
                                IconKind::Display,
                                res_color,
                                &res_title,
                                &res_subtitle,
                            )
                            .on_hover_text(res_tip);
                        } else if available >= 24.0 {
                            let display_color = match hdmi {
                                Some(status) if status.hdmi_connected => palette::SUCCESS,
                                Some(_) => palette::WARNING,
                                None => video_status_color,
                            };
                            preview_theme::icon(ui, IconKind::Display, display_color)
                                .on_hover_text(self.tf(
                                    "toolbar.hdmi_compact_tip",
                                    &[("video", &video_label), ("capture", &video_format)],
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
        #[cfg(test)]
        {
            self.test_anchors = TestToolbarAnchors {
                audio: audio_anchor,
                serial: serial_anchor,
                language: language_anchor,
                layout: layout_anchor,
            };
        }
        if audio_popup_toggle {
            self.audio_popup_open = !self.audio_popup_open;
            self.audio_popup_anchor = audio_anchor;
            if self.audio_popup_open {
                self.serial_popup_open = false;
                self.language_popup_open = false;
                self.keyboard_layout_popup_open = false;
            }
        }
        if serial_popup_toggle {
            self.serial_popup_open = !self.serial_popup_open;
            self.serial_popup_anchor = serial_anchor;
            if self.serial_popup_open {
                self.audio_popup_open = false;
                self.language_popup_open = false;
                self.keyboard_layout_popup_open = false;
            }
        }
        if language_popup_toggle {
            self.language_popup_open = !self.language_popup_open;
            self.language_popup_anchor = language_anchor;
            if self.language_popup_open {
                self.audio_popup_open = false;
                self.serial_popup_open = false;
                self.keyboard_layout_popup_open = false;
            }
        }
        if layout_popup_toggle {
            self.keyboard_layout_popup_open = !self.keyboard_layout_popup_open;
            self.keyboard_layout_popup_anchor = layout_anchor;
            if self.keyboard_layout_popup_open {
                self.audio_popup_open = false;
                self.serial_popup_open = false;
                self.language_popup_open = false;
            }
        }
        if request_toggle_diagnostics {
            self.diagnostics_open = !self.diagnostics_open;
        }
        if request_firmware_toggle {
            self.firmware_ui.toggle();
            if self.firmware_ui.is_open() {
                self.audio_popup_open = false;
                self.serial_popup_open = false;
                self.language_popup_open = false;
                self.keyboard_layout_popup_open = false;
            }
        }
        if request_screenshot {
            self.capture_screenshot();
        }

        if self.audio_popup_open {
            if let Some(anchor) = self.audio_popup_anchor {
                let popup = egui::Area::new(egui::Id::new("openterface-kvm-essential-audio-popup"))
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
                                        egui::RichText::new(self.t("popup.audio.title"))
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
                                            egui::RichText::new(self.t("popup.audio.volume"))
                                                .size(11.0)
                                                .color(palette::TEXT_MUTED),
                                        );
                                        ui.add(egui::Slider::new(&mut volume, 0..=100).suffix("%"))
                                            .on_hover_text(self.t("popup.audio.volume_tip"));
                                    });
                                    ui.add_space(2.0);
                                    ui.horizontal(|ui| {
                                        let mute_label = if muted {
                                            self.t("popup.audio.unmute")
                                        } else {
                                            self.t("popup.audio.mute")
                                        };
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
                                    let peak = format!("{:.3}", stats.output_peak);
                                    let underruns = stats.underruns.to_string();
                                    let reconnects = stats.reconnects.to_string();
                                    let stats_text = self.tf(
                                        "popup.audio.stats",
                                        &[
                                            ("peak", &peak),
                                            ("underruns", &underruns),
                                            ("reconnects", &reconnects),
                                        ],
                                    );
                                    ui.label(
                                        egui::RichText::new(stats_text)
                                            .size(9.5)
                                            .monospace()
                                            .color(palette::TEXT_FAINT),
                                    );
                                }
                                if let Some(error) = &audio_error {
                                    ui.add_space(4.0);
                                    let detail = localize_error(&self.i18n, error);
                                    let text = self.tf("popup.audio.error", &[("error", &detail)]);
                                    ui.label(
                                        egui::RichText::new(text)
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
                                        egui::RichText::new(self.t("popup.serial.title"))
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
                                    self.t("popup.serial.port"),
                                    serial_port_path.as_deref().unwrap_or("-"),
                                    palette::TEXT_MUTED,
                                );
                                ui.add_space(4.0);
                                preview_theme::meta(
                                    ui,
                                    self.t("popup.serial.layout"),
                                    &layout_summary,
                                    palette::TEXT_MUTED,
                                );
                                ui.add_space(4.0);
                                ui.label(
                                    egui::RichText::new(self.t("popup.serial.baud_rate"))
                                        .size(11.0)
                                        .color(palette::TEXT_MUTED),
                                );
                                ui.add_space(2.0);
                                ui.add_enabled_ui(serial_baudrate.is_some() && !capturing, |ui| {
                                    for baudrate in [CH9329_BAUDRATE_LOW, CH9329_BAUDRATE_HIGH] {
                                        let selected = serial_baudrate == Some(baudrate);
                                        let label = if baudrate == CH9329_BAUDRATE_HIGH {
                                            let baudrate = baudrate.to_string();
                                            self.tf(
                                                "popup.serial.baud_recommended",
                                                &[("baudrate", &baudrate)],
                                            )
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
                                ui.add_space(8.0);
                                ui.add_enabled_ui(
                                    serial_open && serial_baudrate.is_some() && !capturing,
                                    |ui| {
                                        let width = ui.available_width();
                                        let button = egui::Button::new(
                                            egui::RichText::new(self.t("popup.serial.reset"))
                                                .size(11.5)
                                                .color(palette::TEXT),
                                        )
                                        .fill(palette::BG_ELEVATED)
                                        .stroke(egui::Stroke::new(1.0_f32, palette::BORDER_STRONG))
                                        .corner_radius(6);
                                        let response = ui
                                            .add_sized([width, 26.0], button)
                                            .on_hover_text(self.t("popup.serial.reset_tip"));
                                        if response.clicked() {
                                            request_reset_serial = true;
                                        }
                                    },
                                );
                                if let Some(error) = &serial_baud_error {
                                    ui.add_space(4.0);
                                    let detail = localize_error(&self.i18n, error);
                                    let text = self.tf("popup.serial.error", &[("error", &detail)]);
                                    ui.label(
                                        egui::RichText::new(text)
                                            .size(10.5)
                                            .color(palette::WARNING),
                                    );
                                }
                                if let Some(error) = &serial_reset_error {
                                    ui.add_space(4.0);
                                    let detail = localize_error(&self.i18n, error);
                                    let text = self.tf("popup.serial.error", &[("error", &detail)]);
                                    ui.label(
                                        egui::RichText::new(text)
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

        if self.language_popup_open {
            if let Some(anchor) = self.language_popup_anchor {
                let mut close_language_popup = false;
                let popup = egui::Area::new(egui::Id::new("openterface-language-popup"))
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
                                        egui::RichText::new(self.t("popup.language.title"))
                                            .size(12.5)
                                            .strong()
                                            .color(palette::TEXT),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            preview_theme::pill(
                                                ui,
                                                palette::TEXT_MUTED,
                                                current_language.native_name(),
                                            );
                                        },
                                    );
                                });
                                ui.add_space(4.0);
                                let system_language = self.system_language.unwrap_or(Language::En);
                                let system_label = self.tf(
                                    "popup.language.follow_system",
                                    &[("language", system_language.native_name())],
                                );
                                if ui
                                    .selectable_label(!self.language_explicit, system_label)
                                    .clicked()
                                {
                                    requested_language = Some(None);
                                    close_language_popup = true;
                                }
                                ui.add_space(2.0);
                                egui::ScrollArea::vertical()
                                    .max_height(300.0)
                                    .show(ui, |ui| {
                                        for language in Language::available() {
                                            let selected = self.language_explicit
                                                && current_language == language;
                                            if ui
                                                .selectable_label(selected, language.native_name())
                                                .clicked()
                                                && !selected
                                            {
                                                requested_language = Some(Some(language));
                                                close_language_popup = true;
                                            }
                                        }
                                    });
                            });
                    });
                let popup_rect = popup.response.rect;
                if close_language_popup {
                    self.language_popup_open = false;
                }
                let clicked_outside = ctx.input(|input| {
                    input.pointer.any_click()
                        && input
                            .pointer
                            .interact_pos()
                            .is_some_and(|pos| !popup_rect.contains(pos))
                });
                if clicked_outside && !language_popup_toggle {
                    self.language_popup_open = false;
                }
                if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
                    self.language_popup_open = false;
                }
            } else {
                self.language_popup_open = false;
            }
        }
        if let Some(choice) = requested_language {
            self.set_ui_language(choice);
        }

        if self.keyboard_layout_popup_open {
            if let Some(anchor) = self.keyboard_layout_popup_anchor {
                let mut close_layout_popup = false;
                let popup = egui::Area::new(egui::Id::new("openterface-layout-popup"))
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
                                ui.set_width(250.0);
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(self.t("popup.layout.title"))
                                            .size(12.5)
                                            .strong()
                                            .color(palette::TEXT),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            preview_theme::pill(
                                                ui,
                                                palette::TEXT_MUTED,
                                                &active_layout_name,
                                            );
                                        },
                                    );
                                });
                                ui.add_space(4.0);
                                egui::ScrollArea::vertical()
                                    .max_height(320.0)
                                    .show(ui, |ui| {
                                        for (id, name) in &layout_options {
                                            let selected = *id == active_layout_id;
                                            let label = format!("{name} ({id})");
                                            if ui
                                                .selectable_label(selected, label)
                                                .on_hover_text(id)
                                                .clicked()
                                                && !selected
                                            {
                                                requested_layout = Some(id.clone());
                                                close_layout_popup = true;
                                            }
                                        }
                                    });
                            });
                    });
                let popup_rect = popup.response.rect;
                if close_layout_popup {
                    self.keyboard_layout_popup_open = false;
                }
                let clicked_outside = ctx.input(|input| {
                    input.pointer.any_click()
                        && input
                            .pointer
                            .interact_pos()
                            .is_some_and(|pos| !popup_rect.contains(pos))
                });
                if clicked_outside && !layout_popup_toggle {
                    self.keyboard_layout_popup_open = false;
                }
                if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
                    self.keyboard_layout_popup_open = false;
                }
            } else {
                self.keyboard_layout_popup_open = false;
            }
        }
        if let Some(layout_id) = requested_layout {
            self.change_keyboard_layout(&layout_id);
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
                                let width = status.width.to_string();
                                let height = status.height.to_string();
                                let fps = format!("{:.1}", status.fps_milli as f32 / 1000.0);
                                let text = self.tf(
                                    "diagnostics.hdmi",
                                    &[("width", &width), ("height", &height), ("fps", &fps)],
                                );
                                preview_theme::pill(ui, palette::SUCCESS, &text);
                            }
                            Some(_) => {
                                preview_theme::pill(
                                    ui,
                                    palette::WARNING,
                                    self.t("diagnostics.hdmi_no_signal"),
                                );
                            }
                            None => {
                                preview_theme::pill(
                                    ui,
                                    palette::TEXT_FAINT,
                                    self.t("diagnostics.hdmi_none"),
                                );
                            }
                        }
                        preview_theme::meta(
                            ui,
                            self.t("diagnostics.chip"),
                            chip_label.as_deref().unwrap_or("-"),
                            palette::TEXT_MUTED,
                        );
                        if control_degraded {
                            preview_theme::pill(
                                ui,
                                palette::WARNING,
                                self.t("diagnostics.degraded"),
                            );
                        }
                        ui.separator();
                        preview_theme::meta(
                            ui,
                            self.t("diagnostics.firmware"),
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
                                self.t("diagnostics.serial_open")
                            } else {
                                self.t("diagnostics.serial_closed")
                            },
                        );
                        ui.separator();
                        preview_theme::meta(
                            ui,
                            self.t("diagnostics.video"),
                            &video_label,
                            video_status_color,
                        );
                        ui.separator();
                        preview_theme::meta(
                            ui,
                            self.t("diagnostics.audio"),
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
                            self.t("diagnostics.profile"),
                            &format!("{profile} · {target_chip}"),
                            palette::TEXT_MUTED,
                        );
                    });
                    ui.add_space(3.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(8.0, 4.0);
                        let frame_text = match (frame_size, frame_format) {
                            (Some([width, height]), Some(format)) => {
                                let width = width.to_string();
                                let height = height.to_string();
                                let format = format!("{format:?}");
                                let sequence = last_sequence.to_string();
                                let streak = identical_streak.to_string();
                                self.tf(
                                    "diagnostics.frame_summary",
                                    &[
                                        ("width", &width),
                                        ("height", &height),
                                        ("format", &format),
                                        ("sequence", &sequence),
                                        ("streak", &streak),
                                    ],
                                )
                            }
                            _ => self.t("diagnostics.waiting").to_string(),
                        };
                        preview_theme::meta(
                            ui,
                            self.t("diagnostics.frame"),
                            &frame_text,
                            palette::TEXT_MUTED,
                        );
                        ui.separator();
                        let shown = frames_shown.to_string();
                        let delivered = frames_delivered.to_string();
                        let dropped = frames_dropped.to_string();
                        let frames_text = self.tf(
                            "diagnostics.frames_summary",
                            &[
                                ("shown", &shown),
                                ("delivered", &delivered),
                                ("dropped", &dropped),
                            ],
                        );
                        preview_theme::meta(
                            ui,
                            self.t("diagnostics.frames"),
                            &frames_text,
                            palette::TEXT_MUTED,
                        );
                        ui.separator();
                        preview_theme::meta(
                            ui,
                            self.t("diagnostics.format"),
                            &video_format,
                            palette::TEXT_MUTED,
                        );
                        ui.separator();
                        let input_state = if input.connected {
                            self.t("status.connected")
                        } else {
                            self.t("status.offline")
                        };
                        let sent = input.sent_packets.to_string();
                        let input_text = self.tf(
                            "diagnostics.input_summary",
                            &[("state", input_state), ("sent", &sent)],
                        );
                        preview_theme::meta(
                            ui,
                            self.t("diagnostics.input"),
                            &input_text,
                            if input.connected {
                                palette::SUCCESS
                            } else {
                                palette::TEXT_MUTED
                            },
                        );
                        ui.separator();
                        preview_theme::meta(
                            ui,
                            self.t("diagnostics.layout"),
                            &layout_summary,
                            palette::TEXT_MUTED,
                        );
                        ui.separator();
                        preview_theme::meta(
                            ui,
                            self.t("diagnostics.device"),
                            &device_unique_id,
                            palette::TEXT_FAINT,
                        );
                        if !selection_reason.is_empty() {
                            ui.separator();
                            preview_theme::meta(
                                ui,
                                self.t("diagnostics.selection"),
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
            self.keyboard_layout_popup_open = false;
            self.host
                .session
                .backend_mut()
                .input_mut()
                .suppress_next_pointer_frame();
            let _ = self
                .host
                .session
                .backend_mut()
                .input_mut()
                .set_capture(true);
        }
        if request_toggle_relative {
            self.host
                .session
                .backend_mut()
                .input_mut()
                .suppress_next_pointer_frame();
            let _ = self
                .host
                .session
                .backend_mut()
                .input_mut()
                .toggle_relative();
        }
        if request_fullscreen {
            self.host
                .session
                .backend_mut()
                .input_mut()
                .suppress_next_pointer_frame();
            self.toggle_fullscreen(ctx);
        }
        if request_retry && !self.firmware_host_suspended {
            self.retry_session();
        }
        if let Some(device_id) = requested_device {
            if !self.firmware_host_suspended {
                self.switch_device(&device_id);
            }
        }
        if let Some(baudrate) = requested_baudrate {
            self.host
                .session
                .backend_mut()
                .input_mut()
                .suppress_next_pointer_frame();
            match self
                .host
                .session
                .backend_mut()
                .set_serial_baudrate(baudrate)
            {
                Ok(actual) => {
                    self.serial_baud_error = None;
                    self.serial_reset_error = None;
                    self.settings.ch9329_baudrate = Some(actual);
                    if let Err(error) = self.save_settings() {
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
        if request_reset_serial {
            self.host
                .session
                .backend_mut()
                .input_mut()
                .suppress_next_pointer_frame();
            match self.host.session.backend_mut().reset_serial() {
                Ok(()) => {
                    self.serial_reset_error = None;
                    self.serial_baud_error = None;
                    self.notice = Some((
                        self.t("serial.reset_done").to_string(),
                        Instant::now() + Duration::from_millis(1800),
                    ));
                    self.log.line("serial reset chip=CH9329 ok");
                }
                Err(error) => {
                    self.serial_reset_error = Some(error.clone());
                    self.log
                        .line(&format!("serial reset failed chip=CH9329 error={error}"));
                }
            }
        }
        if request_paste {
            self.paste_error = None;
            match read_clipboard_text() {
                Ok(text) => {
                    self.host
                        .session
                        .backend_mut()
                        .input_mut()
                        .suppress_next_pointer_frame();
                    let now = Instant::now();
                    match self
                        .host
                        .session
                        .backend_mut()
                        .input_mut()
                        .start_paste(&text, now)
                    {
                        Ok(()) => {
                            let input = self.host.session.backend().input();
                            let progress = input.paste_progress();
                            let (total, skipped, steps) = progress
                                .map(|progress| {
                                    (
                                        progress.total_chars,
                                        progress.skipped_chars,
                                        progress.total_steps,
                                    )
                                })
                                .unwrap_or((0, 0, 0));
                            let layout = input.keyboard_layout_id().to_string();
                            self.notice = None;
                            self.log.line(&format!(
                                "paste started total={total} skipped={skipped} steps={steps} layout={layout}"
                            ));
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
            self.host
                .session
                .backend_mut()
                .input_mut()
                .suppress_next_pointer_frame();
            if self.host.session.backend_mut().input_mut().cancel_paste() {
                self.notice = Some((
                    self.t("paste.stopped").to_string(),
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
            self.host
                .session
                .backend_mut()
                .set_audio_volume_percent(volume);
        }
        if muted != self.audio_muted {
            self.audio_muted = muted;
            self.host.session.backend_mut().set_audio_muted(muted);
            if user_toggled_mute {
                self.host.session.backend_mut().cancel_audio_auto_unmute();
            }
        }
    }

    fn draw_paste_overlay(&mut self, ctx: &egui::Context) -> bool {
        let progress = self.host.session.backend().input().paste_progress();
        if let Some((_, until)) = &self.notice {
            if Instant::now() >= *until {
                self.notice = None;
            }
        }
        let notice = self.notice.as_ref().map(|(text, _)| text.clone());
        self.paste_overlay_rect = None;
        let mut cancel_clicked = false;
        let top_offset = if self.fullscreen && self.fullscreen_toolbar.visible {
            self.fullscreen_toolbar.height + 16.0
        } else if self.fullscreen {
            16.0
        } else {
            64.0
        };

        let paste_layout = progress.as_ref().map(|_| {
            let layout = self.host.session.backend().input().keyboard_layout();
            (layout.name.clone(), layout.id.clone())
        });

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
                                egui::RichText::new(self.t("paste.title"))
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
                            let typed = progress.typed_chars.to_string();
                            let total = progress.total_chars.to_string();
                            let mut detail = self.tf(
                                "paste.progress",
                                &[("typed", typed.as_str()), ("total", total.as_str())],
                            );
                            if progress.skipped_chars > 0 {
                                let skipped = progress.skipped_chars.to_string();
                                detail.push_str(&self.tf(
                                    "paste.progress_skipped_suffix",
                                    &[("skipped", skipped.as_str())],
                                ));
                            }
                            ui.label(
                                egui::RichText::new(detail)
                                    .size(10.5)
                                    .color(palette::TEXT_MUTED),
                            );
                            if let Some((name, id)) = &paste_layout {
                                let text = self.tf(
                                    "paste.layout",
                                    &[("name", name.as_str()), ("id", id.as_str())],
                                );
                                ui.label(
                                    egui::RichText::new(text)
                                        .size(10.0)
                                        .color(palette::TEXT_FAINT),
                                );
                            }
                            if preview_theme::soft_button(
                                ui,
                                self.t("paste.stop"),
                                palette::DANGER,
                                true,
                            )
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
        let capturing = self
            .host
            .session
            .backend()
            .input()
            .snapshot()
            .capture
            .active;
        let state = self.host.session.state();
        let attempts = self.host.session.machine().reconnect_attempts();
        let max_attempts = self.host.session.config().max_reconnect_attempts;
        let mut overlay_retry = false;
        let no_device = !self.host.session.backend().has_current_device();
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(palette::BG_DEEP))
            .show(ctx, |ui| {
                let available = ui.available_size();
                let (rect, _response) = ui.allocate_exact_size(available, egui::Sense::hover());
                let show_video = !no_device && self.texture.is_some() && self.frame_size.is_some();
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
                    if no_device && self.i18n.language() == Language::En {
                        // The bundled artwork contains baked-in English copy, so
                        // other languages fall through to the localized overlay.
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
                                painter.image(texture.id(), target, uv, egui::Color32::WHITE);
                                placeholder_rect = Some(target);
                            }
                        }
                    }
                    if placeholder_rect.is_none() {
                        // macOS-style centered overlay: icon + headline + subtitle
                        // drawn directly on the canvas (no card).
                        let (title, subtitle, icon, icon_color): (
                            String,
                            String,
                            IconKind,
                            egui::Color32,
                        ) = match state {
                            SessionState::Ready => (
                                self.t("empty.ready_title").to_string(),
                                self.t("empty.ready_subtitle").to_string(),
                                IconKind::Display,
                                palette::TEXT_MUTED,
                            ),
                            SessionState::Discovering => (
                                self.t("empty.discovering_title").to_string(),
                                self.t("empty.discovering_subtitle").to_string(),
                                IconKind::Display,
                                palette::TEXT_MUTED,
                            ),
                            SessionState::Reconnecting => {
                                let detail = if attempts > 0 {
                                    let attempts = attempts.to_string();
                                    let max_attempts = max_attempts.to_string();
                                    self.tf(
                                        "empty.reconnecting_subtitle_attempt",
                                        &[
                                            ("attempts", attempts.as_str()),
                                            ("max", max_attempts.as_str()),
                                        ],
                                    )
                                } else {
                                    self.t("empty.reconnecting_subtitle").to_string()
                                };
                                (
                                    self.t("empty.reconnecting_title").to_string(),
                                    detail,
                                    IconKind::DisplayWarning,
                                    palette::WARNING,
                                )
                            }
                            SessionState::Disconnected => (
                                self.t("empty.disconnected_title").to_string(),
                                self.t("empty.disconnected_subtitle").to_string(),
                                IconKind::DisplayWarning,
                                palette::TEXT,
                            ),
                            _ => (
                                self.t("empty.opening_title").to_string(),
                                self.t("empty.opening_subtitle").to_string(),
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
                            Some(image_rect) => {
                                image_rect.center() + egui::vec2(0.0, image_rect.height() * 0.30)
                            }
                            None => rect.center() + egui::vec2(0.0, 58.0),
                        };
                        let button_rect = egui::Rect::from_center_size(center, button_size);
                        let button = ui.put(
                            button_rect,
                            egui::Button::new(
                                egui::RichText::new(self.t("toolbar.retry"))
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
                            fonts.layout(line.clone(), font.clone(), text_color, wrap_width)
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
                        painter.galley(egui::pos2(banner.min.x + 24.0, y), galley, text_color);
                        y += height + 4.0;
                    }
                }

                if capturing {
                    let text = self.t("overlay.pointer_captured");
                    let font = egui::FontId::proportional(11.5);
                    let galley = painter.layout_no_wrap(text.to_owned(), font, palette::TEXT);
                    let dot = 7.0;
                    let gap = 7.0;
                    let pad_x = 12.0;
                    let width = pad_x * 2.0 + dot + gap + galley.size().x;
                    let height = 28.0;
                    let center = egui::pos2(rect.center().x, rect.max.y - 24.0);
                    let pill_rect = egui::Rect::from_center_size(center, egui::vec2(width, height));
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

impl PreviewApp {
    /// One headless-compatible UI frame. `eframe::App::update` is a thin
    /// wrapper so integration screenshot tests can drive the same code.
    fn update_ui(&mut self, ctx: &egui::Context) {
        self.ui_updates += 1;

        // Closing the window while pointer capture is active must restore the
        // OS cursor association/visibility and release held keys before the
        // window disappears (macOS keeps `CGAssociateMouseAndMouseCursorPosition(false)`
        // even after the process exits). Viewport commands queued here are
        // still processed by eframe in this closing frame.
        if ctx.input(|input| input.viewport().close_requested()) && !self.closing_cleanup_done {
            self.closing_cleanup_done = true;
            if self.host.session.backend().input().capture_state().active {
                self.host.session.backend_mut().input_mut().release_input();
                self.host
                    .session
                    .backend_mut()
                    .input_mut()
                    .sync_viewport(ctx);
            }
        }

        let was_fullscreen = self.fullscreen;
        let toggle_requested = ctx
            .input(|input| input.key_pressed(egui::Key::F10) || input.key_pressed(egui::Key::F11));
        if toggle_requested {
            self.toggle_fullscreen(ctx);
        }
        if self
            .host
            .session
            .backend()
            .input()
            .paste_progress()
            .is_some()
            && ctx.input(|input| input.key_pressed(egui::Key::Escape))
            && self.host.session.backend_mut().input_mut().cancel_paste()
        {
            self.notice = Some((
                self.t("paste.stopped").to_string(),
                Instant::now() + Duration::from_millis(1500),
            ));
            self.log.line("paste cancelled by user");
        }
        if self.fullscreen && ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.toggle_fullscreen(ctx);
        }
        if ctx.input_mut(|input| {
            input.consume_key(
                egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
                egui::Key::S,
            )
        }) {
            self.capture_screenshot();
        }

        // 1. Drain the latest discovery snapshot and drive the session.
        // While the host is paused for an MS firmware operation only refresh
        // the cached snapshot: the control HID interface belongs to the
        // firmware worker until the operation finishes.
        if self.firmware_host_suspended {
            while let Ok(raw) = self.host.poller.receiver.try_recv() {
                self.host.latest_snapshot = Some(raw);
            }
        }
        let discovery = if self.firmware_host_suspended {
            DiscoveryUpdate::default()
        } else {
            self.host.poll_discovery(Instant::now())
        };
        if let Some(device_id) = discovery.auto_selected {
            self.reset_device_view_state();
            let log_line = format!(
                "device auto-selected id={device_id} device={} format=pending",
                self.host.session.backend().device_unique_id()
            );
            self.log.line(&log_line);
        }
        if let Some(flags) = discovery.presence {
            if self.last_presence != Some(flags) {
                self.last_presence = Some(flags);
                self.log.line(&format!(
                    "hotplug hid={} serial={} camera={} audio={} devices={}",
                    flags[0],
                    flags[1],
                    flags[2],
                    flags[3],
                    discovery.device_count.unwrap_or(0)
                ));
            }
            let device_count = discovery.device_count.unwrap_or(0);
            if device_count != self.last_device_count {
                self.last_device_count = device_count;
                self.log.line(&format!(
                    "discovery devices={} target={} device={}",
                    device_count,
                    self.host
                        .session
                        .backend()
                        .target_device_id()
                        .unwrap_or("-"),
                    self.host.session.backend().device_unique_id()
                ));
            }
        }
        let now = Instant::now();
        if !self.firmware_host_suspended {
            self.host.tick(now);
            // A degraded video-only session retries its serial link in the
            // background and attaches input once the port opens.
            if self.host.session.state() == SessionState::Ready {
                self.host.session.backend_mut().maintain_serial_link();
            }
        }

        // 2. Log state transitions and adapt UI-side session state.
        let state = self.host.session.state();
        if state != self.last_state {
            let machine = self.host.session.machine();
            self.log.line(&format!(
                "session transition {} -> {} attempts={} error_class={} error={} serial_open={} video_started={} audio_started={}",
                self.last_state.label(),
                state.label(),
                machine.reconnect_attempts(),
                self.host.session
                    .last_error_class()
                    .map(|class| class.label())
                    .unwrap_or("-"),
                machine.last_error().unwrap_or("-"),
                self.host.session.serial_open(),
                self.host.session.video_started(),
                self.host.session.audio_started(),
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
        if state == SessionState::Ready && self.host.session.control_open() {
            if now.duration_since(self.last_status_poll_at) >= STATUS_INTERVAL {
                self.last_status_poll_at = now;
                let _ = self.host.poll_hdmi_status();
            }
            if !self.usb_mode_polled {
                self.usb_mode_polled = true;
                let _ = self.host.query_usb_mode();
            }
        }

        // 4. Fatal capture pipeline errors rebuild the video subsystem while
        //    the rest of the session stays up.
        if let Some(message) = self.host.restart_failed_video() {
            self.log.line(&format!(
                "video pipeline failed ({message}); restarting video"
            ));
        }

        // 5. Audio first-connect fade-in and manual volume/mute state.
        let now = Instant::now();
        if self.host.service_audio(now) {
            self.audio_muted = false;
        }

        if let Some(progress) = self.host.pump_injection(now) {
            let count = progress.total_chars.to_string();
            let notice = if progress.skipped_chars > 0 {
                let skipped = progress.skipped_chars.to_string();
                self.tf(
                    "paste.complete_skipped",
                    &[("count", count.as_str()), ("skipped", skipped.as_str())],
                )
            } else {
                self.tf("paste.complete", &[("count", count.as_str())])
            };
            self.notice = Some((notice, now + Duration::from_millis(1800)));
            self.log.line(&format!(
                "paste complete total={} skipped={} total_steps={} steps_sent={} layout={}",
                progress.total_chars,
                progress.skipped_chars,
                progress.total_steps,
                progress.steps_sent,
                self.host.session.backend().input().keyboard_layout_id(),
            ));
        }

        self.refresh_stats();
        let capturing_now = self
            .host
            .session
            .backend()
            .input()
            .snapshot()
            .capture
            .active;
        let popup_open = self.audio_popup_open
            || self.serial_popup_open
            || self.language_popup_open
            || self.keyboard_layout_popup_open
            || self.firmware_ui.is_open()
            || egui::Popup::is_any_open(ctx);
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
            self.language_popup_open = false;
            self.keyboard_layout_popup_open = false;
        }
        self.draw_status_bar(ctx);
        let firmware_info = FirmwareDeviceInfo {
            chip: self.host.session.backend().video_chip_kind(),
            chip_label: self.host.session.backend().chip_label().map(str::to_string),
            current_version: self.host.session.backend().firmware_numeric_label(),
            device: self.host.session.backend().control_device_info(),
        };
        let firmware_effects = self.firmware_ui.show(ctx, &self.i18n, &firmware_info);
        if firmware_effects.suspend_host {
            if !self.firmware_host_suspended {
                self.host.session.shutdown();
                self.firmware_host_suspended = true;
                self.log.line("session suspended for firmware operation");
            }
            self.firmware_ui.launch_pending_ms();
        }
        if firmware_effects.resume_host {
            self.resume_session_after_firmware();
        }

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
        // While the firmware tool window (or its closing click) is under the
        // pointer, all target input is paused: the window has text fields and
        // dialogs and must not type/click into the target.
        let pointer_over_firmware =
            pointer.is_some_and(|pos| self.firmware_ui.pointer_over_window(pos));
        let firmware_blocking = self.firmware_ui.is_open() || pointer_over_firmware;
        let input_ready = self.host.session.state() == SessionState::Ready
            && self.host.session.backend().input().connected()
            && !firmware_blocking;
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
            self.host.session.backend_mut().input_mut().handle_frame(
                &events,
                modifiers,
                focused,
                was_fullscreen || self.fullscreen,
                geometry,
                pointer,
            );
        }
        self.host
            .session
            .backend_mut()
            .input_mut()
            .sync_viewport(ctx);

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
}

impl eframe::App for PreviewApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.update_ui(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.firmware_ui.shutdown();
        self.host.session.shutdown();
        let state = self.host.session.state();
        let input_summary = self.host.session.backend().input().summary();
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

#[cfg(test)]
mod screenshot;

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
    fn frame_to_rgba_normalizes_bgra_and_rgb24_for_preview() {
        let mut scratch = Vec::new();
        let bgra = Frame::new(1, 1, 1, FrameFormat::Bgra8, vec![30, 20, 10, 255]);
        frame_to_rgba_into(
            bgra.format,
            &bgra.data,
            bgra.width,
            bgra.height,
            &mut scratch,
        )
        .expect("convert BGRA frame");
        assert_eq!(scratch, vec![10, 20, 30, 255]);

        frame_to_rgba_into(FrameFormat::Rgb24, &[1, 2, 3, 4, 5, 6], 2, 1, &mut scratch)
            .expect("convert RGB24 frame");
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
    fn localized_status_labels_map_to_current_catalog() {
        let en = Catalog::new(Language::En);
        let zh = Catalog::new(Language::Zh);
        assert_eq!(session_state_text(&en, SessionState::Ready), "ready");
        assert_eq!(session_state_text(&zh, SessionState::Ready), "就绪");
        assert_eq!(
            session_state_text(&zh, SessionState::Reconnecting),
            "正在重连"
        );
        assert_eq!(error_class_text(&en, ErrorClass::Unplugged), "unplugged");
        assert_eq!(error_class_text(&zh, ErrorClass::Unplugged), "已拔出");
        assert_eq!(
            pipeline_status_text(&en, &PipelineStatus::Streaming),
            "streaming"
        );
        assert_eq!(
            pipeline_status_text(&zh, &PipelineStatus::Streaming),
            "串流中"
        );
        assert_eq!(
            loopback_status_text(&en, &LoopbackStatus::Stopped),
            "stopped"
        );
        assert_eq!(
            loopback_status_text(&zh, &LoopbackStatus::Stopped),
            "已停止"
        );
    }

    #[test]
    fn localize_error_translates_outer_template_and_preserves_detail() {
        let en = Catalog::new(Language::En);
        let zh = Catalog::new(Language::Zh);

        // Unknown errors pass through unchanged.
        assert_eq!(localize_error(&zh, "some raw error"), "some raw error");

        // Exact matches.
        assert_eq!(
            localize_error(&en, "serial session is not open"),
            "serial session is not open"
        );
        assert_eq!(
            localize_error(&zh, "serial session is not open"),
            "串口会话未打开"
        );

        // `open clipboard: ...` must not be mistaken for `open <port>: ...`.
        assert_eq!(
            localize_error(&zh, "open clipboard: access denied"),
            "打开剪贴板失败：access denied"
        );
        assert_eq!(
            localize_error(&zh, "open /dev/cu.usbmodem1: permission denied"),
            "打开 /dev/cu.usbmodem1 失败：permission denied"
        );

        // Template matches keep the raw English detail as a placeholder.
        assert_eq!(
            localize_error(
                &zh,
                "clipboard has no typeable ASCII characters (3 skipped)"
            ),
            "剪贴板中没有可键入的 ASCII 字符（已跳过 3 个）"
        );
        assert_eq!(
            localize_error(&zh, "unsupported CH9329 baudrate 230400"),
            "不支持的 CH9329 波特率 230400"
        );
        assert_eq!(
            localize_error(&zh, "input send failed: timeout"),
            "输入发送失败：timeout"
        );
        assert_eq!(
            localize_error(&zh, "device dev-1 is no longer present"),
            "设备 dev-1 已不存在"
        );
        assert_eq!(
            localize_error(&zh, "device dev-1 has no video capture device"),
            "设备 dev-1 没有视频采集设备"
        );
        assert_eq!(
            localize_error(&zh, "pbpaste failed (exit 1)"),
            "pbpaste 执行失败（exit 1）"
        );
        assert_eq!(
            localize_error(&zh, "control init failed: busy"),
            "控制初始化失败：busy"
        );
    }

    #[test]
    fn pointer_policy_text_localizes_known_reasons() {
        let en = Catalog::new(Language::En);
        let zh = Catalog::new(Language::Zh);
        let reason = "Wayland pointer lock is unavailable; using absolute mode";
        assert_eq!(pointer_policy_text(&en, reason), reason);
        assert_eq!(
            pointer_policy_text(&zh, reason),
            "Wayland 指针锁定不可用，改用绝对模式"
        );
        // Unknown reasons are kept verbatim.
        assert_eq!(pointer_policy_text(&zh, "custom reason"), "custom reason");
    }

    #[test]
    fn paste_templates_interpolate_in_both_languages() {
        let zh = Catalog::new(Language::Zh);
        assert_eq!(
            zh.tf("paste.progress", &[("typed", "12"), ("total", "40")]),
            "已发送 12 / 40 个字符"
        );
        assert_eq!(
            zh.tf("paste.progress_skipped_suffix", &[("skipped", "2")]),
            " · 已跳过 2 个不支持的字符"
        );
        assert_eq!(
            zh.tf(
                "paste.complete_skipped",
                &[("count", "38"), ("skipped", "2")]
            ),
            "已粘贴 38 个字符（跳过 2 个）"
        );
        assert_eq!(
            zh.tf(
                "empty.reconnecting_subtitle_attempt",
                &[("attempts", "2"), ("max", "5")]
            ),
            "设备恢复后会话将自动继续。（第 2/5 次尝试）"
        );
    }

    #[test]
    fn every_state_enum_key_is_translated() {
        let en = Catalog::new(Language::En);
        let zh = Catalog::new(Language::Zh);
        for language in [Language::En, Language::Zh] {
            let catalog = if language == Language::En { &en } else { &zh };
            for state in [
                SessionState::Discovering,
                SessionState::Opening,
                SessionState::Initializing,
                SessionState::Ready,
                SessionState::Reconnecting,
                SessionState::Disconnected,
            ] {
                let text = session_state_text(catalog, state);
                assert!(!text.is_empty());
                assert_ne!(text, "state.session", "{language:?} missing {state:?}");
                assert!(
                    !text.starts_with("state."),
                    "{language:?} missing key for {state:?}"
                );
            }
            for class in [
                ErrorClass::Transient,
                ErrorClass::Unplugged,
                ErrorClass::Permission,
                ErrorClass::Unsupported,
            ] {
                let text = error_class_text(catalog, class);
                assert!(!text.is_empty());
                assert!(
                    !text.starts_with("state."),
                    "{language:?} missing key for {class:?}"
                );
            }
            for status in [
                PipelineStatus::Starting,
                PipelineStatus::Streaming,
                PipelineStatus::Disconnected,
                PipelineStatus::NoSignal,
                PipelineStatus::Failed("boom".to_string()),
                PipelineStatus::Stopped,
            ] {
                let text = pipeline_status_text(catalog, &status);
                assert!(!text.is_empty());
                assert!(
                    !text.starts_with("state."),
                    "{language:?} missing key for {status:?}"
                );
            }
            for status in [
                LoopbackStatus::Starting,
                LoopbackStatus::Streaming,
                LoopbackStatus::Reconnecting,
                LoopbackStatus::Stopped,
                LoopbackStatus::Failed("boom".to_string()),
            ] {
                let text = loopback_status_text(catalog, &status);
                assert!(!text.is_empty());
                assert!(
                    !text.starts_with("state."),
                    "{language:?} missing key for {status:?}"
                );
            }
            for generation in [
                Generation::MiniKvm,
                Generation::KvmGoGen3,
                Generation::V3,
                Generation::Unknown,
            ] {
                let text = generation_text(catalog, generation);
                assert!(!text.is_empty());
                assert!(
                    !text.starts_with("state."),
                    "{language:?} missing key for {generation:?}"
                );
            }
        }
        assert_eq!(generation_text(&zh, Generation::Unknown), "未知");
        assert_eq!(generation_text(&en, Generation::KvmGoGen3), "KVM-GO Gen3");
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

    #[test]
    fn keyboard_layout_resolution_prefers_cli_then_settings_then_default() {
        let catalog = LayoutCatalog::builtin();
        assert_eq!(
            resolve_keyboard_layout(Some("qwertz_de"), Some("azerty_fr"), &catalog),
            ("qwertz_de".to_string(), "cli")
        );
        assert_eq!(
            resolve_keyboard_layout(None, Some("azerty_fr"), &catalog),
            ("azerty_fr".to_string(), "settings")
        );
        assert_eq!(
            resolve_keyboard_layout(Some("  qwerty_uk  "), Some("azerty_fr"), &catalog),
            ("qwerty_uk".to_string(), "cli")
        );
        // Unknown ids are skipped in favour of the next source.
        assert_eq!(
            resolve_keyboard_layout(Some("does_not_exist"), Some("qwerty_uk"), &catalog),
            ("qwerty_uk".to_string(), "settings")
        );
        assert_eq!(
            resolve_keyboard_layout(Some("  "), Some("nope"), &catalog),
            ("qwerty_us".to_string(), "default")
        );
        assert_eq!(
            resolve_keyboard_layout(None, None, &catalog),
            ("qwerty_us".to_string(), "default")
        );

        // A catalog without qwerty_us falls back to its first layout.
        let mut custom = LayoutCatalog::empty();
        let layout = openterface_kvm_essential_input::parse_layout_json(
            "custom_only",
            r#"{ "name": "Custom Only", "key_map": { "Key_A": "0x04" } }"#,
        )
        .expect("parse custom layout");
        custom.insert(layout);
        assert_eq!(
            resolve_keyboard_layout(None, Some("qwertz_de"), &custom),
            ("custom_only".to_string(), "default")
        );
    }
}
