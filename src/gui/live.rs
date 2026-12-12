//! Window sharing: the start card, the window list and the live status pieces.

use super::stats::{encoder_label, format_link, format_secs};
use super::theme::*;
use super::widgets::*;
use super::{App, Msg, View, rate_label, split_footer};
use crate::live::window::{self, WindowEntry};
use crate::proto::{Link, LiveStatus};
use eframe::egui::{
    self, Align, Align2, Color32, CursorIcon, FontId, Galley, Layout, RichText, Sense, Stroke,
    StrokeKind, Ui, UiBuilder, pos2, text::LayoutJob, text::TextWrapping, vec2,
};
use egui_phosphor::regular as icon;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

impl App {
    /// The "Fenster teilen" card; true when its button was clicked.
    pub(super) fn window_card(&self, ui: &mut Ui) -> bool {
        let (sub, enabled) = match &self.live_support {
            Ok(()) => (
                "Browser oder andere Anwendung live zeigen – mit ihrem Ton.",
                true,
            ),
            Err(e) => (e.as_str(), false),
        };
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                let (tile, _) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::hover());
                ui.painter().rect_filled(tile, R_CONTROL, ACCENT_SOFT);
                ui.painter().text(
                    tile.center(),
                    Align2::CENTER_CENTER,
                    icon::APP_WINDOW,
                    icons(18.0),
                    ACCENT_TEXT,
                );
                ui.vertical(|ui| {
                    ui.label(RichText::new("Fenster teilen").font(inter_semibold(15.0)));
                    ui.add_space(3.0);
                    let color = if enabled { TEXT_MUTED } else { WARN_TEXT };
                    ui.label(RichText::new(sub).font(inter(13.0)).color(color));
                });
            });
            ui.add_space(14.0);
            let size = vec2(ui.available_width(), 44.0);
            button(
                ui,
                Kind::Primary,
                None,
                "Fenster auswählen…",
                size,
                14.0,
                enabled,
            )
            .clicked()
        })
    }

    pub(super) fn pick_view(&mut self, ui: &mut Ui) {
        let View::Pick { windows } = &self.view else {
            return;
        };
        let mut chosen = None;
        let (mut refresh, mut cancel) = (false, false);
        let (content, footer) = split_footer(ui, 40.0);
        ui.scope_builder(UiBuilder::new().max_rect(content), |ui| {
            let count = format!("{} Fenster", windows.len());
            section_header(
                ui,
                "Fenster wählen",
                rich(&[(&count, inter(12.0), TEXT_MUTED)]),
            );
            ui.add_space(8.0);
            if windows.is_empty() {
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::hover());
                dashed_rect(ui.painter(), rect, R_CONTROL as f32, BORDER_STRONG);
                ui.painter().text(
                    pos2(rect.left() + 16.0, rect.center().y),
                    Align2::LEFT_CENTER,
                    "Keine Fenster gefunden.",
                    inter(13.0),
                    TEXT_MUTED,
                );
            } else {
                egui::ScrollArea::vertical()
                    .max_height((ui.available_height() - GAP - 20.0).max(56.0))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for (i, w) in windows.iter().enumerate() {
                            if i > 0 {
                                ui.add_space(6.0);
                            }
                            if window_row(ui, w) {
                                chosen = Some(w.clone());
                            }
                        }
                    });
            }
            ui.add_space(GAP);
            hint(
                ui,
                icon::INFO,
                "Zu hören ist nur diese Anwendung – beim Browser alle Tabs.",
            );
        });

        ui.scope_builder(
            UiBuilder::new()
                .max_rect(footer)
                .layout(Layout::right_to_left(Align::Center)),
            |ui| {
                let w = button_width(ui, false, "Abbrechen", 13.0, 16.0);
                cancel = button(
                    ui,
                    Kind::Secondary,
                    None,
                    "Abbrechen",
                    vec2(w, 40.0),
                    13.0,
                    true,
                )
                .clicked();
                let w = button_width(ui, true, "Aktualisieren", 13.0, 16.0);
                refresh = button(
                    ui,
                    Kind::Secondary,
                    Some(icon::ARROWS_CLOCKWISE),
                    "Aktualisieren",
                    vec2(w, 40.0),
                    13.0,
                    true,
                )
                .clicked();
            },
        );
        if let Some(w) = chosen {
            self.share_window(ui.ctx(), w);
        } else if cancel {
            self.view = View::Start;
        } else if refresh {
            self.view = View::Pick {
                windows: window::list(),
            };
        }
    }

    fn share_window(&mut self, ctx: &egui::Context, window: WindowEntry) {
        let name = window.title.clone();
        self.start(ctx, Msg::Host, |tx, stop| async move {
            crate::live::host::run(window, true, tx, async {
                let _ = stop.await;
            })
            .await
        });
        self.view = View::Hosting {
            name,
            ready: None,
            viewers: Vec::new(),
            joined: 0,
            // Unused: live viewers only pause for themselves.
            viewer_pause: watch::channel(true).0,
            last_pause: None,
            is_live: true,
            live: None,
        };
    }
}

