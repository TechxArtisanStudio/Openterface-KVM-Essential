//! Visual theme and small widget toolkit for the egui preview window.
//!
//! The look mirrors the Openterface macOS app: a neutral dark chrome with the
//! system-blue accent, compact single-row toolbar, SF-Symbol-like vector icons
//! and two-line metadata blocks (resolution / serial). Everything the toolbar
//! and overlays need is centralized here: palette, widget states, status
//! pills, buttons, segmented chips, the Host/Target toggle switch, and the
//! icon painter used for both 15 px toolbar glyphs and large overlay icons.

use eframe::egui::{
    self, Color32, CornerRadius, FontId, Pos2, Rect, Response, RichText, Sense, Shape, Stroke,
    StrokeKind,
};

/// Dark macOS-like palette: neutral gray chrome with the system accent colors.
pub mod palette {
    use eframe::egui::Color32;

    /// Deepest background (video letterbox area).
    pub const BG_DEEP: Color32 = Color32::from_rgb(10, 10, 11);
    /// Toolbar background.
    pub const BG_PANEL: Color32 = Color32::from_rgb(30, 30, 32);
    /// Slightly recessed background (diagnostics drawer).
    pub const BG_PANEL_ALT: Color32 = Color32::from_rgb(23, 23, 25);
    /// Default interactive control fill.
    pub const BG_ELEVATED: Color32 = Color32::from_rgb(48, 48, 52);
    /// Hovered / active interactive fill.
    pub const BG_HOVER: Color32 = Color32::from_rgb(64, 64, 68);
    /// Subtle border.
    pub const BORDER: Color32 = Color32::from_rgb(58, 58, 62);
    /// Stronger border (hover / emphasis).
    pub const BORDER_STRONG: Color32 = Color32::from_rgb(92, 92, 96);
    /// Primary text.
    pub const TEXT: Color32 = Color32::from_rgb(242, 242, 245);
    /// Secondary text.
    pub const TEXT_MUTED: Color32 = Color32::from_rgb(168, 168, 174);
    /// Tertiary / hint text.
    pub const TEXT_FAINT: Color32 = Color32::from_rgb(112, 112, 118);
    /// Brand accent (macOS system blue, dark appearance).
    pub const ACCENT: Color32 = Color32::from_rgb(10, 132, 255);
    /// Brighter accent for text / strokes on dark backgrounds.
    pub const ACCENT_BRIGHT: Color32 = Color32::from_rgb(74, 158, 255);
    /// Text/icon color placed on an accent fill.
    pub const ON_ACCENT: Color32 = Color32::from_rgb(255, 255, 255);
    /// Success / streaming / connected (the macOS app's connection green).
    pub const SUCCESS: Color32 = Color32::from_rgb(124, 205, 124);
    /// Warning / reconnecting / no signal.
    pub const WARNING: Color32 = Color32::from_rgb(255, 159, 10);
    /// Error / disconnected.
    pub const DANGER: Color32 = Color32::from_rgb(255, 69, 58);
}

