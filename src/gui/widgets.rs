//! Reusable pieces of the window, drawn to the design rather than egui's defaults.

use super::theme::*;
use eframe::egui::{
    self, Align2, Color32, CursorIcon, FontId, Pos2, Rect, Response, Sense, Shape, Stroke,
    StrokeKind, Ui, Vec2, pos2, text::LayoutJob, vec2,
};

/// Moves `c` towards `to` by `t` (0..=1).
pub fn mix(c: Color32, to: Color32, t: f32) -> Color32 {
    let f = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round() as u8;
    Color32::from_rgba_unmultiplied(
        f(c.r(), to.r()),
        f(c.g(), to.g()),
        f(c.b(), to.b()),
        f(c.a(), to.a()),
    )
}

pub fn card<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    tinted_card(ui, SURFACE, BORDER, add)
}

/// A card with its own fill and frame color.
pub fn tinted_card<R>(
    ui: &mut Ui,
    fill: Color32,
    stroke: Color32,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, stroke))
        .corner_radius(R_CARD)
        .inner_margin(16)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Primary,
    Secondary,
    DangerGhost,
}

/// A button of the given size; `icon` is a Phosphor glyph before the text.
pub fn button(
    ui: &mut Ui,
    kind: Kind,
    icon: Option<&str>,
    text: &str,
    size: Vec2,
    text_size: f32,
    enabled: bool,
) -> Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    let (mut fill, stroke, mut fg) = match kind {
        Kind::Primary => (ACCENT, Stroke::NONE, Color32::WHITE),
        Kind::Secondary => (BUTTON_SECONDARY, Stroke::new(1.0, BORDER_BUTTON), TEXT),
        Kind::DangerGhost => (
            Color32::TRANSPARENT,
            Stroke::new(1.0, DANGER_BORDER),
            DANGER_TEXT,
        ),
    };
    if enabled {
        let down = resp.is_pointer_button_down_on();
        fill = match (kind, down, resp.hovered()) {
            (Kind::DangerGhost, true, _) => DANGER_BORDER,
            (Kind::DangerGhost, false, true) => DANGER_BG,
            (_, true, _) => mix(fill, Color32::BLACK, 0.15),
            (_, false, true) => mix(fill, Color32::WHITE, 0.08),
            _ => fill,
        };
        if resp.hovered() {
            ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        }
    } else {
        fill = fill.gamma_multiply(0.5);
        fg = fg.gamma_multiply(0.45);
    }
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        painter.rect(rect, R_CONTROL, fill, stroke, StrokeKind::Inside);
        let label = painter.layout_no_wrap(text.into(), inter_semibold(text_size), fg);
        let icon = icon.map(|i| painter.layout_no_wrap(i.into(), icons(16.0), fg));
        let icon_w = icon.as_ref().map_or(0.0, |g| g.size().x + 8.0);
        let mut x = rect.center().x - (icon_w + label.size().x) / 2.0;
        if let Some(g) = icon {
            painter.galley(pos2(x, rect.center().y - g.size().y / 2.0), g, fg);
            x += icon_w;
        }
        let y = rect.center().y - label.size().y / 2.0;
        painter.galley(pos2(x, y), label, fg);
    }
    resp
}

/// Width a button needs for `text` with `pad` on each side.
pub fn button_width(ui: &Ui, icon: bool, text: &str, text_size: f32, pad: f32) -> f32 {
    let w = ui
        .painter()
        .layout_no_wrap(text.into(), inter_semibold(text_size), TEXT)
        .size()
        .x;
    w + 2.0 * pad + if icon { 24.0 } else { 0.0 }
}

/// A 36×20 switch with its label; the whole row toggles.
pub fn toggle(ui: &mut Ui, on: &mut bool, label: &str) -> Response {
    let text = ui.painter().layout_no_wrap(label.into(), inter(13.0), TEXT);
    let size = vec2(36.0 + 10.0 + text.size().x, 20f32.max(text.size().y));
    let (rect, mut resp) = ui.allocate_exact_size(size, Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    if resp.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let t = ui.ctx().animate_bool_responsive(resp.id, *on);
    let track = Rect::from_min_size(pos2(rect.left(), rect.center().y - 10.0), vec2(36.0, 20.0));
    let painter = ui.painter();
    painter.rect_filled(track, 10, mix(BORDER_STRONG, ACCENT, t));
    let x = track.left() + 10.0 + 16.0 * t;
    painter.circle_filled(pos2(x, track.center().y), 8.0, Color32::WHITE);
    painter.galley(
        pos2(track.right() + 10.0, rect.center().y - text.size().y / 2.0),
        text,
        TEXT,
    );
    resp
}

/// A rounded pill with a dot, 28 high.
pub fn status_pill(ui: &mut Ui, text: &str, dot: Color32, bg: Color32, fg: Color32) -> Response {
    let galley = ui
        .painter()
        .layout_no_wrap(text.into(), inter_semibold(13.0), fg);
    let size = vec2(12.0 + 8.0 + 8.0 + galley.size().x + 12.0, 28.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, 14, bg);
    painter.circle_filled(pos2(rect.left() + 16.0, rect.center().y), 4.0, dot);
    painter.galley(
        pos2(rect.left() + 28.0, rect.center().y - galley.size().y / 2.0),
        galley,
        fg,
    );
    resp
}

/// Uppercase, spaced-out text in `color`.
pub fn caps(text: &str, font: FontId, color: Color32) -> LayoutJob {
    let mut job = LayoutJob::default();
    job.append(
        &text.to_uppercase(),
        0.0,
        egui::TextFormat {
            font_id: font,
            color,
            extra_letter_spacing: 1.0,
            ..Default::default()
        },
    );
    job
}

pub fn section_label(ui: &mut Ui, text: &str) -> Response {
    ui.label(caps(text, inter_medium(12.0), TEXT_MUTED))
}

/// Text built from parts in different fonts and colors.
pub fn rich(parts: &[(&str, FontId, Color32)]) -> LayoutJob {
    let mut job = LayoutJob::default();
    for (text, font, color) in parts {
        job.append(text, 0.0, egui::TextFormat::simple(font.clone(), *color));
    }
    job
}

/// A section label on the left and `right` on the right, on one baseline.
pub fn section_header(ui: &mut Ui, label: &str, right: LayoutJob) {
    ui.horizontal(|ui| {
        section_label(ui, label);
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(right);
        });
    });
}

