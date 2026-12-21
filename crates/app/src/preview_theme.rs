//! Visual theme for the egui preview window.
//!
//! Centralizes the dark palette, widget rounding/spacing and the small set of
//! reusable widgets (status pills, primary/soft/ghost buttons, toggle chips,
//! key/value metadata) so the toolbar, status bar and video overlays share a
//! single coherent look.

use eframe::egui::{self, Color32, CornerRadius, FontId, Margin, Response, RichText, Stroke};

/// Dark, slightly blue-tinted palette with an amber accent.
pub mod palette {
    use eframe::egui::Color32;

    /// Deepest background (video letterbox area).
    pub const BG_DEEP: Color32 = Color32::from_rgb(9, 11, 16);
    /// Toolbar / panel background.
    pub const BG_PANEL: Color32 = Color32::from_rgb(16, 19, 27);
    /// Slightly recessed background (status bar).
    pub const BG_PANEL_ALT: Color32 = Color32::from_rgb(12, 15, 21);
    /// Default interactive control fill.
    pub const BG_ELEVATED: Color32 = Color32::from_rgb(25, 30, 42);
    /// Hovered / active interactive fill.
    pub const BG_HOVER: Color32 = Color32::from_rgb(34, 40, 56);
    /// Subtle border.
    pub const BORDER: Color32 = Color32::from_rgb(38, 45, 60);
    /// Stronger border (hover / emphasis).
    pub const BORDER_STRONG: Color32 = Color32::from_rgb(62, 72, 96);
    /// Primary text.
    pub const TEXT: Color32 = Color32::from_rgb(233, 237, 245);
    /// Secondary text.
    pub const TEXT_MUTED: Color32 = Color32::from_rgb(148, 158, 180);
    /// Tertiary / hint text.
    pub const TEXT_FAINT: Color32 = Color32::from_rgb(100, 110, 132);
    /// Brand accent (amber).
    pub const ACCENT: Color32 = Color32::from_rgb(245, 158, 11);
    /// Brighter accent for text on dark backgrounds.
    pub const ACCENT_BRIGHT: Color32 = Color32::from_rgb(251, 191, 36);
    /// Text/icon color placed on an accent fill.
    pub const ON_ACCENT: Color32 = Color32::from_rgb(24, 16, 2);
    /// Success / streaming.
    pub const SUCCESS: Color32 = Color32::from_rgb(74, 222, 128);
    /// Warning / reconnecting / no signal.
    pub const WARNING: Color32 = Color32::from_rgb(251, 191, 36);
    /// Error / disconnected.
    pub const DANGER: Color32 = Color32::from_rgb(248, 113, 113);
}

/// Apply the preview theme to the egui context.
pub fn install(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = palette::BG_PANEL;
    visuals.window_fill = palette::BG_ELEVATED;
    visuals.window_stroke = Stroke::new(1.0_f32, palette::BORDER);
    visuals.window_corner_radius = CornerRadius::same(12);
    visuals.menu_corner_radius = CornerRadius::same(8);
    visuals.extreme_bg_color = palette::BG_DEEP;
    visuals.faint_bg_color = palette::BG_PANEL_ALT;
    visuals.code_bg_color = palette::BG_PANEL_ALT;
    visuals.hyperlink_color = palette::ACCENT_BRIGHT;
    visuals.warn_fg_color = palette::WARNING;
    visuals.error_fg_color = palette::DANGER;
    visuals.slider_trailing_fill = true;
    visuals.selection.bg_fill = tint(palette::ACCENT, 64);
    visuals.selection.stroke = Stroke::new(1.0_f32, palette::ACCENT_BRIGHT);

    let radius = CornerRadius::same(7);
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
    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    style.spacing.interact_size = egui::vec2(36.0, 24.0);
    style.spacing.slider_width = 108.0;
    style.spacing.combo_width = 220.0;
    style.spacing.window_margin = Margin::same(10);
    style
        .text_styles
        .insert(egui::TextStyle::Body, FontId::proportional(13.0));
    style
        .text_styles
        .insert(egui::TextStyle::Button, FontId::proportional(12.5));
    style
        .text_styles
        .insert(egui::TextStyle::Small, FontId::proportional(11.0));
    style
        .text_styles
        .insert(egui::TextStyle::Monospace, FontId::monospace(11.5));
    ctx.set_style(style);
}