/// Apply the preview theme to the egui context.
pub fn install(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = palette::BG_PANEL;
    visuals.window_fill = palette::BG_PANEL;
    visuals.window_stroke = Stroke::new(1.0_f32, palette::BORDER);
    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.menu_corner_radius = CornerRadius::same(8);
    visuals.extreme_bg_color = palette::BG_DEEP;
    visuals.faint_bg_color = palette::BG_PANEL_ALT;
    visuals.code_bg_color = palette::BG_PANEL_ALT;
    visuals.hyperlink_color = palette::ACCENT_BRIGHT;
    visuals.warn_fg_color = palette::WARNING;
    visuals.error_fg_color = palette::DANGER;
    visuals.slider_trailing_fill = true;
    visuals.selection.bg_fill = tint(palette::ACCENT, 96);
    visuals.selection.stroke = Stroke::new(1.0_f32, palette::ACCENT_BRIGHT);

    let radius = CornerRadius::same(6);
    let widgets = &mut visuals.widgets;

    widgets.noninteractive.bg_fill = palette::BG_PANEL;
    widgets.noninteractive.weak_bg_fill = palette::BG_PANEL;
    widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, palette::BORDER);
    widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, palette::TEXT);
    widgets.noninteractive.corner_radius = radius;
    widgets.noninteractive.expansion = 0.0;

    widgets.inactive.bg_fill = palette::BG_ELEVATED;
    widgets.inactive.weak_bg_fill = palette::BG_ELEVATED;
    widgets.inactive.bg_stroke = Stroke::new(1.0_f32, palette::BORDER);
    widgets.inactive.fg_stroke = Stroke::new(1.0_f32, palette::TEXT);
    widgets.inactive.corner_radius = radius;
    widgets.inactive.expansion = 0.0;

    widgets.hovered.bg_fill = palette::BG_HOVER;
    widgets.hovered.weak_bg_fill = palette::BG_HOVER;
    widgets.hovered.bg_stroke = Stroke::new(1.0_f32, palette::BORDER_STRONG);
    widgets.hovered.fg_stroke = Stroke::new(1.5_f32, palette::TEXT);
    widgets.hovered.corner_radius = radius;
    widgets.hovered.expansion = 0.0;

    widgets.active.bg_fill = palette::BG_HOVER;
    widgets.active.weak_bg_fill = palette::BG_HOVER;
    widgets.active.bg_stroke = Stroke::new(1.0_f32, palette::ACCENT);
    widgets.active.fg_stroke = Stroke::new(1.5_f32, palette::TEXT);
    widgets.active.corner_radius = radius;
    widgets.active.expansion = 0.0;

    widgets.open.bg_fill = palette::BG_HOVER;
    widgets.open.weak_bg_fill = palette::BG_HOVER;
    widgets.open.bg_stroke = Stroke::new(1.0_f32, palette::BORDER_STRONG);
    widgets.open.fg_stroke = Stroke::new(1.0_f32, palette::TEXT);
    widgets.open.corner_radius = radius;
    widgets.open.expansion = 0.0;

    let mut style = (*ctx.style()).clone();
    style.visuals = visuals;
    style.spacing.item_spacing = egui::vec2(6.0, 4.0);
    style.spacing.button_padding = egui::vec2(9.0, 4.0);
    style.spacing.interact_size = egui::vec2(32.0, 24.0);
    style.spacing.slider_width = 120.0;
    style.spacing.combo_width = 196.0;
    style.spacing.window_margin = egui::Margin::same(10);
    style
        .text_styles
        .insert(egui::TextStyle::Body, FontId::proportional(12.5));
    style
        .text_styles
        .insert(egui::TextStyle::Button, FontId::proportional(12.0));
    style
        .text_styles
        .insert(egui::TextStyle::Small, FontId::proportional(10.5));
    style
        .text_styles
        .insert(egui::TextStyle::Monospace, FontId::monospace(10.5));
    ctx.set_style(style);
}

/// Return `color` with the given alpha, preserving its RGB channels.
pub fn tint(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

/// Vector icons drawn with the painter (no external icon font required).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconKind {
    /// Display / HDMI monitor.
    Display,
    /// Display with a warning badge (disconnected / no signal).
    DisplayWarning,
    /// Keyboard connection indicator.
    Keyboard,
    /// Mouse connection indicator.
    Mouse,
    /// Speaker with sound waves, or a slash when muted.
    Speaker { muted: bool },
    /// Fullscreen brackets.
    Fullscreen,
    /// "i" in a circle (diagnostics toggle).
    Info,
    /// Cable connector (serial link info).
    Cable,
    /// Warning triangle with an exclamation mark.
    Warning,
    /// Globe (interface language picker).
    Language,
    /// Camera (save a screenshot of the current preview frame).
    Snapshot,
    /// IC package (firmware flashing tool).
    Firmware,
}

