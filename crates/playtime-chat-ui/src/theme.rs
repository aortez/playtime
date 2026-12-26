//! Dark-first visual system for Playtime Operator Chat: layered slate surfaces,
//! luminous semantic accents, and compact pill / pulsing status-dot primitives.

use egui::{Color32, CornerRadius, Margin, RichText, Stroke, Vec2};

/// Customizable color palette for [`crate::ChatPanel`].
#[derive(Clone, Copy, Debug)]
pub struct ChatTheme {
    pub bg_sidebar: Color32,
    pub bg_canvas: Color32,
    pub bg_inset: Color32,
    pub bg_card: Color32,
    pub bg_box: Color32,
    pub bg_box_hover: Color32,
    pub bg_button: Color32,
    pub bg_button_hover: Color32,

    pub border_subtle: Color32,
    pub border_strong: Color32,

    pub ink_primary: Color32,
    pub ink_secondary: Color32,
    pub ink_muted: Color32,

    pub emerald: Color32,
    pub sky: Color32,
    pub amber: Color32,
    pub coral: Color32,
    pub violet: Color32,
    pub teal: Color32,

    pub tint_emerald: Color32,
    pub tint_sky: Color32,
    pub tint_amber: Color32,
    pub tint_coral: Color32,
    pub tint_violet: Color32,
    pub tint_teal: Color32,
    pub tint_neutral: Color32,

    pub primary_button_fill: Color32,
}

impl Default for ChatTheme {
    fn default() -> Self {
        Self {
            bg_sidebar: Color32::from_rgb(11, 15, 22),
            bg_canvas: Color32::from_rgb(15, 20, 28),
            bg_inset: Color32::from_rgb(12, 17, 24),
            bg_card: Color32::from_rgb(21, 28, 39),
            bg_box: Color32::from_rgb(26, 35, 48),
            bg_box_hover: Color32::from_rgb(33, 45, 62),
            bg_button: Color32::from_rgb(30, 41, 56),
            bg_button_hover: Color32::from_rgb(40, 54, 74),

            border_subtle: Color32::from_rgb(38, 51, 69),
            border_strong: Color32::from_rgb(58, 77, 102),

            ink_primary: Color32::from_rgb(232, 238, 246),
            ink_secondary: Color32::from_rgb(165, 181, 201),
            ink_muted: Color32::from_rgb(113, 131, 154),

            emerald: Color32::from_rgb(52, 211, 153),
            sky: Color32::from_rgb(56, 189, 248),
            amber: Color32::from_rgb(245, 158, 11),
            coral: Color32::from_rgb(248, 113, 113),
            violet: Color32::from_rgb(167, 139, 250),
            teal: Color32::from_rgb(45, 212, 191),

            tint_emerald: Color32::from_rgb(16, 46, 38),
            tint_sky: Color32::from_rgb(15, 40, 58),
            tint_amber: Color32::from_rgb(50, 35, 14),
            tint_coral: Color32::from_rgb(56, 22, 26),
            tint_violet: Color32::from_rgb(35, 28, 58),
            tint_teal: Color32::from_rgb(14, 44, 46),
            tint_neutral: Color32::from_rgb(29, 38, 52),

            primary_button_fill: Color32::from_rgb(20, 92, 72),
        }
    }
}

