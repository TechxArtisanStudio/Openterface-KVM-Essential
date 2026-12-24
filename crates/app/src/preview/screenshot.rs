//! Headless integration screenshots for the `--preview` egui UI.
//!
//! These tests construct the real [`PreviewApp`], drive the real
//! [`SessionOrchestrator`] through simulated hardware states, run the real
//! egui layout/paint pass (including `preview_fonts::install` system font
//! fallback) and rasterize the resulting meshes in software to PNG files
//! under `<workspace>/target/ui-screenshots/`.
//!
//! No window, OpenGL context, serial port, camera or audio device is touched:
//! the backend uses the `cfg(test)` hooks in `preview_session.rs` and
//! `preview_input.rs`, and the poller is detached.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use eframe::egui;
use openterface_kvm_essential_audio::{LoopbackStats, LoopbackStatus};
use openterface_kvm_essential_core::{SerialChipKind, UsbMode, VideoChipKind, VideoInputStatus};
use openterface_kvm_essential_kvm::SessionState;
use openterface_kvm_essential_platform::{Generation, MatchedDevice, UsbDevice};
use openterface_kvm_essential_video::{
    Frame, FrameFormat, PipelineStatus, PixelFormat, VideoError, VideoFormat, VideoSource,
};

use super::*;
use crate::preview_session::RawSnapshot;

const SCREEN_W: usize = 1280;
const SCREEN_H: usize = 800;

// ---------------------------------------------------------------------------
// Software rasterizer
// ---------------------------------------------------------------------------

struct SoftTexture {
    size: [usize; 2],
    pixels: Vec<egui::Color32>,
}

struct SoftRenderer {
    width: usize,
    height: usize,
    textures: HashMap<egui::TextureId, SoftTexture>,
    options: HashMap<egui::TextureId, egui::TextureOptions>,
}