/// Paint `kind` centered inside `rect`, scaling strokes with `rect.width()`.
pub fn paint_icon(painter: &egui::Painter, rect: Rect, kind: IconKind, color: Color32) {
    let s = rect.width();
    if s <= 0.0 {
        return;
    }
    let p = |x: f32, y: f32| Pos2::new(rect.min.x + x * s, rect.min.y + y * s);
    let w = (s * 0.085).clamp(1.25, 3.0);
    let stroke = Stroke::new(w, color);
    let line = |points: Vec<Pos2>| Shape::line(points, stroke);
    let rounded = |min: Pos2, max: Pos2, radius: f32, stroke_w: f32| {
        Shape::rect_stroke(
            Rect::from_min_max(min, max),
            CornerRadius::same((s * radius).round().clamp(1.0, 255.0) as u8),
            Stroke::new(stroke_w, color),
            StrokeKind::Middle,
        )
    };

    match kind {
        IconKind::Display => {
            let screen = Rect::from_min_max(p(0.12, 0.16), p(0.88, 0.66));
            painter.rect_filled(
                screen,
                CornerRadius::same((s * 0.10).round().clamp(1.0, 255.0) as u8),
                tint(color, 36),
            );
            painter.add(rounded(p(0.12, 0.16), p(0.88, 0.66), 0.10, w));
            painter.add(line(vec![p(0.50, 0.66), p(0.50, 0.82)]));
            painter.add(line(vec![p(0.32, 0.84), p(0.68, 0.84)]));
        }
        IconKind::DisplayWarning => {
            let sub = Rect::from_min_size(rect.min, egui::vec2(s * 0.72, s * 0.72));
            paint_icon(painter, sub, IconKind::Display, color);
            painter.add(line(vec![
                p(0.70, 0.52),
                p(1.00, 0.94),
                p(0.40, 0.94),
                p(0.70, 0.52),
            ]));
            painter.add(line(vec![p(0.70, 0.68), p(0.70, 0.81)]));
            painter.circle_filled(p(0.70, 0.89), s * 0.045, color);
        }
        IconKind::Keyboard => {
            painter.add(rounded(p(0.05, 0.24), p(0.95, 0.76), 0.11, w));
            for x in [0.24_f32, 0.41, 0.59, 0.76] {
                painter.circle_filled(p(x, 0.41), s * 0.045, color);
                painter.circle_filled(p(x, 0.55), s * 0.045, color);
            }
            painter.add(line(vec![p(0.36, 0.66), p(0.64, 0.66)]));
        }
        IconKind::Mouse => {
            painter.add(rounded(p(0.29, 0.08), p(0.71, 0.92), 0.21, w));
            painter.add(line(vec![p(0.50, 0.22), p(0.50, 0.40)]));
        }
        IconKind::Speaker { muted } => {
            painter.rect_filled(Rect::from_min_max(p(0.10, 0.37), p(0.32, 0.63)), 0.0, color);
            painter.add(Shape::convex_polygon(
                vec![p(0.30, 0.37), p(0.50, 0.18), p(0.50, 0.82), p(0.30, 0.63)],
                color,
                Stroke::NONE,
            ));
            if muted {
                painter.add(line(vec![p(0.60, 0.36), p(0.88, 0.64)]));
            } else {
                for radius in [0.19_f32, 0.33] {
                    let points: Vec<Pos2> = (0..=10)
                        .map(|step| {
                            let theta = -0.80 + 0.16 * step as f32;
                            p(
                                0.48 + radius * theta.cos(),
                                0.50 + radius * theta.sin() * 0.95,
                            )
                        })
                        .collect();
                    painter.add(line(points));
                }
            }
        }
        IconKind::Fullscreen => {
            painter.add(line(vec![p(0.14, 0.34), p(0.14, 0.14), p(0.34, 0.14)]));
            painter.add(line(vec![p(0.66, 0.14), p(0.86, 0.14), p(0.86, 0.34)]));
            painter.add(line(vec![p(0.86, 0.66), p(0.86, 0.86), p(0.66, 0.86)]));
            painter.add(line(vec![p(0.34, 0.86), p(0.14, 0.86), p(0.14, 0.66)]));
        }
        IconKind::Info => {
            painter.circle_stroke(p(0.50, 0.50), s * 0.37, stroke);
            painter.circle_filled(p(0.50, 0.30), s * 0.055, color);
            painter.add(line(vec![p(0.50, 0.44), p(0.50, 0.72)]));
        }
        IconKind::Cable => {
            painter.add(line(vec![p(0.06, 0.50), p(0.44, 0.50)]));
            painter.add(rounded(p(0.44, 0.29), p(0.70, 0.71), 0.06, w));
            painter.add(line(vec![p(0.70, 0.38), p(0.90, 0.38)]));
            painter.add(line(vec![p(0.70, 0.62), p(0.90, 0.62)]));
        }
        IconKind::Warning => {
            painter.add(line(vec![
                p(0.50, 0.12),
                p(0.94, 0.88),
                p(0.06, 0.88),
                p(0.50, 0.12),
            ]));
            painter.add(line(vec![p(0.50, 0.40), p(0.50, 0.62)]));
            painter.circle_filled(p(0.50, 0.76), s * 0.055, color);
        }
        IconKind::Language => {
            painter.circle_stroke(p(0.50, 0.50), s * 0.36, stroke);
            let meridian: Vec<Pos2> = (0..=20)
                .map(|step| {
                    let theta = std::f32::consts::TAU * step as f32 / 20.0;
                    p(0.50 + 0.17 * theta.sin(), 0.50 - 0.36 * theta.cos())
                })
                .collect();
            painter.add(line(meridian));
            painter.add(line(vec![p(0.14, 0.50), p(0.86, 0.50)]));
        }
        IconKind::Snapshot => {
            // Camera body with a raised viewfinder bump and a lens ring.
            painter.add(rounded(p(0.08, 0.28), p(0.92, 0.84), 0.10, w));
            painter.add(line(vec![
                p(0.32, 0.28),
                p(0.39, 0.16),
                p(0.61, 0.16),
                p(0.68, 0.28),
            ]));
            painter.circle_stroke(p(0.50, 0.56), s * 0.17, stroke);
            painter.circle_filled(p(0.50, 0.56), s * 0.055, color);
            painter.circle_filled(p(0.79, 0.39), s * 0.035, color);
        }
        IconKind::Firmware => {
            // IC package with pins and a pin-1 marker.
            painter.add(rounded(p(0.28, 0.28), p(0.72, 0.72), 0.08, w));
            for x in [0.40_f32, 0.60] {
                painter.add(line(vec![p(x, 0.10), p(x, 0.28)]));
                painter.add(line(vec![p(x, 0.72), p(x, 0.90)]));
            }
            for y in [0.40_f32, 0.60] {
                painter.add(line(vec![p(0.10, y), p(0.28, y)]));
                painter.add(line(vec![p(0.72, y), p(0.90, y)]));
            }
            painter.circle_filled(p(0.40, 0.40), s * 0.045, color);
        }
    }
}

