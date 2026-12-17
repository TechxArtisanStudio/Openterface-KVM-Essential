//! egui preview window for the `--preview` command (macOS, Phase 3).
//!
//! The capture pipeline runs on its own thread and only the latest frame is
//! consumed each repaint. Frames are uploaded as an RGBA texture and drawn with
//! aspect-preserving letterboxing; `F10`/`F11` toggles fullscreen.

use std::time::{Duration, Instant};

use eframe::egui;
use openterface_video::{
    letterbox, CapturePipeline, Frame, FrameFormat, PipelineOptions, PipelineStatus, VideoFormat,
};

use crate::video::{map_video_error, PreviewSource};

const FRAME_TIMEOUT: Duration = Duration::from_millis(100);
const RECONNECT_DELAY: Duration = Duration::from_millis(150);
const NO_SIGNAL_AFTER_TIMEOUTS: u32 = 10;
const REPAINT_INTERVAL: Duration = Duration::from_millis(8);
const STATS_INTERVAL: Duration = Duration::from_millis(200);

pub fn run(prepared: PreviewSource) -> Result<(), String> {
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
        Box::new(move |cc| Ok(Box::new(PreviewApp::new(cc, prepared)))),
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
}

impl PreviewApp {
    fn new(cc: &eframe::CreationContext<'_>, prepared: PreviewSource) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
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
            last_stats_at: Instant::now(),
            fullscreen: false,
            frames_shown: 0,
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
        let options = egui::TextureOptions::LINEAR;
        match &mut self.texture {
            Some(texture) => texture.set(image, options),
            None => {
                self.texture = Some(ctx.load_texture("openterface-video-frame", image, options));
            }
        }
        self.frame_size = Some([width, height]);
        self.frame_format = Some(frame.format);
        self.frames_shown += 1;
    }

    fn refresh_stats(&mut self) {
        if self.last_stats_at.elapsed() < STATS_INTERVAL {
            return;
        }
        self.last_stats_at = Instant::now();
        let Some(pipeline) = self.pipeline.as_ref() else {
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
        };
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
                    if ui.button(label).clicked() {
                        self.toggle_fullscreen(ctx);
                    }
                    if !self.selection_reason.is_empty() {
                        ui.label(format!("selected: {}", self.selection_reason));
                    }
                });
            });
        });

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
                        ui.label(format!("frame: {width}x{height} {format:?}"));
                    }
                    _ => {
                        ui.label("frame: waiting");
                    }
                }
                ui.separator();
                if let Some(last) = self.stats.last_wait_ms {
                    ui.label(format!("last frame wait: {last:.1} ms"));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label("F10/F11: fullscreen  Esc: exit fullscreen");
                });
            });
        });
    }

    fn draw_video(&self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(egui::Color32::BLACK))
            .show(ctx, |ui| {
                let available = ui.available_size();
                let (rect, _response) = ui.allocate_exact_size(available, egui::Sense::hover());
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
        let toggle_requested = ctx
            .input(|input| input.key_pressed(egui::Key::F10) || input.key_pressed(egui::Key::F11));
        if toggle_requested {
            self.toggle_fullscreen(ctx);
        }
        if self.fullscreen && ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.toggle_fullscreen(ctx);
        }

        self.consume_latest_frame(ctx);
        self.refresh_stats();
        self.draw_status_bar(ctx);
        self.draw_video(ctx);

        ctx.request_repaint_after(REPAINT_INTERVAL);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(pipeline) = self.pipeline.as_mut() {
            pipeline.stop();
        }
    }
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
}