/// Return `color` with the given alpha, preserving its RGB channels.
pub fn tint(color: Color32, alpha: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), alpha)
}

/// Small rounded status pill: tinted background, colored dot and label.
pub fn pill(ui: &mut egui::Ui, color: Color32, text: &str) -> Response {
    let font = FontId::proportional(11.5);
    let text_color = if color == palette::TEXT_FAINT {
        palette::TEXT_MUTED
    } else {
        color
    };
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, text_color);
    let dot = 6.0;
    let gap = 6.0;
    let pad_x = 9.0;
    let height = (galley.size().y + 8.0).max(22.0);
    let width = pad_x * 2.0 + dot + gap + galley.size().x;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, height / 2.0, tint(color, 26));
    painter.rect_stroke(
        rect,
        height / 2.0,
        Stroke::new(1.0_f32, tint(color, 78)),
        egui::StrokeKind::Inside,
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
        egui::Button::new(RichText::new(text).size(12.5).strong().color(text_color))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(8)
            .min_size(egui::vec2(0.0, 28.0)),
    )
}

/// Soft-tinted button in an arbitrary semantic color (e.g. Retry / destructive).
pub fn soft_button(ui: &mut egui::Ui, text: &str, color: Color32, enabled: bool) -> Response {
    ui.add_enabled(
        enabled,
        egui::Button::new(RichText::new(text).size(12.0).strong().color(color))
            .fill(tint(color, 32))
            .stroke(Stroke::new(1.0_f32, tint(color, 130)))
            .corner_radius(8)
            .min_size(egui::vec2(0.0, 26.0)),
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
        egui::Button::new(RichText::new(text).size(12.0).color(text_color))
            .fill(palette::BG_ELEVATED)
            .stroke(Stroke::new(1.0_f32, palette::BORDER))
            .corner_radius(8)
            .min_size(egui::vec2(0.0, 26.0)),
    )
}

/// Toggle chip used for segmented options (mouse mode, USB role).
pub fn chip(ui: &mut egui::Ui, selected: bool, text: &str, enabled: bool) -> Response {
    let (fill, stroke, text_color) = if selected {
        (
            tint(palette::ACCENT, 34),
            Stroke::new(1.0_f32, tint(palette::ACCENT, 150)),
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
        egui::Button::new(RichText::new(text).size(12.0).color(text_color))
            .fill(fill)
            .stroke(stroke)
            .corner_radius(8)
            .min_size(egui::vec2(0.0, 26.0)),
    )
}

/// Faint label + colored value pair (used in the status bar and toolbar).
pub fn meta(ui: &mut egui::Ui, label: &str, value: &str, value_color: Color32) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(RichText::new(label).size(11.0).color(palette::TEXT_FAINT));
        ui.label(
            RichText::new(value)
                .size(11.5)
                .monospace()
                .color(value_color),
        );
    });
}

/// Small uppercase-look hint for keyboard shortcuts.
pub fn kbd_hint(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).size(11.0).color(palette::TEXT_FAINT));
}

/// Accent square mark + product name.
pub fn brand(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(26.0, 26.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 7.0, palette::ACCENT);
    painter.text(
        rect.center() + egui::vec2(0.0, 0.5),
        egui::Align2::CENTER_CENTER,
        "O",
        FontId::proportional(15.0),
        palette::ON_ACCENT,
    );
    ui.add_space(1.0);
    ui.label(
        RichText::new("Openterface")
            .size(15.0)
            .strong()
            .color(palette::TEXT),
    );
    ui.label(
        RichText::new("PREVIEW")
            .size(10.0)
            .strong()
            .color(palette::TEXT_FAINT),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tint_preserves_rgb_and_applies_alpha() {
        let color = tint(palette::ACCENT, 40);
        assert_eq!(color, Color32::from_rgba_unmultiplied(245, 158, 11, 40));
        assert_eq!(color.a(), 40);
        assert_eq!(tint(palette::ACCENT, 255), palette::ACCENT);
    }

    #[test]
    fn palette_status_colors_are_distinct() {
        assert_ne!(palette::SUCCESS, palette::WARNING);
        assert_ne!(palette::WARNING, palette::DANGER);
        assert_ne!(palette::TEXT, palette::TEXT_MUTED);
    }
}