/// Small rounded status pill: tinted background, colored dot and label.
pub fn pill(ui: &mut egui::Ui, color: Color32, text: &str) -> Response {
    let font = FontId::proportional(11.0);
    let text_color = if color == palette::TEXT_FAINT {
        palette::TEXT_MUTED
    } else {
        color
    };
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, text_color);
    let dot = 6.0;
    let gap = 5.0;
    let pad_x = 8.0;
    let height = (galley.size().y + 7.0).max(20.0);
    let width = pad_x * 2.0 + dot + gap + galley.size().x;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, height / 2.0, tint(color, 28));
    painter.rect_stroke(
        rect,
        height / 2.0,
        Stroke::new(1.0_f32, tint(color, 72)),
        StrokeKind::Inside,
    );
    let dot_center = egui::pos2(rect.min.x + pad_x + dot / 2.0, rect.center().y);
    painter.circle_filled(dot_center, dot / 2.0, color);
    painter.galley(
        egui::pos2(
            rect.min.x + pad_x + dot + gap,
            rect.center().y - galley.size().y / 2.0,
        ),
        galley,
        text_color,
    );
    response
}

/// Filled accent button for the primary action.
pub fn primary_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> Response {
    let (fill, text_color, stroke) = if enabled {
        (palette::ACCENT, palette::ON_ACCENT, Stroke::NONE)
    } else {
        (
            palette::BG_ELEVATED,
            palette::TEXT_FAINT,
            Stroke::new(1.0_f32, palette::BORDER),
        )
    };
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(text).size(12.0).strong().color(text_color))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(6)
            .min_size(egui::vec2(0.0, 24.0)),
    )
}

/// Soft-tinted button in an arbitrary semantic color (e.g. Retry).
pub fn soft_button(ui: &mut egui::Ui, text: &str, color: Color32, enabled: bool) -> Response {
    let (fill, stroke, text_color) = if enabled {
        (
            tint(color, 36),
            Stroke::new(1.0_f32, tint(color, 120)),
            color,
        )
    } else {
        (
            palette::BG_ELEVATED,
            Stroke::new(1.0_f32, palette::BORDER),
            palette::TEXT_FAINT,
        )
    };
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(text).size(11.5).strong().color(text_color))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(6)
            .min_size(egui::vec2(0.0, 24.0)),
    )
}