impl SoftRenderer {
    fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            textures: HashMap::new(),
            options: HashMap::new(),
        }
    }

    fn apply_delta(&mut self, delta: &mut egui::TexturesDelta) {
        for (id, image_delta) in delta.set.drain(..) {
            let egui::ImageData::Color(image) = image_delta.image;
            let size = image.size;
            match image_delta.pos {
                None => {
                    self.textures.insert(
                        id,
                        SoftTexture {
                            size,
                            pixels: image.pixels.clone(),
                        },
                    );
                }
                Some([x, y]) => {
                    let Some(texture) = self.textures.get_mut(&id) else {
                        continue;
                    };
                    for py in 0..size[1] {
                        for px in 0..size[0] {
                            let tx = x + px;
                            let ty = y + py;
                            if tx < texture.size[0] && ty < texture.size[1] {
                                let dst = ty * texture.size[0] + tx;
                                let src = py * size[0] + px;
                                if let (Some(dst), Some(src)) =
                                    (texture.pixels.get_mut(dst), image.pixels.get(src))
                                {
                                    *dst = *src;
                                }
                            }
                        }
                    }
                }
            }
            self.options.insert(id, image_delta.options);
        }
    }

    fn free_delta(&mut self, delta: &mut egui::TexturesDelta) {
        for id in delta.free.drain(..) {
            self.textures.remove(&id);
            self.options.remove(&id);
        }
    }

    /// Rasterize `primitives` over an opaque black canvas, matching
    /// `egui_glow`'s premultiplied sRGB color math and linear/nearest texture
    /// filtering.
    fn rasterize(&self, primitives: &[egui::epaint::ClippedPrimitive], ppp: f32) -> Vec<u8> {
        let w = self.width;
        let h = self.height;
        let mut framebuffer = vec![[0u8, 0, 0, 255]; w * h];

        for clipped in primitives {
            let egui::epaint::Primitive::Mesh(mesh) = &clipped.primitive else {
                continue;
            };
            let clip = clipped.clip_rect;
            let clip_x0 = (clip.min.x * ppp).floor().clamp(0.0, w as f32) as i32;
            let clip_x1 = (clip.max.x * ppp).ceil().clamp(0.0, w as f32) as i32;
            let clip_y0 = (clip.min.y * ppp).floor().clamp(0.0, h as f32) as i32;
            let clip_y1 = (clip.max.y * ppp).ceil().clamp(0.0, h as f32) as i32;
            if clip_x0 >= clip_x1 || clip_y0 >= clip_y1 {
                continue;
            }

            let texture = self.textures.get(&mesh.texture_id);
            let options = self
                .options
                .get(&mesh.texture_id)
                .copied()
                .unwrap_or(egui::TextureOptions::LINEAR);
            let linear = options.magnification == egui::TextureFilter::Linear
                || options.minification == egui::TextureFilter::Linear;

            for tri in mesh.indices.chunks_exact(3) {
                let (Some(&ia), Some(&ib), Some(&ic)) = (tri.first(), tri.get(1), tri.get(2))
                else {
                    continue;
                };
                let (Some(va), Some(vb), Some(vc)) = (
                    mesh.vertices.get(ia as usize),
                    mesh.vertices.get(ib as usize),
                    mesh.vertices.get(ic as usize),
                ) else {
                    continue;
                };
                let ax = va.pos.x * ppp;
                let ay = va.pos.y * ppp;
                let bx = vb.pos.x * ppp;
                let by = vb.pos.y * ppp;
                let cx = vc.pos.x * ppp;
                let cy = vc.pos.y * ppp;
                let denom = (by - cy) * (ax - cx) + (cx - bx) * (ay - cy);
                if denom.abs() < 1e-7 {
                    continue;
                }
                let min_x = ax.min(bx).min(cx).floor().max(clip_x0 as f32) as i32;
                let max_x = ax.max(bx).max(cx).ceil().min(clip_x1 as f32) as i32;
                let min_y = ay.min(by).min(cy).floor().max(clip_y0 as f32) as i32;
                let max_y = ay.max(by).max(cy).ceil().min(clip_y1 as f32) as i32;
                if min_x >= max_x || min_y >= max_y {
                    continue;
                }
                let ca = va.color.to_array();
                let cb = vb.color.to_array();
                let cc = vc.color.to_array();
                let inv_denom = 1.0 / denom;
                for py in min_y..max_y {
                    let fy = py as f32 + 0.5;
                    for px in min_x..max_x {
                        let fx = px as f32 + 0.5;
                        let l0 = ((by - cy) * (fx - cx) + (cx - bx) * (fy - cy)) * inv_denom;
                        let l1 = ((cy - ay) * (fx - cx) + (ax - cx) * (fy - cy)) * inv_denom;
                        let l2 = 1.0 - l0 - l1;
                        if l0 < -1e-4 || l1 < -1e-4 || l2 < -1e-4 {
                            continue;
                        }
                        let r = l0 * ca[0] as f32 + l1 * cb[0] as f32 + l2 * cc[0] as f32;
                        let g = l0 * ca[1] as f32 + l1 * cb[1] as f32 + l2 * cc[1] as f32;
                        let b = l0 * ca[2] as f32 + l1 * cb[2] as f32 + l2 * cc[2] as f32;
                        let a = l0 * ca[3] as f32 + l1 * cb[3] as f32 + l2 * cc[3] as f32;
                        let u = l0 * va.uv.x + l1 * vb.uv.x + l2 * vc.uv.x;
                        let v = l0 * va.uv.y + l1 * vb.uv.y + l2 * vc.uv.y;
                        let texel = match texture {
                            Some(texture) => texture.sample(u, v, linear),
                            None => [255.0, 255.0, 255.0, 255.0],
                        };
                        let sr = r * texel[0] / 255.0;
                        let sg = g * texel[1] / 255.0;
                        let sb = b * texel[2] / 255.0;
                        let sa = a * texel[3] / 255.0;
                        let keep = 1.0 - sa / 255.0;
                        let dst = &mut framebuffer[py as usize * w + px as usize];
                        dst[0] = (sr + dst[0] as f32 * keep).clamp(0.0, 255.0).round() as u8;
                        dst[1] = (sg + dst[1] as f32 * keep).clamp(0.0, 255.0).round() as u8;
                        dst[2] = (sb + dst[2] as f32 * keep).clamp(0.0, 255.0).round() as u8;
                        dst[3] = 255;
                    }
                }
            }
        }

        let mut bytes = Vec::with_capacity(w * h * 4);
        for pixel in framebuffer {
            bytes.extend_from_slice(&pixel);
        }
        bytes
    }
}

impl SoftTexture {
    fn at(&self, x: usize, y: usize) -> [f32; 4] {
        let [r, g, b, a] = self.pixels[y * self.size[0] + x].to_array();
        [r as f32, g as f32, b as f32, a as f32]
    }