/// A window to pick: title and process; true when clicked.
fn window_row(ui: &mut Ui, w: &WindowEntry) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 52.0), Sense::click());
    let hovered = resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
    let painter = ui.painter();
    let (fill, stroke) = if hovered {
        (mix(SURFACE, Color32::WHITE, 0.04), ACCENT)
    } else {
        (SURFACE, BORDER)
    };
    painter.rect(
        rect,
        R_CONTROL,
        fill,
        Stroke::new(1.0, stroke),
        StrokeKind::Inside,
    );
    let tile = egui::Rect::from_center_size(
        pos2(rect.left() + 12.0 + 16.0, rect.center().y),
        vec2(32.0, 32.0),
    );
    painter.rect_filled(tile, R_CONTROL, ACCENT_SOFT);
    painter.text(
        tile.center(),
        Align2::CENTER_CENTER,
        icon::APP_WINDOW,
        icons(16.0),
        ACCENT_TEXT,
    );
    let x = tile.right() + 12.0;
    let width = rect.right() - 12.0 - x;
    let title = elided(painter, &w.title, inter_semibold(13.0), TEXT, width);
    let process = elided(painter, &w.process, inter(12.0), TEXT_MUTED, width);
    painter.galley(pos2(x, rect.center().y - 1.0 - title.size().y), title, TEXT);
    painter.galley(pos2(x, rect.center().y + 2.0), process, TEXT_MUTED);
    let clicked = resp.clicked();
    resp.on_hover_text(&w.title);
    clicked
}

/// One line of `text`, cut with "…" at `width`.
fn elided(
    painter: &egui::Painter,
    text: &str,
    font: FontId,
    color: Color32,
    width: f32,
) -> Arc<Galley> {
    let mut job = LayoutJob::simple_singleline(text.into(), font, color);
    job.wrap = TextWrapping::truncate_at_width(width);
    painter.layout_job(job)
}

/// `1920×1080 · 30 fps · Hardware (NVENC)` below the shared window's name, or
/// `waiting` until the stream runs.
pub(super) fn status_line(ui: &mut Ui, status: Option<&LiveStatus>, waiting: &str) {
    ui.add_space(6.0);
    let text = match status.filter(|s| s.width > 0) {
        Some(s) => format!(
            "{}×{} · {} fps · {}",
            s.width,
            s.height,
            s.fps,
            encoder_label(s)
        ),
        None => waiting.to_string(),
    };
    ui.label(RichText::new(text).font(mono(12.0)).color(TEXT_MUTED));
}

/// Below a viewer's name on the host: `Rückstand 0,2 s` and, after drops, `⚠ 3 Aussetzer`.
pub(super) fn backlog_line(painter: &egui::Painter, r: egui::Rect, live: Option<(Duration, u32)>) {
    let Some((backlog, drops)) = live else {
        return;
    };
    let secs = format_secs(backlog.as_secs_f64());
    let job = rich(&[
        ("Rückstand ", inter(12.0), TEXT_MUTED),
        (&secs, mono(12.0), TEXT),
    ]);
    let galley = painter.layout_job(job);
    let end = r.left() + galley.size().x;
    let y = r.top() + 8.0;
    painter.galley(pos2(r.left(), y - galley.size().y / 2.0), galley, TEXT);
    if drops > 0 {
        painter.text(
            pos2(end + 10.0, y),
            Align2::LEFT_CENTER,
            format!("⚠ {drops} Aussetzer"),
            inter(12.0),
            WARN_TEXT,
        );
    }
}

/// The viewer's live connection: host path and rate, buffer, drops and viewer count.
/// Turns yellow after the first drop.
pub(super) fn connection_card(
    ui: &mut Ui,
    link: Option<&Link>,
    down: f64,
    status: Option<&LiveStatus>,
    buffer: Option<f64>,
    drops: u32,
) {
    let slow = drops > 0;
    let (fill, stroke) = if slow {
        (WARN_BG, WARN)
    } else {
        (SURFACE, BORDER)
    };
    tinted_card(ui, fill, stroke, |ui| {
        if slow {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(icon::WARNING)
                        .font(icons(16.0))
                        .color(WARN_TEXT),
                );
                ui.label(
                    RichText::new("Verbindung zu langsam")
                        .font(inter_semibold(13.0))
                        .color(WARN_TEXT),
                );
            });
            ui.add_space(10.0);
        }
        let path = link.map_or("Verbinde…".to_string(), format_link);
        ui.horizontal(|ui| {
            key(ui, "Host");
            ui.label(RichText::new(path).font(mono(12.0)).color(TEXT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                rate_label(ui, "↓", down, OK_TEXT);
            });
        });
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            key(ui, "Puffer");
            let secs = buffer.map_or("–".to_string(), format_secs);
            ui.label(RichText::new(secs).font(mono(12.0)).color(TEXT));
            ui.add_space(16.0);
            ui.label(
                RichText::new("Aussetzer")
                    .font(inter(13.0))
                    .color(TEXT_MUTED),
            );
            let color = if slow { WARN_TEXT } else { TEXT };
            ui.label(
                RichText::new(drops.to_string())
                    .font(mono(12.0))
                    .color(color),
            );
        });
        if let Some(s) = status {
            ui.add_space(8.0);
            ui.label(
                RichText::new(format!("{} Zuschauer", s.viewers))
                    .font(inter(13.0))
                    .color(TEXT_MUTED),
            );
        }
    });
}

/// A muted label in a fixed-width column, so the values line up.
fn key(ui: &mut Ui, text: &str) {
    ui.allocate_ui_with_layout(
        vec2(56.0, 18.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_width(56.0);
            ui.label(RichText::new(text).font(inter(13.0)).color(TEXT_MUTED));
        },
    );
}