/// Neutral secondary button matching the toolbar surface.
pub fn ghost_button(ui: &mut egui::Ui, text: &str, enabled: bool) -> Response {
    let text_color = if enabled {
        palette::TEXT
    } else {
        palette::TEXT_FAINT
    };
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(text).size(11.5).color(text_color))
            .fill(palette::BG_ELEVATED)
            .stroke(Stroke::new(1.0_f32, palette::BORDER))
            .corner_radius(6)
            .min_size(egui::vec2(0.0, 24.0)),
    )
}

/// Toggle chip used for segmented options (mouse mode).
pub fn chip(ui: &mut egui::Ui, selected: bool, text: &str, enabled: bool) -> Response {
    let (fill, stroke, text_color) = if selected {
        (
            tint(palette::ACCENT, 44),
            Stroke::new(1.0_f32, tint(palette::ACCENT, 140)),
            palette::ACCENT_BRIGHT,
        )
    } else {
        (
            palette::BG_ELEVATED,
            Stroke::new(1.0_f32, palette::BORDER),
            palette::TEXT_MUTED,
        )
    };
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(text).size(11.5).color(text_color))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(6)
            .min_size(egui::vec2(0.0, 24.0)),
    )
}

/// Faint label + colored value pair (used in the diagnostics drawer).
///
/// Rendered as a single `Label` with a mixed-format `LayoutJob` so it behaves
/// as one atomic widget inside wrapping rows instead of overflowing them.
pub fn meta(ui: &mut egui::Ui, label: &str, value: &str, value_color: Color32) {
    let label_format = egui::TextFormat {
        font_id: egui::FontId::proportional(10.5),
        color: palette::TEXT_FAINT,
        ..Default::default()
    };
    let value_format = egui::TextFormat {
        font_id: egui::FontId::monospace(10.5),
        color: value_color,
        ..Default::default()
    };
    let mut job = egui::text::LayoutJob::default();
    job.append(label, 0.0, label_format.clone());
    job.append(" ", 0.0, label_format);
    job.append(value, 0.0, value_format);
    ui.add(egui::Label::new(job).extend());
}

/// Thin horizontal divider with breathing room, used inside the firmware window.
pub fn divider_horizontal(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.5, palette::BORDER);
}

/// Thin vertical divider with breathing room, used between toolbar groups.
pub fn divider(ui: &mut egui::Ui) {
    ui.add_space(1.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(1.0, 16.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.5, palette::BORDER);
    ui.add_space(1.0);
}

/// Accent mark + product name for the left edge of the toolbar.
pub fn brand(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(22.0, 22.0), Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 6.0, palette::ACCENT);
    painter.text(
        rect.center() + egui::vec2(0.0, 0.5),
        egui::Align2::CENTER_CENTER,
        "O",
        FontId::proportional(13.0),
        palette::ON_ACCENT,
    );
    ui.add_space(1.0);
    ui.label(
        RichText::new("Openterface KVM Essential")
            .size(14.0)
            .strong()
            .color(palette::TEXT),
    );
}

/// Non-interactive 16 px icon with hover tooltip support.
pub fn icon(ui: &mut egui::Ui, kind: IconKind, color: Color32) -> Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), Sense::hover());
    paint_icon(ui.painter(), rect, kind, color);
    response
}

/// Square toolbar icon button (macOS toolbar item style): subtle rounded hover
/// fill, accent-tinted background when `active`, dimmed when disabled.
pub fn icon_button(
    ui: &mut egui::Ui,
    kind: IconKind,
    color: Color32,
    active: bool,
    enabled: bool,
) -> Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(26.0, 24.0), sense);
    let hovered = enabled && response.hovered();
    let painter = ui.painter();
    if active || hovered {
        let fill = if active {
            tint(palette::ACCENT, 56)
        } else {
            palette::BG_HOVER
        };
        painter.rect_filled(rect, 6.0, fill);
        if active {
            painter.rect_stroke(
                rect,
                6.0,
                Stroke::new(1.0_f32, tint(palette::ACCENT, 130)),
                StrokeKind::Inside,
            );
        }
    }
    let color = if enabled { color } else { palette::TEXT_FAINT };
    let icon_rect = Rect::from_center_size(rect.center(), egui::vec2(15.0, 15.0));
    paint_icon(painter, icon_rect, kind, color);
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