    fn sample(&self, u: f32, v: f32, linear: bool) -> [f32; 4] {
        let w = self.size[0];
        let h = self.size[1];
        if w == 0 || h == 0 {
            return [255.0; 4];
        }
        let u = u.clamp(0.0, 1.0);
        let v = v.clamp(0.0, 1.0);
        if !linear {
            let x = ((u * w as f32).floor() as usize).min(w - 1);
            let y = ((v * h as f32).floor() as usize).min(h - 1);
            return self.at(x, y);
        }
        let x = (u * w as f32 - 0.5).clamp(0.0, (w - 1) as f32);
        let y = (v * h as f32 - 0.5).clamp(0.0, (h - 1) as f32);
        let x0 = x.floor() as usize;
        let y0 = y.floor() as usize;
        let x1 = (x0 + 1).min(w - 1);
        let y1 = (y0 + 1).min(h - 1);
        let fx = x - x0 as f32;
        let fy = y - y0 as f32;
        let c00 = self.at(x0, y0);
        let c10 = self.at(x1, y0);
        let c01 = self.at(x0, y1);
        let c11 = self.at(x1, y1);
        let mut out = [0.0f32; 4];
        for i in 0..4 {
            let top = c00[i] * (1.0 - fx) + c10[i] * fx;
            let bottom = c01[i] * (1.0 - fx) + c11[i] * fx;
            out[i] = top * (1.0 - fy) + bottom * fy;
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Synthetic video source
// ---------------------------------------------------------------------------

struct TestVideoSource {
    formats: Vec<VideoFormat>,
    active: Option<VideoFormat>,
    sequence: u64,
    base: Vec<u8>,
}

const TEST_VIDEO_W: u32 = 640;
const TEST_VIDEO_H: u32 = 360;

impl TestVideoSource {
    fn new(format: VideoFormat) -> Self {
        Self {
            formats: vec![format],
            active: None,
            sequence: 0,
            base: make_test_pattern(),
        }
    }
}

fn make_test_pattern() -> Vec<u8> {
    let w = TEST_VIDEO_W as usize;
    let h = TEST_VIDEO_H as usize;
    let mut data = vec![0u8; w * h * 4];
    for y in 0..h {
        let ty = y as f32 / (h - 1) as f32;
        for x in 0..w {
            let tx = x as f32 / (w - 1) as f32;
            // Dusk sky gradient.
            let mut r = 28.0 + 150.0 * ty.powf(1.6);
            let mut g = 42.0 + 70.0 * ty + 20.0 * (1.0 - tx);
            let mut b = 96.0 - 35.0 * ty + 30.0 * tx;

            // Sun disc.
            let sx = tx * w as f32 - 486.0;
            let sy = ty * h as f32 - 108.0;
            let dist = (sx * sx + sy * sy).sqrt();
            if dist < 52.0 {
                let edge = ((52.0 - dist) / 2.0).clamp(0.0, 1.0);
                r = r + (255.0 - r) * edge;
                g = g + (214.0 - g) * edge;
                b = b + (130.0 - b) * edge;
            }

            // Mountain silhouettes.
            let m1 = 250.0 - 95.0 * (tx * 3.1 + 0.3).sin().abs() - 25.0 * tx;
            let m2 = 286.0 - 60.0 * (tx * 5.3 + 1.7).sin().abs();
            if y as f32 > m1 {
                r *= 0.34;
                g *= 0.42;
                b *= 0.52;
            }
            if y as f32 > m2 {
                r *= 0.42;
                g *= 0.46;
                b *= 0.58;
            }

            // Color-bar strip along the top-left for easy capture checks.
            if y < 26 && x < 360 {
                let idx = (x / 72) % 6;
                let colors = [
                    [238, 70, 70],
                    [245, 166, 66],
                    [242, 220, 82],
                    [82, 204, 120],
                    [70, 150, 232],
                    [170, 110, 230],
                ];
                [r, g, b] = [
                    colors[idx][0] as f32,
                    colors[idx][1] as f32,
                    colors[idx][2] as f32,
                ];
            }

            // Bottom mock desktop panel.
            if y > 292 {
                r = 18.0 + 12.0 * tx;
                g = 22.0 + 10.0 * tx;
                b = 34.0 + 18.0 * tx;
            }

            let base = (y * w + x) * 4;
            data[base] = r.clamp(0.0, 255.0) as u8;
            data[base + 1] = g.clamp(0.0, 255.0) as u8;
            data[base + 2] = b.clamp(0.0, 255.0) as u8;
            data[base + 3] = 255;
        }
    }
    data
}

impl VideoSource for TestVideoSource {
    fn formats(&self) -> &[VideoFormat] {
        &self.formats
    }

    fn start(&mut self, format: VideoFormat) -> Result<(), VideoError> {
        if !self.formats.contains(&format) {
            return Err(VideoError::UnsupportedFormat);
        }
        self.active = Some(format);
        Ok(())
    }

    fn stop(&mut self) {
        self.active = None;
    }

    fn next_frame(&mut self, _timeout: Duration) -> Result<Frame, VideoError> {
        let _format = self.active.ok_or(VideoError::NotStarted)?;
        // Throttle to roughly 30 fps so tests do not burn CPU.
        std::thread::sleep(Duration::from_millis(28));
        let sequence = self.sequence;
        self.sequence += 1;
        let w = TEST_VIDEO_W as usize;
        let mut data = self.base.clone();
        // Moving playhead block in the bottom strip proves frames update.
        let block_x = (sequence as usize * 23) % (w - 40);
        for y in 305..340 {
            for x in block_x..block_x + 28 {
                let base = (y * w + x) * 4;
                data[base] = 250;
                data[base + 1] = 244;
                data[base + 2] = 236;
                data[base + 3] = 255;
            }
        }
        Ok(Frame::new(
            sequence,
            TEST_VIDEO_W,
            TEST_VIDEO_H,
            FrameFormat::Rgba8,
            data,
        ))
    }

    fn is_running(&self) -> bool {
        self.active.is_some()
    }
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

fn usb_node(vendor_id: u16, product_id: u16, name: &str, location: &str) -> UsbDevice {
    UsbDevice {
        vendor_id,
        product_id,
        name: name.to_string(),
        manufacturer: "Openterface".to_string(),
        serial_number: String::new(),
        location: location.to_string(),
        backend: "test".to_string(),
    }
}

fn matched_gen3(camera: &str, device_id: &str) -> MatchedDevice {
    MatchedDevice {
        generation: Generation::KvmGoGen3,
        profile: "kvm-go-gen3".to_string(),
        video_profile: Some("ms2130s-video".to_string()),
        serial_profile: Some("kvm-go-gen3".to_string()),
        device_id: device_id.to_string(),
        video_node: Some(usb_node(0x345F, 0x2132, "USB3 Video", "00200000")),
        serial_node: Some(usb_node(0x1A86, 0xFE0C, "Openterface Host", "00120000")),
        hid_path: Some("345f:2132@00200000".to_string()),
        serial_path: Some("/dev/cu.usbmodem02615C0D11011".to_string()),
        camera_path: Some(camera.to_string()),
        serial_chip: Some(SerialChipKind::Ch9329),
        video_chip: VideoChipKind::Ms2130s,
        protocol_flags: 0x6,
        interface_flags: 0,
        default_baudrate: 9600,
        capabilities: 0x1FFF,
    }
}

fn matched_mini(camera: &str, device_id: &str) -> MatchedDevice {
    let mut device = matched_gen3(camera, device_id);
    device.generation = Generation::MiniKvm;
    device.profile = "mini-kvm".to_string();
    device.video_profile = Some("ms2109-video".to_string());
    device.serial_profile = Some("mini-kvm".to_string());
    device.video_node = Some(usb_node(0x534D, 0x2109, "USB Video", "00110000"));
    device.serial_node = Some(usb_node(0x1A86, 0x7523, "Openterface Mini-KVM", "00120000"));
    device.hid_path = Some("534d:2109@00110000".to_string());
    device.serial_path = Some("/dev/cu.usbserial-110".to_string());
    device.video_chip = VideoChipKind::Ms2109;
    device
}

fn matched_v3(camera: &str, device_id: &str) -> MatchedDevice {
    let mut device = matched_gen3(camera, device_id);
    device.generation = Generation::V3;
    device.profile = "v3".to_string();
    device.video_profile = Some("ms2109s-video".to_string());
    device.serial_profile = None;
    device.video_node = Some(usb_node(0x345F, 0x2109, "openterface", "03110000"));
    device.serial_node = None;
    device.hid_path = Some("345f:2109@03110000".to_string());
    device.serial_path = None;
    device.serial_chip = None;
    device.video_chip = VideoChipKind::Ms2109s;
    device.protocol_flags = 0x4;
    device.capabilities = 0x1B80;
    device
}

fn test_prepared(camera: &str) -> PreviewSource {
    let format = VideoFormat::new(TEST_VIDEO_W, TEST_VIDEO_H, 30_000, PixelFormat::Bgra);
    PreviewSource {
        source: Box::new(TestVideoSource::new(format)),
        format,
        device_unique_id: camera.to_string(),
        selection_reason: "test:matched".to_string(),
    }
}

struct Fixture {
    ctx: egui::Context,
    app: PreviewApp,
    renderer: SoftRenderer,
    time: f64,
}

impl Fixture {
    fn new(
        language: Language,
        settings: PreviewSettings,
        matched: Vec<MatchedDevice>,
        audio: bool,
        hdmi: Option<VideoInputStatus>,
    ) -> Self {
        let ctx = egui::Context::default();
        let camera = "0x200000345f2132";
        let startup = PreviewStartup {
            prepared: test_prepared(camera),
            log_path: None,
            language: Some(LanguagePreference::Fixed(language)),
            keyboard_layout: None,
            settings,
            system_language: Some(Language::En),
            user_layouts_dir: None,
            poller: Some(DiscoveryPoller::detached()),
            persist_settings: false,
        };
        let mut app = PreviewApp::build(&ctx, startup);
        {
            let backend = app.host.session.backend_mut();
            backend.enable_test_hardware();
            backend.set_test_audio_available(audio);
            if audio {
                backend.set_test_audio_stats(Some(LoopbackStats {
                    status: LoopbackStatus::Streaming,
                    frames_read: 582_400,
                    samples_read: 582_400,
                    chunks_processed: 1213,
                    samples_written: 582_400,
                    frames_written: 582_400,
                    timeouts: 0,
                    underruns: 0,
                    output_peak: 3_284,
                    volume: 0.8,
                    muted: false,
                    ..LoopbackStats::default()
                }));
            }
            if let Some(status) = hdmi {
                backend.set_test_hdmi_status(status);
            }
            backend.update_discovery(&RawSnapshot {
                matched: matched.clone(),
                audio_keys: if audio {
                    vec!["test-audio-input".to_string()]
                } else {
                    Vec::new()
                },
                collected_at: Instant::now(),
            });
        }
        app.host.latest_snapshot = Some(RawSnapshot {
            matched,
            audio_keys: if audio {
                vec!["test-audio-input".to_string()]
            } else {
                Vec::new()
            },
            collected_at: Instant::now(),
        });
        // Prime the orchestrator: first poll starts the debounce window, the
        // second commits it after the OS debounce window and opens the session.
        // Linux uses a longer debounce (1.5 s) than macOS/Windows (400 ms).
        let debounce = Duration::from_millis(app.host.session.config().debounce_for_current_os());
        let t0 = Instant::now();
        let presence = app.host.session.backend().presence();
        app.host.session.poll(t0, presence.clone());
        app.host
            .session
            .poll(t0 + debounce + Duration::from_millis(100), presence);
        Self {
            ctx,
            app,
            renderer: SoftRenderer::new(SCREEN_W, SCREEN_H),
            time: 0.0,
        }
    }

    fn raw_input(&mut self) -> egui::RawInput {
        self.time += 1.0 / 60.0;
        egui::RawInput {
            viewport_id: egui::ViewportId::ROOT,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(SCREEN_W as f32, SCREEN_H as f32),
            )),
            max_texture_side: Some(8192),
            time: Some(self.time),
            ..Default::default()
        }
    }

    fn render(&mut self) -> Vec<u8> {
        let raw = self.raw_input();
        let ctx = self.ctx.clone();
        let app = &mut self.app;
        let full = ctx.run(raw, |ctx| {
            app.update_ui(ctx);
        });
        let mut textures_delta = full.textures_delta;
        let ppp = full.pixels_per_point;
        self.renderer.apply_delta(&mut textures_delta);
        let primitives = ctx.tessellate(full.shapes, ppp);
        let bytes = self.renderer.rasterize(&primitives, ppp);
        self.renderer.free_delta(&mut textures_delta);
        bytes
    }

    /// Layout-only frame: updates egui state and texture atlases without
    /// rasterizing, used to let freshly opened `Area`s settle.
    fn warm(&mut self) {
        let raw = self.raw_input();
        let ctx = self.ctx.clone();
        let app = &mut self.app;
        let full = ctx.run(raw, |ctx| {
            app.update_ui(ctx);
        });
        let mut textures_delta = full.textures_delta;
        self.renderer.apply_delta(&mut textures_delta);
        self.renderer.free_delta(&mut textures_delta);
    }

    fn shot(&mut self, name: &str) -> PathBuf {
        // egui `Area`s (popup menus / paste overlay) only emit geometry from
        // the frame after they are first laid out and then fade in over
        // `animation_time`, so warm up and jump past the fade.
        self.warm();
        self.time += 1.0;
        let bytes = self.render();
        assert_eq!(bytes.len(), SCREEN_W * SCREEN_H * 4);
        let dir = output_dir();
        std::fs::create_dir_all(&dir).expect("create screenshot output directory");
        let path = dir.join(format!("{name}.png"));
        let image = image::RgbaImage::from_raw(SCREEN_W as u32, SCREEN_H as u32, bytes)
            .expect("framebuffer size matches image dimensions");
        image.save(&path).expect("save screenshot PNG");
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.app.host.session.shutdown();
    }
}

fn output_dir() -> PathBuf {
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(std::path::Path::parent)
        .unwrap_or(manifest)
        .join("target")
        .join("ui-screenshots")
}

fn default_settings() -> PreviewSettings {
    PreviewSettings {
        ch9329_baudrate: None,
        ui_language: None,
        keyboard_layout: Some("qwertz_de".to_string()),
        screenshot_dir: None,
    }
}

fn hdmi_1080p() -> VideoInputStatus {
    VideoInputStatus {
        hdmi_connected: true,
        width: 1920,
        height: 1080,
        fps_milli: 60_000,
        pixel_clock_khz: 148_500,
    }
}

fn configure_ready_fixture(fixture: &mut Fixture) {
    assert_eq!(
        fixture.app.host.session.state(),
        SessionState::Ready,
        "simulated hardware should reach Ready"
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let streaming = fixture
            .app
            .host
            .session
            .backend()
            .pipeline()
            .is_some_and(|pipeline| {
                pipeline.slot_stats().published > 0
                    && matches!(pipeline.status(), PipelineStatus::Streaming)
            });
        if streaming {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "capture pipeline did not deliver frames"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    fixture.app.last_stats_at = Instant::now() - Duration::from_millis(500);
}

#[test]
fn render_preview_ui_screenshots() {
    let languages = [
        Language::En,
        Language::Zh,
        Language::Ja,
        Language::Ko,
        Language::De,
        Language::Fr,
        Language::Es,
        Language::It,
        Language::Pt,
        Language::Ru,
        Language::Da,
        Language::Sv,
        Language::Ro,
    ];

    for language in languages {
        let code = language.code();
        let mut fixture = Fixture::new(
            language,
            default_settings(),
            vec![matched_gen3("0x200000345f2132", "345f:2132@00200000")],
            true,
            Some(hdmi_1080p()),
        );
        configure_ready_fixture(&mut fixture);

        // Warm-up frame establishes layout, font atlas and toolbar anchors.
        fixture.render();
        assert!(fixture.app.frames_shown > 0);
        assert!(fixture.app.test_anchors.audio.is_some());
        assert!(fixture.app.test_anchors.serial.is_some());
        assert!(fixture.app.test_anchors.language.is_some());
        assert!(fixture.app.test_anchors.layout.is_some());

        fixture.app.diagnostics_open = true;
        let path = fixture.shot(&format!("{code}_main"));
        assert!(path.exists());

        fixture.app.diagnostics_open = false;

        fixture.app.audio_popup_open = true;
        fixture.app.audio_popup_anchor = fixture.app.test_anchors.audio;
        fixture.shot(&format!("{code}_audio_popup"));
        assert!(fixture.app.audio_popup_open);

        fixture.app.audio_popup_open = false;
        fixture.app.serial_popup_open = true;
        fixture.app.serial_popup_anchor = fixture.app.test_anchors.serial;
        fixture.shot(&format!("{code}_serial_popup"));
        assert!(fixture.app.serial_popup_open);

        fixture.app.serial_popup_open = false;
        fixture.app.language_popup_open = true;
        fixture.app.language_popup_anchor = fixture.app.test_anchors.language;
        fixture.shot(&format!("{code}_language_popup"));
        assert!(fixture.app.language_popup_open);

        fixture.app.language_popup_open = false;
        fixture.app.keyboard_layout_popup_open = true;
        fixture.app.keyboard_layout_popup_anchor = fixture.app.test_anchors.layout;
        fixture.shot(&format!("{code}_layout_popup"));
        assert!(fixture.app.keyboard_layout_popup_open);

        fixture.app.keyboard_layout_popup_open = false;
        let started = fixture
            .app
            .host
            .session
            .backend_mut()
            .input_mut()
            .test_start_paste(
                "Hello Openterface KVM! Café naïve 12345 — paste test.",
                Instant::now(),
            );
        assert!(started);
        fixture.shot(&format!("{code}_paste"));
        assert!(fixture
            .app
            .host
            .session
            .backend()
            .input()
            .paste_progress()
            .is_some());
    }
}

#[test]
fn render_firmware_tool_screenshots() {
    for language in [Language::En, Language::Zh] {
        let code = language.code();
        let mut fixture = Fixture::new(
            language,
            default_settings(),
            vec![matched_gen3("0x200000345f2132", "345f:2132@00200000")],
            true,
            Some(hdmi_1080p()),
        );
        configure_ready_fixture(&mut fixture);
        fixture.render();

        fixture.app.firmware_ui.open_wch_for_test();
        let path = fixture.shot(&format!("{code}_firmware_wch"));
        assert!(path.exists());

        let backend = fixture.app.host.session.backend();
        let info = crate::firmware::ui::FirmwareDeviceInfo {
            chip: backend.video_chip_kind(),
            chip_label: backend.chip_label().map(str::to_string),
            current_version: backend.firmware_numeric_label(),
            device: backend.control_device_info(),
        };
        fixture.app.firmware_ui.open_ms_for_test(&info);
        let path = fixture.shot(&format!("{code}_firmware_ms"));
        assert!(path.exists());
        assert!(!fixture.app.firmware_host_suspended);
    }
}

/// Drive the ready fixture into `Reconnecting` with one failed retry attempt.
fn drive_reconnecting(fixture: &mut Fixture) -> Instant {
    let matched = fixture
        .app
        .host
        .latest_snapshot
        .as_ref()
        .map(|snapshot| snapshot.matched.clone())
        .unwrap_or_default();
    fixture
        .app
        .host
        .session
        .backend_mut()
        .set_test_open_failures(Some("simulated serial open failure"), None);

    // Device disappears: the debounced presence commit moves the session to
    // Reconnecting and schedules the first retry. Timings follow the host
    // OS debounce (400 ms on macOS/Windows, 1.5 s on Linux).
    let config = fixture.app.host.session.config();
    let debounce = Duration::from_millis(config.debounce_for_current_os());
    let reconnect_interval = Duration::from_millis(config.reconnect_interval_ms);
    let absent = RawSnapshot {
        matched: Vec::new(),
        audio_keys: Vec::new(),
        collected_at: Instant::now(),
    };
    fixture
        .app
        .host
        .session
        .backend_mut()
        .update_discovery(&absent);
    let t0 = Instant::now();
    let absent_presence = fixture.app.host.session.backend().presence();
    fixture.app.host.session.poll(t0, absent_presence.clone());
    let loss_committed = t0 + debounce + Duration::from_millis(20);
    fixture
        .app
        .host
        .session
        .poll(loss_committed, absent_presence);
    assert_eq!(
        fixture.app.host.session.state(),
        SessionState::Reconnecting,
        "device loss should enter Reconnecting"
    );

    // Device comes back while the transport reopen keeps failing: the retry
    // cycle starts counting failed attempts.
    let restored = RawSnapshot {
        matched,
        audio_keys: vec!["test-audio-input".to_string()],
        collected_at: Instant::now(),
    };
    fixture
        .app
        .host
        .session
        .backend_mut()
        .update_discovery(&restored);
    fixture.app.host.latest_snapshot = Some(restored);
    let present = fixture.app.host.session.backend().presence();
    let observed = loss_committed + Duration::from_millis(10);
    fixture.app.host.session.poll(observed, present.clone());
    let restored_committed = observed + debounce + Duration::from_millis(10);
    fixture.app.host.session.poll(restored_committed, present);
    // On Linux the debounce (1.5 s) outlasts the reconnect interval (1 s), so
    // committing the restored device already triggers the first retry. Elsewhere
    // the retry is due after the interval and driven explicitly with `tick`.
    let first_retry_at = if fixture.app.host.session.machine().reconnect_attempts() == 0 {
        let due = loss_committed + reconnect_interval + Duration::from_millis(20);
        fixture.app.host.session.tick(due);
        due
    } else {
        restored_committed
    };
    assert_eq!(
        fixture.app.host.session.state(),
        SessionState::Reconnecting,
        "failed reopen should stay in Reconnecting"
    );
    assert_eq!(fixture.app.host.session.machine().reconnect_attempts(), 1);
    first_retry_at + reconnect_interval
}

#[test]
fn hardware_switch_from_kvm_go_to_v3_keeps_session_alive() {
    let mut fixture = Fixture::new(
        Language::En,
        default_settings(),
        vec![matched_gen3("0x200000345f2132", "345f:2132@00200000")],
        true,
        Some(hdmi_1080p()),
    );
    configure_ready_fixture(&mut fixture);
    fixture.render();
    assert_eq!(fixture.app.host.session.state(), SessionState::Ready);
    assert_eq!(
        fixture.app.host.session.backend().video_chip_kind(),
        VideoChipKind::Ms2130s
    );

    // Open the MS firmware page for the KVM-GO chip before the swap.
    let info = {
        let backend = fixture.app.host.session.backend();
        crate::firmware::ui::FirmwareDeviceInfo {
            chip: backend.video_chip_kind(),
            chip_label: backend.chip_label().map(str::to_string),
            current_version: backend.firmware_numeric_label(),
            device: backend.control_device_info(),
        }
    };
    fixture.app.firmware_ui.open_ms_for_test(&info);
    fixture.render();

    // Hardware swapped from KVM-GO Gen3 (MS2130S, 345f:2132) to the V3 board
    // (MS2109S, 345f:2109) which has no serial node and only portrait NV12
    // camera modes.
    let raw = RawSnapshot {
        matched: vec![matched_v3("0x3110000345f2109", "345f:2109@03110000")],
        audio_keys: Vec::new(),
        collected_at: Instant::now(),
    };
    fixture.app.host.poller.inject(raw);
    fixture.render();
    assert_eq!(
        fixture.app.host.session.backend().generation(),
        Generation::V3
    );
    assert_eq!(
        fixture.app.host.session.backend().video_chip_kind(),
        VideoChipKind::Ms2109s
    );
    assert_eq!(
        fixture.app.host.session.backend().chip_label(),
        Some("MS2109S")
    );
    assert_eq!(
        fixture.app.host.session.backend().device_unique_id(),
        "0x3110000345f2109"
    );

    // Commit the hot-plug debounce and let the session come back up on V3.
    let debounce =
        Duration::from_millis(fixture.app.host.session.config().debounce_for_current_os());
    fixture
        .app
        .host
        .tick(Instant::now() + debounce + Duration::from_millis(100));
    fixture.render();
    assert_eq!(
        fixture.app.host.session.state(),
        SessionState::Ready,
        "V3 session should become Ready after the swap"
    );
    assert_eq!(
        fixture.app.host.session.backend().chip_label(),
        Some("MS2109S")
    );
    assert_eq!(
        fixture.app.host.session.backend().target_device_id(),
        Some("345f:2109@03110000")
    );
    assert!(!fixture.app.firmware_host_suspended);
}

#[test]
fn render_preview_ui_state_screenshots() {
    // Extra UI states for a representative set of scripts/lengths: Latin,
    // CJK, Cyrillic and the longest Latin translations.
    let languages = [
        Language::En,
        Language::Zh,
        Language::Ja,
        Language::De,
        Language::Ru,
    ];

    for language in languages {
        let code = language.code();

        // No device discovered: localized empty state (English keeps the
        // bundled artwork).
        let mut fixture = Fixture::new(language, default_settings(), Vec::new(), false, None);
        assert_eq!(fixture.app.host.session.state(), SessionState::Discovering);
        fixture.shot(&format!("{code}_empty"));

        // Reconnecting banner with attempt counter.
        let mut fixture = Fixture::new(
            language,
            default_settings(),
            vec![matched_gen3("0x200000345f2132", "345f:2132@00200000")],
            true,
            Some(hdmi_1080p()),
        );
        configure_ready_fixture(&mut fixture);
        let mut now = drive_reconnecting(&mut fixture);
        fixture.shot(&format!("{code}_reconnecting"));

        // Retry budget exhausted: terminal Disconnected state with retry CTA.
        for _ in 0..16 {
            if fixture.app.host.session.state() == SessionState::Disconnected {
                break;
            }
            now += Duration::from_millis(1100);
            fixture.app.host.session.tick(now);
        }
        assert_eq!(
            fixture.app.host.session.state(),
            SessionState::Disconnected,
            "reconnect attempts should be exhausted"
        );
        fixture.shot(&format!("{code}_disconnected"));

        // Two matched devices: toolbar gains the device selector; USB role is
        // reported as Target; fullscreen overlay toolbar; active pointer capture.
        let mut fixture = Fixture::new(
            language,
            default_settings(),
            vec![
                matched_gen3("0x200000345f2132", "345f:2132@00200000"),
                matched_mini("0x200000534d2109", "534d:2109@00110000"),
            ],
            true,
            Some(hdmi_1080p()),
        );
        configure_ready_fixture(&mut fixture);
        assert!(fixture.app.host.session.backend().devices().len() >= 2);
        fixture.shot(&format!("{code}_devices"));

        fixture
            .app
            .host
            .session
            .backend_mut()
            .set_test_usb_mode(UsbMode::Target);
        fixture.app.usb_mode_polled = false;
        fixture.shot(&format!("{code}_usb_target"));
        assert_eq!(
            fixture.app.host.session.backend().usb_mode(),
            Some(UsbMode::Target)
        );

        fixture.app.fullscreen = true;
        fixture.app.fullscreen_toolbar.visible = true;
        fixture.shot(&format!("{code}_fullscreen"));
        fixture.app.fullscreen = false;

        let _ = fixture
            .app
            .host
            .session
            .backend_mut()
            .input_mut()
            .set_capture(true);
        assert!(
            fixture
                .app
                .host
                .session
                .backend()
                .input()
                .snapshot()
                .capture
                .active
        );
        fixture.shot(&format!("{code}_capture"));
    }
}