impl ChatTheme {
    /// Apply this dark-slate theme to a standalone `egui::Context`.
    pub fn apply(&self, ctx: &egui::Context) {
        // Keep Hack fallback so arrows and bullet glyphs render cleanly.
        let mut fonts = egui::FontDefinitions::default();
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .push("Hack".to_owned());
        ctx.set_fonts(fonts);

        let mut visuals = egui::Visuals::dark();
        visuals.override_text_color = Some(self.ink_primary);
        visuals.panel_fill = self.bg_canvas;
        visuals.window_fill = self.bg_card;
        visuals.window_stroke = Stroke::new(1.0, self.border_strong);
        visuals.window_corner_radius = CornerRadius::same(10);
        visuals.faint_bg_color = self.bg_inset;
        visuals.extreme_bg_color = self.bg_sidebar;
        visuals.code_bg_color = self.bg_inset;
        visuals.hyperlink_color = self.sky;
        visuals.warn_fg_color = self.amber;
        visuals.error_fg_color = self.coral;

        visuals.selection.bg_fill = self.tint_sky;
        visuals.selection.stroke = Stroke::new(1.5, self.sky);

        visuals.widgets.noninteractive.bg_fill = self.bg_card;
        visuals.widgets.noninteractive.weak_bg_fill = self.bg_inset;
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, self.border_subtle);
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, self.ink_primary);
        visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);

        visuals.widgets.inactive.bg_fill = self.bg_button;
        visuals.widgets.inactive.weak_bg_fill = self.bg_button;
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, self.border_subtle);
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, self.ink_primary);
        visuals.widgets.inactive.corner_radius = CornerRadius::same(7);

        visuals.widgets.hovered.bg_fill = self.bg_button_hover;
        visuals.widgets.hovered.weak_bg_fill = self.bg_button_hover;
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, self.border_strong);
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, self.ink_primary);
        visuals.widgets.hovered.corner_radius = CornerRadius::same(7);

        visuals.widgets.active.bg_fill = self.tint_emerald;
        visuals.widgets.active.weak_bg_fill = self.tint_emerald;
        visuals.widgets.active.bg_stroke = Stroke::new(1.0, self.emerald);
        visuals.widgets.active.fg_stroke = Stroke::new(1.0, self.ink_primary);
        visuals.widgets.active.corner_radius = CornerRadius::same(7);

        visuals.widgets.open.bg_fill = self.bg_box_hover;
        visuals.widgets.open.weak_bg_fill = self.bg_box_hover;
        visuals.widgets.open.bg_stroke = Stroke::new(1.0, self.border_strong);
        visuals.widgets.open.fg_stroke = Stroke::new(1.0, self.ink_primary);
        visuals.widgets.open.corner_radius = CornerRadius::same(7);

        ctx.set_visuals(visuals);

        let mut style = (*ctx.global_style()).clone();
        style.spacing.item_spacing = Vec2::new(10.0, 10.0);
        style.spacing.button_padding = Vec2::new(12.0, 7.0);
        style.spacing.indent = 16.0;
        style
            .text_styles
            .insert(egui::TextStyle::Body, egui::FontId::proportional(14.5));
        style
            .text_styles
            .insert(egui::TextStyle::Heading, egui::FontId::proportional(22.0));
        style
            .text_styles
            .insert(egui::TextStyle::Small, egui::FontId::proportional(12.0));
        ctx.set_global_style(style);
    }

    /// Elevated rounded dark card container.
    pub fn card_frame(&self, stroke: Stroke) -> egui::Frame {
        egui::Frame::new()
            .fill(self.bg_card)
            .stroke(stroke)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::same(10))
    }

    /// Compact single-line rounded pill badge without a leading dot.
    pub fn pill(&self, ui: &mut egui::Ui, text: &str, fg: Color32, bg: Color32) -> egui::Response {
        let rich = RichText::new(text).small().strong().color(fg);
        let galley = egui::WidgetText::from(rich).into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Small,
        );
        let size = galley.size() + egui::vec2(14.0, 5.0);
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, text));
        if ui.is_rect_visible(rect) {
            let p = ui.painter();
            let radius = CornerRadius::same((rect.height() * 0.5).min(12.0) as u8);
            p.rect_filled(rect, radius, bg);
            p.rect_stroke(
                rect,
                radius,
                Stroke::new(1.0, fg.linear_multiply(0.45)),
                egui::StrokeKind::Inside,
            );
            let text_pos = egui::pos2(rect.left() + 7.0, rect.center().y - galley.size().y * 0.5);
            p.galley(text_pos, galley, fg);
        }
        response
    }

    /// Compact single-line rounded pill badge with optional pulsing status dot.
    pub fn pill_with_dot(
        &self,
        ui: &mut egui::Ui,
        text: &str,
        fg: Color32,
        bg: Color32,
        pulse: bool,
    ) -> egui::Response {
        let rich = RichText::new(text).small().strong().color(fg);
        let galley = egui::WidgetText::from(rich).into_galley(
            ui,
            Some(egui::TextWrapMode::Extend),
            f32::INFINITY,
            egui::TextStyle::Small,
        );
        let dot_space = 13.0;
        let size = galley.size() + egui::vec2(16.0 + dot_space, 6.0);
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, text));
        if ui.is_rect_visible(rect) {
            let p = ui.painter();
            let radius = CornerRadius::same((rect.height() * 0.5).min(12.0) as u8);
            p.rect_filled(rect, radius, bg);
            p.rect_stroke(
                rect,
                radius,
                Stroke::new(1.0, fg.linear_multiply(0.45)),
                egui::StrokeKind::Inside,
            );
            let dot_center = egui::pos2(rect.left() + 10.5, rect.center().y);
            self.paint_status_dot(p, dot_center, fg, pulse);
            let text_pos = egui::pos2(
                rect.left() + 8.0 + dot_space,
                rect.center().y - galley.size().y * 0.5,
            );
            p.galley(text_pos, galley, fg);
        }
        if pulse {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(80));
        }
        response
    }

    /// Paint a crisp status dot with a subtle halo ring when `pulse` is true.
    pub fn paint_status_dot(
        &self,
        painter: &egui::Painter,
        center: egui::Pos2,
        color: Color32,
        pulse: bool,
    ) {
        if pulse {
            let t = painter.ctx().input(|i| i.time);
            let phase = ((t * 3.0).sin() * 0.5 + 0.5) as f32;
            let halo_r = 4.2 + phase * 1.8;
            painter.circle_stroke(
                center,
                halo_r,
                Stroke::new(1.2, color.linear_multiply(0.35 + phase * 0.4)),
            );
        }
        painter.circle_filled(center, 3.0, color);
    }
}