/// macOS `ResolutionView` / `SerialInfoView` style block: icon + two tight
/// lines (primary value above, muted secondary value below).
///
/// Painted manually with `layout_no_wrap` and an exact allocated size so it
/// lays out correctly inside `Layout::right_to_left` (a nested `ui.horizontal`
/// there collapses the child rect and wraps text character-by-character).
pub fn two_line_info(
    ui: &mut egui::Ui,
    kind: IconKind,
    icon_color: Color32,
    title: &str,
    subtitle: &str,
) -> Response {
    let title_galley =
        ui.painter()
            .layout_no_wrap(title.to_owned(), FontId::proportional(11.0), palette::TEXT);
    let subtitle_galley = ui.painter().layout_no_wrap(
        subtitle.to_owned(),
        FontId::proportional(9.5),
        palette::TEXT_MUTED,
    );

    let icon_side = 15.0;
    let gap = 5.0;
    let line_gap = 1.0;
    let title_h = title_galley.size().y;
    let subtitle_h = subtitle_galley.size().y;
    let text_width = title_galley.size().x.max(subtitle_galley.size().x);
    let text_height = title_h + line_gap + subtitle_h;
    let width = icon_side + gap + text_width;
    let height = text_height.max(icon_side).max(24.0);

    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), Sense::hover());
    let painter = ui.painter();
    let icon_rect = Rect::from_center_size(
        egui::pos2(rect.min.x + icon_side / 2.0, rect.center().y),
        egui::vec2(icon_side, icon_side),
    );
    paint_icon(painter, icon_rect, kind, icon_color);
    let text_x = rect.min.x + icon_side + gap;
    let text_top = rect.center().y - text_height / 2.0;
    painter.galley(egui::pos2(text_x, text_top), title_galley, palette::TEXT);
    painter.galley(
        egui::pos2(text_x, text_top + title_h + line_gap),
        subtitle_galley,
        palette::TEXT_MUTED,
    );
    response
}

/// Width that [`two_line_info`] will allocate for `title` / `subtitle`.
///
/// The toolbar uses this to decide whether optional two-line info fits in the
/// remaining space, so longer localized labels or a wider device selector
/// drop the block instead of overlapping the left-hand controls.
pub fn two_line_info_width(ui: &egui::Ui, title: &str, subtitle: &str) -> f32 {
    let title_galley =
        ui.painter()
            .layout_no_wrap(title.to_owned(), FontId::proportional(11.0), palette::TEXT);
    let subtitle_galley = ui.painter().layout_no_wrap(
        subtitle.to_owned(),
        FontId::proportional(9.5),
        palette::TEXT_MUTED,
    );
    15.0 + 5.0 + title_galley.size().x.max(subtitle_galley.size().x)
}

/// Width that [`two_line_info_button`] will allocate (includes horizontal padding).
pub fn two_line_info_button_width(ui: &egui::Ui, title: &str, subtitle: &str) -> f32 {
    two_line_info_width(ui, title, subtitle) + 10.0
}

/// Clickable variant of [`two_line_info`] with toolbar hover/active chrome
/// (used for the CH9329 serial/baudrate item).
pub fn two_line_info_button(
    ui: &mut egui::Ui,
    kind: IconKind,
    icon_color: Color32,
    title: &str,
    subtitle: &str,
    active: bool,
    enabled: bool,
) -> Response {
    let title_galley =
        ui.painter()
            .layout_no_wrap(title.to_owned(), FontId::proportional(11.0), palette::TEXT);
    let subtitle_galley = ui.painter().layout_no_wrap(
        subtitle.to_owned(),
        FontId::proportional(9.5),
        palette::TEXT_MUTED,
    );
    let icon_side = 15.0;
    let gap = 5.0;
    let line_gap = 1.0;
    let pad_x = 5.0;
    let title_h = title_galley.size().y;
    let subtitle_h = subtitle_galley.size().y;
    let text_width = title_galley.size().x.max(subtitle_galley.size().x);
    let text_height = title_h + line_gap + subtitle_h;
    let width = icon_side + gap + text_width + pad_x * 2.0;
    let height = text_height.max(icon_side).max(24.0);

    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), sense);
    let hovered = enabled && response.hovered();
    let painter = ui.painter();
    if active || hovered {
        let fill = if active {
            tint(palette::ACCENT, 56)
        } else {
            palette::BG_HOVER
        };
        painter.rect_filled(rect, 6.0, fill);
        if active {
            painter.rect_stroke(
                rect,
                6.0,
                Stroke::new(1.0_f32, tint(palette::ACCENT, 130)),
                StrokeKind::Inside,
            );
        }
    }
    let icon_rect = Rect::from_center_size(
        egui::pos2(rect.min.x + pad_x + icon_side / 2.0, rect.center().y),
        egui::vec2(icon_side, icon_side),
    );
    paint_icon(painter, icon_rect, kind, icon_color);
    let text_x = rect.min.x + pad_x + icon_side + gap;
    let text_top = rect.center().y - text_height / 2.0;
    painter.galley(egui::pos2(text_x, text_top), title_galley, palette::TEXT);
    painter.galley(
        egui::pos2(text_x, text_top + title_h + line_gap),
        subtitle_galley,
        palette::TEXT_MUTED,
    );
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