/// A name in a row after `glyph`, shortened with "…"; the full name as tooltip.
pub fn file_chip(ui: &mut Ui, glyph: &str, name: &str) {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::hover());
    let painter = ui.painter();
    painter.rect(rect, R_CONTROL, SURFACE, border(), StrokeKind::Inside);
    painter.text(
        pos2(rect.left() + 12.0, rect.center().y),
        Align2::LEFT_CENTER,
        glyph,
        icons(18.0),
        ACCENT_TEXT,
    );
    let text_rect = Rect::from_min_max(
        pos2(rect.left() + 40.0, rect.top()),
        pos2(rect.right() - 12.0, rect.bottom()),
    );
    ui.scope_builder(
        egui::UiBuilder::new()
            .max_rect(text_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
        |ui| {
            ui.add(
                egui::Label::new(
                    egui::RichText::new(name)
                        .font(inter_medium(13.0))
                        .color(TEXT),
                )
                .truncate()
                .show_tooltip_when_elided(false),
            );
        },
    );
    resp.on_hover_text(name);
}

/// A thin bar: `frac` of it filled with `color`.
pub fn progress_bar(ui: &mut Ui, frac: f32, height: f32, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    paint_bar(ui.painter(), rect, frac, color);
}

pub fn paint_bar(painter: &egui::Painter, rect: Rect, frac: f32, color: Color32) {
    let r = (rect.height() / 2.0) as u8;
    painter.rect_filled(rect, r, BORDER);
    let frac = frac.clamp(0.0, 1.0);
    if frac > 0.0 {
        let mut fill = rect;
        fill.set_width((rect.width() * frac).max(rect.height()));
        painter.rect_filled(fill, r, color);
    }
}

/// A dashed outline along a rounded rectangle.
pub fn dashed_rect(painter: &egui::Painter, rect: Rect, radius: f32, color: Color32) {
    let rect = rect.shrink(0.5);
    let r = radius.min(rect.width() / 2.0).min(rect.height() / 2.0);
    let corners = [
        (pos2(rect.right() - r, rect.top() + r), -90.0f32),
        (pos2(rect.right() - r, rect.bottom() - r), 0.0),
        (pos2(rect.left() + r, rect.bottom() - r), 90.0),
        (pos2(rect.left() + r, rect.top() + r), 180.0),
    ];
    let mut path: Vec<Pos2> = Vec::new();
    for (center, start) in corners {
        for step in 0..=6 {
            let a = (start + 15.0 * step as f32).to_radians();
            path.push(center + r * vec2(a.cos(), a.sin()));
        }
    }
    path.push(path[0]);
    painter.extend(Shape::dashed_line(&path, Stroke::new(1.0, color), 4.0, 3.0));
}

/// A round avatar with centered text.
pub fn avatar(
    painter: &egui::Painter,
    center: Pos2,
    size: f32,
    fill: Color32,
    text: &str,
    fg: Color32,
) {
    painter.circle_filled(center, size / 2.0, fill);
    let font = inter_bold(if size > 30.0 { 13.0 } else { 12.0 });
    painter.text(center, Align2::CENTER_CENTER, text, font, fg);
}

/// A list row of `height`: filled and framed, or dimmed with a dashed frame.
pub fn row_frame(ui: &mut Ui, height: f32, dashed: bool) -> Rect {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    let painter = ui.painter();
    if dashed {
        painter.rect_filled(rect, R_CONTROL, SURFACE_DIM);
        dashed_rect(painter, rect, R_CONTROL as f32, BORDER_STRONG);
    } else {
        painter.rect(rect, R_CONTROL, SURFACE, border(), StrokeKind::Inside);
    }
    rect
}

/// Right-aligned lines at the right edge of `rect`, vertically centered as a block.
pub fn right_lines(painter: &egui::Painter, rect: Rect, lines: &[(String, FontId, Color32)]) {
    let galleys: Vec<_> = lines
        .iter()
        .map(|(t, f, c)| painter.layout_no_wrap(t.clone(), f.clone(), *c))
        .collect();
    let gap = 2.0;
    let total: f32 =
        galleys.iter().map(|g| g.size().y).sum::<f32>() + gap * (galleys.len() as f32 - 1.0);
    let mut y = rect.center().y - total / 2.0;
    for (g, (_, _, c)) in galleys.into_iter().zip(lines) {
        let h = g.size().y;
        painter.galley(pos2(rect.right() - 12.0 - g.size().x, y), g, *c);
        y += h + gap;
    }
}

/// A line with an info icon, in muted text.
pub fn hint(ui: &mut Ui, icon: &str, text: &str) {
    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new(icon)
                .font(icons(16.0))
                .color(TEXT_MUTED),
        );
        ui.label(
            egui::RichText::new(text)
                .font(inter(13.0))
                .color(TEXT_MUTED),
        );
    });
}