/// macOS toolbar switch: label + pill track with a sliding knob. On = gray
/// (Target), off = orange (Host), matching the macOS app's `SwitchToggleStyle`.
pub fn toggle_switch(ui: &mut egui::Ui, on: bool, label: &str, enabled: bool) -> Response {
    let label_color = if enabled {
        palette::TEXT
    } else {
        palette::TEXT_FAINT
    };
    let galley =
        ui.painter()
            .layout_no_wrap(label.to_owned(), FontId::proportional(11.5), label_color);
    let track_w = 30.0;
    let track_h = 16.0;
    let gap = 6.0;
    let width = galley.size().x + gap + track_w;
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 24.0), sense);
    let center_y = rect.center().y;
    let painter = ui.painter();
    let text_pos = egui::pos2(rect.min.x, center_y - galley.size().y / 2.0);
    painter.galley(text_pos, galley, label_color);
    let track_rect = Rect::from_min_size(
        egui::pos2(rect.max.x - track_w, center_y - track_h / 2.0),
        egui::vec2(track_w, track_h),
    );
    let track_fill = if !enabled {
        palette::BG_ELEVATED
    } else if on {
        Color32::from_rgb(142, 142, 147)
    } else {
        palette::WARNING
    };
    painter.rect_filled(track_rect, track_h / 2.0, track_fill);
    let knob_radius = (track_h - 2.0) / 2.0;
    let knob_x = if on {
        track_rect.max.x - track_h / 2.0
    } else {
        track_rect.min.x + track_h / 2.0
    };
    let knob_color = if enabled {
        Color32::WHITE
    } else {
        palette::TEXT_FAINT
    };
    painter.circle_filled(egui::pos2(knob_x, center_y), knob_radius, knob_color);
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

/// Shorten `text` to at most `max_chars` characters, keeping both ends with an
/// ellipsis in the middle (used for serial device names).
pub fn truncate_mid(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    if max_chars < 3 {
        return "…".to_string();
    }
    let head = (max_chars - 1) / 2;
    let tail = max_chars - 1 - head;
    let prefix: String = text.chars().take(head).collect();
    let suffix: String = text.chars().skip(count - tail).collect();
    format!("{prefix}…{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tint_preserves_rgb_and_applies_alpha() {
        let color = tint(palette::ACCENT, 40);
        assert_eq!(color, Color32::from_rgba_unmultiplied(10, 132, 255, 40));
        assert_eq!(color.a(), 40);
        assert_eq!(tint(palette::ACCENT, 255), palette::ACCENT);
    }

    #[test]
    fn palette_status_colors_are_distinct() {
        assert_ne!(palette::SUCCESS, palette::WARNING);
        assert_ne!(palette::WARNING, palette::DANGER);
        assert_ne!(palette::TEXT, palette::TEXT_MUTED);
    }

    #[test]
    fn truncate_mid_keeps_ends_within_limit() {
        assert_eq!(truncate_mid("short", 8), "short");
        let cut = truncate_mid("cu.usbmodem02615C0D11011", 16);
        assert_eq!(cut.chars().count(), 16);
        assert!(cut.starts_with("cu.usb"));
        assert!(cut.ends_with("11011"));
        assert!(cut.contains('…'));
        assert_eq!(truncate_mid("abcdef", 2), "…");
    }
}
