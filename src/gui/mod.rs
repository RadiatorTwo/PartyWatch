//! The window: share a film or join by code.

mod live;
mod stats;
mod theme;
mod widgets;

use crate::client::{self, ClientEvent, PeerLink};
use crate::code::JoinTarget;
use crate::host::{self, HostEvent};
use crate::live::window::WindowEntry;
use crate::mpv::{self, Launch};
use crate::proto::{Link, LiveStatus};
use eframe::egui::{
    self, Align, Align2, Color32, Layout, Margin, Rect, RichText, Sense, StrokeKind, Ui, UiBuilder,
    pos2, vec2,
};
use egui_phosphor::regular as icon;
use stats::{Rate, format_link, format_rate, is_zero};
use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use theme::*;
use tokio::runtime::Runtime;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;
use widgets::*;

/// How long closing the window waits for sessions to say goodbye to their peers.
const CLOSE_GRACE: Duration = Duration::from_secs(2);
const VIDEO_EXTENSIONS: &[&str] = &["mkv", "mp4", "avi", "mov", "webm", "m4v", "ts"];
/// How long a copy button says "Kopiert".
const COPIED_FOR: Duration = Duration::from_millis(1500);

pub fn run() -> eframe::Result {
    let rt = Runtime::new().expect("tokio runtime");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([WIDTH, 420.0])
            .with_resizable(false)
            .with_maximize_button(false)
            .with_title("PartyWatch"),
        ..Default::default()
    };
    eframe::run_native(
        "PartyWatch",
        options,
        Box::new(|cc| {
            theme::install(&cc.egui_ctx);
            Ok(Box::new(App::new(rt)))
        }),
    )
}

/// Messages from session tasks, tagged with the session they belong to.
enum Msg {
    Host(HostEvent),
    Client(ClientEvent),
    /// The session ended; `Some` carries the error to show.
    Ended(Option<String>),
}

struct Ready {
    code: String,
    ticket: String,
    published: bool,
}

/// A viewer as the host sees it.
struct ViewerRow {
    id: String,
    /// "Zuschauer N", in join order.
    number: usize,
    link: Option<Link>,
    progress: u8,
    /// What we send to the viewer.
    up: Rate,
    /// Live mode: media time queued for the viewer, and its drops so far.
    live: Option<(Duration, u32)>,
}

/// Another viewer as a viewer sees it.
struct PeerRow {
    peer: PeerLink,
    down: Rate,
    up: Rate,
}

enum View {
    Start,
    /// Choosing a window to share.
    Pick {
        windows: Vec<WindowEntry>,
    },
    Hosting {
        /// The film's file name, or the shared window's title.
        name: String,
        ready: Option<Ready>,
        /// In join order.
        viewers: Vec<ViewerRow>,
        joined: usize,
        /// Whether viewers may pause; the running host follows changes.
        viewer_pause: watch::Sender<bool>,
        /// Last pause or resume by a viewer: who, and whether paused.
        last_pause: Option<(String, bool)>,
        /// Sharing a window rather than a film.
        is_live: bool,
        /// Live mode: the stream's status once it runs.
        live: Option<LiveStatus>,
    },
    Joined {
        /// The room code joined with; `None` for a ticket.
        code: Option<String>,
        name: Option<String>,
        link: Option<Link>,
        /// What the host sends us.
        host_down: Rate,
        peers: Vec<PeerRow>,
        /// Percent in the cache.
        progress: u8,
        pause_allowed: Option<bool>,
        host_ended: bool,
        /// The host shares a window.
        live: bool,
        /// Live mode: the host's stream status.
        status: Option<LiveStatus>,
        /// Live mode: seconds in mpv's buffer.
        buffer: Option<f64>,
        /// Live mode: how often the host dropped data for us.
        drops: u32,
    },
}

#[derive(Clone, Copy, PartialEq)]
enum Copied {
    Code,
    Ticket,
}

struct App {
    // Dropped with the app: aborts every session task, which kills mpv.
    rt: Runtime,
    tx: UnboundedSender<(u64, Msg)>,
    rx: UnboundedReceiver<(u64, Msg)>,
    session: u64,
    task: Option<JoinHandle<()>>,
    /// Dropping or firing it asks the running session to close cleanly.
    stop: Option<oneshot::Sender<()>>,
    /// Sessions that were asked to stop and may still be closing.
    closing: Vec<JoinHandle<()>>,
    view: View,
    input: String,
    error: Option<String>,
    copied: Option<(Copied, Instant)>,
    /// Window height last asked for.
    height: f32,
    /// Whether this system can share a window, else why not.
    live_support: Result<(), String>,
}

impl App {
    fn new(rt: Runtime) -> Self {
        let (tx, rx) = unbounded_channel();
        Self {
            rt,
            tx,
            rx,
            session: 0,
            task: None,
            stop: None,
            closing: Vec::new(),
            view: View::Start,
            input: String::new(),
            error: None,
            copied: None,
            height: 420.0,
            live_support: crate::live::window::supported(),
        }
    }

    fn launch() -> Launch {
        Launch {
            bin: std::env::var("PARTYWATCH_MPV").unwrap_or_else(|_| mpv::bundled_or_path()),
            extra: Vec::new(),
        }
    }

    /// Runs a session on the runtime and forwards its events, wrapped by `wrap`.
    fn start<E, F>(
        &mut self,
        ctx: &egui::Context,
        wrap: fn(E) -> Msg,
        session: impl FnOnce(UnboundedSender<E>, oneshot::Receiver<()>) -> F,
    ) where
        E: Send + 'static,
        F: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        self.stop();
        self.session += 1;
        self.error = None;
        let (id, tx, ctx) = (self.session, self.tx.clone(), ctx.clone());
        let (etx, mut erx) = unbounded_channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        self.stop = Some(stop_tx);
        let fut = session(etx, stop_rx);
        self.task = Some(self.rt.spawn(async move {
            let forward = async {
                while let Some(ev) = erx.recv().await {
                    let _ = tx.send((id, wrap(ev)));
                    ctx.request_repaint();
                }
            };
            let (res, ()) = tokio::join!(fut, forward);
            let _ = tx.send((id, Msg::Ended(res.err().map(|e| format!("{e:#}")))));
            ctx.request_repaint();
        }));
    }

    /// Asks the running session to close; it finishes in the background.
    fn stop(&mut self) {
        self.stop = None;
        self.closing.retain(|t| !t.is_finished());
        self.closing.extend(self.task.take());
        self.view = View::Start;
    }

    fn share(&mut self, ctx: &egui::Context, file: PathBuf) {
        let name = file
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        let launch = Self::launch();
        let (viewer_pause, allowed) = watch::channel(true);
        self.start(ctx, Msg::Host, |tx, stop| async move {
            host::run(file, true, &launch, allowed, tx, async {
                let _ = stop.await;
            })
            .await
        });
        self.view = View::Hosting {
            name,
            ready: None,
            viewers: Vec::new(),
            joined: 0,
            viewer_pause,
            last_pause: None,
            is_live: false,
            live: None,
        };
    }

    fn join(&mut self, ctx: &egui::Context) {
        let target = match JoinTarget::parse(&self.input) {
            Ok(t) => t,
            Err(e) => return self.error = Some(e.to_string()),
        };
        let code = match &target {
            JoinTarget::Code(c) => Some(c.to_string()),
            JoinTarget::Ticket(_) => None,
        };
        let launch = Self::launch();
        self.start(ctx, Msg::Client, |tx, stop| async move {
            client::run(target, true, &launch, tx, async {
                let _ = stop.await;
            })
            .await
        });
        self.view = View::Joined {
            code,
            name: None,
            link: None,
            host_down: Rate::default(),
            peers: Vec::new(),
            progress: 0,
            pause_allowed: None,
            host_ended: false,
            live: false,
            status: None,
            buffer: None,
            drops: 0,
        };
    }

    fn handle(&mut self, msg: Msg) {
        let now = Instant::now();
        match (msg, &mut self.view) {
            (Msg::Ended(err), view) => {
                let keep = matches!(
                    view,
                    View::Joined {
                        host_ended: true,
                        ..
                    }
                ) && err.is_none();
                self.task = None;
                if !keep {
                    self.view = View::Start;
                    self.error = err;
                }
            }
            (
                Msg::Host(ev),
                View::Hosting {
                    ready,
                    viewers,
                    joined,
                    last_pause,
                    live,
                    ..
                },
            ) => match ev {
                HostEvent::Ready {
                    code,
                    ticket,
                    published,
                } => {
                    *ready = Some(Ready {
                        code,
                        ticket,
                        published,
                    })
                }
                HostEvent::Viewer { id, link, progress } => {
                    let row = match viewers.iter().position(|v| v.id == id) {
                        Some(i) => &mut viewers[i],
                        None => {
                            *joined += 1;
                            viewers.push(ViewerRow {
                                id,
                                number: *joined,
                                link: None,
                                progress: 0,
                                up: Rate::default(),
                                live: None,
                            });
                            viewers.last_mut().unwrap()
                        }
                    };
                    if let Some(l) = link {
                        row.up.update(l.sent, now);
                    }
                    row.link = link;
                    row.progress = progress;
                }
                HostEvent::ViewerLeft { id } => {
                    viewers.retain(|v| v.id != id);
                }
                HostEvent::ViewerPaused { id, paused } => {
                    *last_pause = Some((id, paused));
                }
                HostEvent::Live(s) => *live = Some(s),
                HostEvent::ViewerLive { id, backlog, drops } => {
                    // Before the viewer's row exists it is ignored; the next update fills it.
                    if let Some(row) = viewers.iter_mut().find(|v| v.id == id) {
                        row.live = Some((backlog, drops));
                    }
                }
            },
            (
                Msg::Client(ev),
                View::Joined {
                    name,
                    link,
                    host_down,
                    peers,
                    progress,
                    pause_allowed,
                    host_ended,
                    live,
                    status,
                    buffer,
                    drops,
                    ..
                },
            ) => match ev {
                ClientEvent::Connected { name: n, live: l } => {
                    *name = Some(n);
                    *live = l;
                }
                ClientEvent::Link(l) => {
                    if let Some(l) = l {
                        host_down.update(l.received, now);
                    }
                    *link = l;
                }
                ClientEvent::Peers(list) => {
                    let mut old: HashMap<String, PeerRow> = std::mem::take(peers)
                        .into_iter()
                        .map(|p| (p.peer.id.clone(), p))
                        .collect();
                    *peers = list
                        .into_iter()
                        .map(|peer| {
                            let mut row = old.remove(&peer.id).unwrap_or(PeerRow {
                                peer: peer.clone(),
                                down: Rate::default(),
                                up: Rate::default(),
                            });
                            if let Some(l) = peer.link {
                                row.down.update(l.received, now);
                                row.up.update(l.sent, now);
                            }
                            row.peer = peer;
                            row
                        })
                        .collect();
                }
                ClientEvent::Progress { percent, .. } => *progress = percent,
                ClientEvent::PauseAllowed(a) => *pause_allowed = Some(a),
                ClientEvent::HostEnded => *host_ended = true,
                ClientEvent::Live(s) => *status = Some(s),
                ClientEvent::Buffer(b) => *buffer = Some(b),
                ClientEvent::Drops(n) => *drops = n,
            },
            _ => {}
        }
    }

    /// The window height the current view wants.
    fn wanted_height(&self) -> f32 {
        match &self.view {
            View::Start => 560.0 + if self.error.is_some() { 36.0 } else { 0.0 },
            View::Pick { .. } => 560.0,
            View::Hosting {
                ready,
                viewers,
                is_live,
                ..
            } => {
                let warn = ready.as_ref().is_some_and(|r| !r.published);
                let base = if viewers.is_empty() { 420.0 } else { 600.0 };
                base + if warn { 22.0 } else { 0.0 } + if *is_live { 22.0 } else { 0.0 }
            }
            View::Joined { live: true, .. } => 460.0,
            View::Joined { .. } => 500.0,
        }
    }

    fn copied(&self, what: Copied) -> bool {
        self.copied
            .is_some_and(|(w, at)| w == what && at.elapsed() < COPIED_FOR)
    }

    fn start_view(&mut self, ui: &mut Ui) {
        // Head.
        ui.horizontal(|ui| {
            let (tile, _) = ui.allocate_exact_size(vec2(40.0, 40.0), Sense::hover());
            ui.painter().rect_filled(tile, 12, ACCENT);
            ui.painter().text(
                tile.center(),
                Align2::CENTER_CENTER,
                icon::MONITOR_PLAY,
                icons(22.0),
                Color32::WHITE,
            );
            ui.add_space(4.0);
            ui.vertical(|ui| {
                ui.add_space(1.0);
                ui.label(
                    RichText::new("PartyWatch")
                        .font(inter_bold(19.0))
                        .color(TEXT),
                );
                ui.add_space(2.0);
                ui.label(
                    RichText::new("Filme gemeinsam schauen – synchron")
                        .font(inter(13.0))
                        .color(TEXT_MUTED),
                );
            });
        });
        ui.add_space(18.0);

        // Share.
        let mut pick = false;
        card(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                let (tile, _) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::hover());
                ui.painter().rect_filled(tile, R_CONTROL, ACCENT_SOFT);
                ui.painter().text(
                    tile.center(),
                    Align2::CENTER_CENTER,
                    icon::UPLOAD_SIMPLE,
                    icons(18.0),
                    ACCENT_TEXT,
                );
                ui.vertical(|ui| {
                    ui.label(RichText::new("Film teilen").font(inter_semibold(15.0)));
                    ui.add_space(3.0);
                    ui.label(
                        RichText::new("Datei wählen, Code an Freunde schicken.")
                            .font(inter(13.0))
                            .color(TEXT_MUTED),
                    );
                });
            });
            ui.add_space(14.0);
            let size = vec2(ui.available_width(), 44.0);
            pick = button(ui, Kind::Primary, None, "Film auswählen…", size, 14.0, true).clicked();
        });
        if pick
            && let Some(file) = rfd::FileDialog::new()
                .add_filter("Video", VIDEO_EXTENSIONS)
                .pick_file()
        {
            self.share(ui.ctx(), file);
            return;
        }
        ui.add_space(12.0);
        if self.window_card(ui) {
            self.view = View::Pick {
                windows: crate::live::window::list(),
            };
            return;
        }
        ui.add_space(18.0);

        // "oder"
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 14.0), Sense::hover());
        let word = ui
            .painter()
            .layout_job(caps("oder", inter_medium(12.0), TEXT_FAINT));
        let half = word.size().x / 2.0 + 12.0;
        let (c, y) = (rect.center().x, rect.center().y);
        let line = egui::Stroke::new(1.0, BORDER);
        ui.painter().hline(rect.left()..=c - half, y, line);
        ui.painter().hline(c + half..=rect.right(), y, line);
        ui.painter().galley(
            pos2(c - word.size().x / 2.0, y - word.size().y / 2.0),
            word,
            TEXT_FAINT,
        );
        ui.add_space(18.0);

        // Join.
        let mut join = false;
        card(ui, |ui| {
            ui.label(RichText::new("Einladungscode").font(inter_semibold(13.0)));
            ui.add_space(10.0);
            let valid = JoinTarget::parse(&self.input).is_ok();
            ui.horizontal(|ui| {
                let button_w = button_width(ui, false, "Beitreten", 14.0, 18.0);
                let field_w = ui.available_width() - button_w - 8.0;
                join |= code_field(ui, &mut self.input, field_w) && valid;
                let size = vec2(button_w, 44.0);
                join |= button(ui, Kind::Secondary, None, "Beitreten", size, 14.0, valid).clicked();
            });
        });
        if join {
            self.join(ui.ctx());
        }
        if let Some(err) = &self.error {
            ui.add_space(12.0);
            ui.label(RichText::new(err).font(inter(13.0)).color(DANGER_TEXT));
        }
    }

    fn host_view(&mut self, ui: &mut Ui) {
        let View::Hosting {
            name,
            ready,
            viewers,
            viewer_pause,
            last_pause,
            is_live,
            live: status,
            ..
        } = &self.view
        else {
            return;
        };
        let mut stop = false;
        let mut copy = None;
        let (content, footer) = split_footer(ui, 40.0);
        ui.scope_builder(UiBuilder::new().max_rect(content), |ui| {
            section_label(ui, "Du teilst");
            ui.add_space(6.0);
            if *is_live {
                file_chip(ui, icon::APP_WINDOW, name);
                live::status_line(ui, status.as_ref(), "Aufnahme startet…");
            } else {
                file_chip(ui, icon::FILM_STRIP, name);
            }
            ui.add_space(GAP);

            card(ui, |ui| match ready {
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new("Code wird vorbereitet…").color(TEXT_MUTED));
                    });
                }
                Some(r) => {
                    ui.label(
                        RichText::new("Einladungscode – an Freunde schicken")
                            .font(inter(13.0))
                            .color(TEXT_MUTED),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(&r.code)
                            .font(mono_bold(34.0))
                            .color(Color32::WHITE),
                    );
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        let size = vec2((ui.available_width() - 8.0) / 2.0, 40.0);
                        let (text, kind) = if self.copied(Copied::Code) {
                            ("Kopiert", icon::CHECK)
                        } else {
                            ("Code kopieren", icon::COPY)
                        };
                        if button(ui, Kind::Primary, Some(kind), text, size, 13.0, true).clicked() {
                            ui.ctx().copy_text(r.code.clone());
                            copy = Some(Copied::Code);
                        }
                        let (text, kind) = if self.copied(Copied::Ticket) {
                            ("Kopiert", icon::CHECK)
                        } else {
                            ("Ticket kopieren", icon::TICKET)
                        };
                        if button(ui, Kind::Secondary, Some(kind), text, size, 13.0, true)
                            .clicked()
                        {
                            ui.ctx().copy_text(r.ticket.clone());
                            copy = Some(Copied::Ticket);
                        }
                    });
                    if !r.published {
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("Code evtl. nicht auffindbar – im Zweifel Ticket kopieren")
                                .font(inter(12.0))
                                .color(WARN_TEXT),
                        );
                    }
                }
            });
            ui.add_space(GAP);

            let muted = |t: &'static str| (t, inter(12.0), TEXT_MUTED);
            let total: f64 = viewers.iter().map(|v| v.up.get()).sum();
            let right = if viewers.is_empty() {
                rich(&[muted("0 verbunden")])
            } else {
                let count = format!("{} verbunden · ", viewers.len());
                let rate = format!("↑ {}", format_rate(total));
                rich(&[
                    (&count, inter(12.0), TEXT_MUTED),
                    (&rate, mono(12.0), ACCENT_TEXT),
                    muted(" gesamt"),
                ])
            };
            section_header(ui, "Zuschauer", right);
            ui.add_space(8.0);

            if viewers.is_empty() {
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::hover());
                dashed_rect(ui.painter(), rect, R_CONTROL as f32, BORDER_STRONG);
                let dot = pos2(rect.left() + 18.0, rect.center().y);
                ui.painter().circle_filled(dot, 4.0, WARN);
                ui.painter().text(
                    pos2(rect.left() + 32.0, rect.center().y),
                    Align2::LEFT_CENTER,
                    "Warte auf Zuschauer…",
                    inter(13.0),
                    TEXT_MUTED,
                );
            } else {
                let below = 8.0 + 16.0 + if last_pause.is_some() { 20.0 } else { 0.0 };
                egui::ScrollArea::vertical()
                    .max_height((ui.available_height() - below).max(56.0))
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for (i, v) in viewers.iter().enumerate() {
                            if i > 0 {
                                ui.add_space(6.0);
                            }
                            viewer_row(ui, v, *is_live);
                        }
                    });
                ui.add_space(8.0);
                let text = if *is_live {
                    "↑ = was du an diesen Zuschauer sendest."
                } else {
                    "↑ = was du an diesen Zuschauer sendest. Zuschauer laden zusätzlich voneinander."
                };
                ui.label(RichText::new(text).font(inter(12.0)).color(TEXT_MUTED));
                if let Some((id, paused)) = last_pause {
                    let who = viewers
                        .iter()
                        .find(|v| &v.id == id)
                        .map_or(id.clone(), |v| format!("Zuschauer {}", v.number));
                    let what = if *paused { "pausiert" } else { "fortgesetzt" };
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("{who} hat {what}"))
                            .font(inter(12.0))
                            .color(TEXT_MUTED),
                    );
                }
            }
        });

        ui.scope_builder(
            UiBuilder::new()
                .max_rect(footer)
                .layout(Layout::left_to_right(Align::Center)),
            |ui| {
                // Viewers only pause for themselves in live mode.
                let mut allow = *viewer_pause.borrow();
                if !*is_live && toggle(ui, &mut allow, "Zuschauer dürfen pausieren").changed() {
                    viewer_pause.send_replace(allow);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let w = button_width(ui, false, "Teilen beenden", 13.0, 16.0);
                    stop = button(
                        ui,
                        Kind::DangerGhost,
                        None,
                        "Teilen beenden",
                        vec2(w, 40.0),
                        13.0,
                        true,
                    )
                    .clicked();
                });
            },
        );
        if let Some(c) = copy {
            self.copied = Some((c, Instant::now()));
        }
        if stop {
            self.stop();
        }
    }

    fn viewer_view(&mut self, ui: &mut Ui) {
        let View::Joined {
            code,
            name,
            link,
            host_down,
            peers,
            progress,
            pause_allowed,
            host_ended,
            live: is_live,
            status,
            buffer,
            drops,
        } = &self.view
        else {
            return;
        };
        let mut leave = false;
        let (content, footer) = split_footer(ui, 40.0);
        ui.scope_builder(UiBuilder::new().max_rect(content), |ui| {
            ui.horizontal(|ui| {
                let (text, dot, bg, fg) = match (host_ended, name) {
                    (true, _) => ("Host hat beendet", DANGER, DANGER_BG, DANGER_TEXT),
                    (false, None) => ("Verbinde…", WARN, WARN_BG, WARN_TEXT),
                    (false, Some(_)) => ("Verbunden", OK, OK_BG, OK_TEXT),
                };
                status_pill(ui, text, dot, bg, fg);
                if let Some(code) = code {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(rich(&[
                            ("Code ", inter(12.0), TEXT_MUTED),
                            (code, mono(12.0), TEXT),
                        ]));
                    });
                }
            });
            ui.add_space(GAP);

            let name = name.as_deref().unwrap_or("…");
            if *is_live {
                section_label(ui, "Live");
                ui.add_space(6.0);
                file_chip(ui, icon::APP_WINDOW, name);
                live::status_line(ui, status.as_ref(), "…");
                ui.add_space(GAP);
                live::connection_card(
                    ui,
                    link.as_ref(),
                    host_down.get(),
                    status.as_ref(),
                    *buffer,
                    *drops,
                );
                ui.add_space(GAP);
                hint(
                    ui,
                    icon::INFO,
                    "Pausieren gilt nur für dich – danach geht es live weiter.",
                );
                return;
            }
            section_label(ui, "Film");
            ui.add_space(6.0);
            file_chip(ui, icon::FILM_STRIP, name);
            ui.add_space(GAP);

            let down_total = host_down.get() + peers.iter().map(|p| p.down.get()).sum::<f64>();
            let up_total: f64 = peers.iter().map(|p| p.up.get()).sum();
            card(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Vorgeladen").font(inter_semibold(13.0)));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new(format!("{progress} %")).font(mono(13.0)));
                    });
                });
                ui.add_space(10.0);
                progress_bar(ui, *progress as f32 / 100.0, 8.0, ACCENT);
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 16.0;
                    rate_label(ui, "↓", down_total, OK_TEXT);
                    rate_label(ui, "↑", up_total, ACCENT_TEXT);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(RichText::new("gesamt").font(mono(12.0)).color(TEXT_MUTED));
                    });
                });
            });
            ui.add_space(GAP);

            let others = format!("Host + {} Mit-Zuschauer", peers.len());
            section_header(ui, "Peers", rich(&[(&others, inter(12.0), TEXT_MUTED)]));
            ui.add_space(8.0);
            egui::ScrollArea::vertical()
                .max_height((ui.available_height() - 30.0).max(48.0))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    host_row(ui, link.as_ref(), host_down.get());
                    for p in peers {
                        ui.add_space(6.0);
                        peer_row(ui, p);
                    }
                });
            ui.add_space(GAP);
            let text = match pause_allowed {
                Some(false) => "Host hat Pausieren gesperrt.",
                _ => "Pausieren im mpv-Fenster gilt für alle.",
            };
            hint(ui, icon::INFO, text);
        });

        ui.scope_builder(
            UiBuilder::new()
                .max_rect(footer)
                .layout(Layout::right_to_left(Align::Center)),
            |ui| {
                let label = if *host_ended { "Zurück" } else { "Verlassen" };
                let w = button_width(ui, true, label, 13.0, 16.0);
                leave = button(
                    ui,
                    Kind::Secondary,
                    Some(icon::SIGN_OUT),
                    label,
                    vec2(w, 40.0),
                    13.0,
                    true,
                )
                .clicked();
            },
        );
        if leave {
            self.stop();
        }
    }
}

/// Splits the remaining space into content and a footer of `height` at the bottom.
fn split_footer(ui: &Ui, height: f32) -> (Rect, Rect) {
    let all = ui.available_rect_before_wrap();
    let footer = Rect::from_min_max(pos2(all.left(), all.bottom() - height), all.max);
    let content = Rect::from_min_max(all.min, pos2(all.right(), footer.top() - GAP));
    (content, footer)
}

/// The room code field: uppercase, dash after four characters. Returns true when Enter
/// was pressed in it.
fn code_field(ui: &mut Ui, input: &mut String, width: f32) -> bool {
    let id = ui.scope_id().with("join-code");
    let (rect, _) = ui.allocate_exact_size(vec2(width, 44.0), Sense::hover());
    let focused = ui.memory(|m| m.has_focus(id));
    let stroke = if focused { ACCENT } else { BORDER_STRONG };
    ui.painter().rect(
        rect,
        R_CONTROL,
        INPUT_BG,
        egui::Stroke::new(1.0, stroke),
        StrokeKind::Inside,
    );
    let inner = rect.shrink2(vec2(14.0, 0.0));
    let mut ui = ui.new_child(
        UiBuilder::new()
            .max_rect(inner)
            .layout(Layout::left_to_right(Align::Center)),
    );
    let mut out = egui::TextEdit::singleline(input)
        .id(id)
        .frame(egui::Frame::NONE)
        .font(mono(16.0))
        .text_color(TEXT)
        .hint_text(
            RichText::new("XXXX-XXXX")
                .font(mono(16.0))
                .color(PLACEHOLDER),
        )
        .desired_width(inner.width())
        .show(&mut ui);
    if out.response.changed() {
        let formatted = format_code(input);
        if formatted != *input {
            *input = formatted;
            let end = egui::text::CCursor::new(input.chars().count());
            out.state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::one(end)));
            out.state.store(ui.ctx(), id);
        }
    }
    out.response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))
}

/// Uppercases a typed room code, drops other characters and puts the dash after four
/// characters, at most `XXXX-XXXX`. A pasted ticket stays as it is.
fn format_code(input: &str) -> String {
    if input
        .trim_start()
        .to_ascii_lowercase()
        .starts_with("endpoint")
    {
        return input.trim().to_string();
    }
    let chars: Vec<char> = input
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .take(8)
        .collect();
    let mut out: String = chars.iter().take(4).collect();
    if chars.len() > 4 {
        out.push('-');
        out.extend(&chars[4..]);
    }
    out
}

/// `↓ 4,8 MB/s` in `color`, or muted when nothing flows.
fn rate_label(ui: &mut Ui, arrow: &str, rate: f64, color: Color32) {
    let color = if is_zero(rate) { TEXT_MUTED } else { color };
    ui.label(
        RichText::new(format!("{arrow} {}", format_rate(rate)))
            .font(mono(12.0))
            .color(color),
    );
}

fn rate_line(arrow: &str, rate: f64, size: f32, color: Color32) -> (String, egui::FontId, Color32) {
    let color = if is_zero(rate) { TEXT_MUTED } else { color };
    (format!("{arrow} {}", format_rate(rate)), mono(size), color)
}

/// Left part of a list row: avatar, name, and below it a status line or bar.
fn row_left(
    painter: &egui::Painter,
    rect: Rect,
    avatar_size: f32,
    (avatar_fill, avatar_text, avatar_fg): (Color32, &str, Color32),
    name: (&str, Color32),
    below: impl FnOnce(&egui::Painter, Rect),
) {
    let center = pos2(rect.left() + 12.0 + avatar_size / 2.0, rect.center().y);
    avatar(
        painter,
        center,
        avatar_size,
        avatar_fill,
        avatar_text,
        avatar_fg,
    );
    let x = rect.left() + 12.0 + avatar_size + 12.0;
    painter.text(
        pos2(x, rect.center().y - 1.0),
        Align2::LEFT_BOTTOM,
        name.0,
        inter_semibold(13.0),
        name.1,
    );
    below(
        painter,
        Rect::from_min_max(
            pos2(x, rect.center().y + 2.0),
            pos2(rect.right(), rect.bottom()),
        ),
    );
}

/// A viewer as the host sees it; `live` shows backlog and drops instead of preloading.
fn viewer_row(ui: &mut Ui, v: &ViewerRow, live: bool) {
    let connecting = v.link.is_none();
    let rect = row_frame(ui, 56.0, connecting);
    let painter = ui.painter();
    let label = format!("Zuschauer {}", v.number);
    let number = v.number.to_string();
    // The middle column ends before the rates.
    let mid_right = rect.right() - 12.0 - 104.0;
    if connecting {
        row_left(
            painter,
            rect,
            32.0,
            (IDLE_AVATAR, &number, TEXT_FAINT),
            (&label, IDLE_NAME),
            |p, r| {
                p.text(
                    r.left_top(),
                    Align2::LEFT_TOP,
                    "Verbindet…",
                    inter(12.0),
                    TEXT_MUTED,
                );
            },
        );
        painter.text(
            pos2(rect.right() - 12.0, rect.center().y),
            Align2::RIGHT_CENTER,
            "–",
            mono(12.0),
            TEXT_FAINT,
        );
        return;
    }
    let preloading = !live && v.progress < 100;
    row_left(
        painter,
        rect,
        32.0,
        (ACCENT_SOFT, &number, ACCENT_TEXT),
        (&label, TEXT),
        |p, r| {
            if live {
                live::backlog_line(p, r, v.live);
            } else if preloading {
                let bar = Rect::from_min_max(
                    pos2(r.left(), r.top() + 4.0),
                    pos2(mid_right, r.top() + 8.0),
                );
                paint_bar(p, bar, v.progress as f32 / 100.0, WARN);
            } else {
                p.circle_filled(pos2(r.left() + 3.5, r.top() + 8.0), 3.5, OK);
                p.text(
                    pos2(r.left() + 13.0, r.top() + 8.0),
                    Align2::LEFT_CENTER,
                    "Synchron",
                    inter(12.0),
                    OK_TEXT,
                );
            }
        },
    );
    if preloading {
        painter.text(
            pos2(mid_right, rect.center().y - 1.0),
            Align2::RIGHT_BOTTOM,
            format!("Lädt vor · {} %", v.progress),
            inter(12.0),
            WARN_TEXT,
        );
    }
    let link = v.link.as_ref().map(format_link).unwrap_or_default();
    right_lines(
        painter,
        rect,
        &[
            rate_line("↑", v.up.get(), 13.0, ACCENT_TEXT),
            (link, mono(12.0), TEXT_MUTED),
        ],
    );
}

fn host_row(ui: &mut Ui, link: Option<&Link>, down: f64) {
    let rect = row_frame(ui, 48.0, false);
    let painter = ui.painter();
    let sub = link.map_or("Verbinde…".to_string(), format_link);
    row_left(
        painter,
        rect,
        28.0,
        (ACCENT, "H", Color32::WHITE),
        ("Host", TEXT),
        |p, r| {
            p.text(r.left_top(), Align2::LEFT_TOP, sub, inter(12.0), TEXT_MUTED);
        },
    );
    right_lines(painter, rect, &[rate_line("↓", down, 13.0, OK_TEXT)]);
}

fn peer_row(ui: &mut Ui, p: &PeerRow) {
    let connecting = p.peer.link.is_none();
    let rect = row_frame(ui, 48.0, connecting);
    let painter = ui.painter();
    let label = format!("Zuschauer {}", p.peer.number);
    let number = p.peer.number.to_string();
    let (avatar, name) = if connecting {
        (
            (IDLE_AVATAR, number.as_str(), TEXT_FAINT),
            (label.as_str(), IDLE_NAME),
        )
    } else {
        (
            (ACCENT_SOFT, number.as_str(), ACCENT_TEXT),
            (label.as_str(), TEXT),
        )
    };
    let sub = p
        .peer
        .link
        .as_ref()
        .map_or("Verbindet…".to_string(), format_link);
    row_left(painter, rect, 28.0, avatar, name, |pt, r| {
        pt.text(r.left_top(), Align2::LEFT_TOP, sub, inter(12.0), TEXT_MUTED);
    });
    if connecting {
        painter.text(
            pos2(rect.right() - 12.0, rect.center().y),
            Align2::RIGHT_CENTER,
            "–",
            mono(12.0),
            TEXT_FAINT,
        );
    } else {
        right_lines(
            painter,
            rect,
            &[
                rate_line("↓", p.down.get(), 12.0, OK_TEXT),
                rate_line("↑", p.up.get(), 12.0, ACCENT_TEXT),
            ],
        );
    }
}

impl eframe::App for App {
    fn on_exit(&mut self) {
        self.stop();
        let closing = std::mem::take(&mut self.closing);
        self.rt.block_on(async {
            let _ =
                tokio::time::timeout(CLOSE_GRACE, futures_util::future::join_all(closing)).await;
        });
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        while let Ok((id, msg)) = self.rx.try_recv() {
            if id == self.session {
                self.handle(msg);
            }
        }
        if self.task.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
        let height = self.wanted_height();
        if height != self.height {
            self.height = height;
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::InnerSize(vec2(WIDTH, height)));
        }

        let top = if matches!(self.view, View::Start) {
            26
        } else {
            22
        };
        let frame = egui::Frame::new().fill(BG).inner_margin(Margin {
            left: PAD_X as i8,
            right: PAD_X as i8,
            top,
            bottom: top,
        });
        egui::CentralPanel::default_margins()
            .frame(frame)
            .show(ui, |ui| match &self.view {
                View::Start => self.start_view(ui),
                View::Pick { .. } => self.pick_view(ui),
                View::Hosting { .. } => self.host_view(ui),
                View::Joined { .. } => self.viewer_view(ui),
            });
    }
}

#[cfg(test)]
mod tests {
    use super::format_code;

    #[test]
    fn code_field_formats_as_typed() {
        assert_eq!(format_code("yg"), "YG");
        assert_eq!(format_code("yggs"), "YGGS");
        assert_eq!(format_code("yggs6"), "YGGS-6");
        assert_eq!(format_code("YGGS-68kp"), "YGGS-68KP");
        assert_eq!(format_code("YGGS-68KPX"), "YGGS-68KP");
        assert_eq!(format_code("yg gs 68 kp"), "YGGS-68KP");
        // Deleting the char after the dash leaves no trailing dash.
        assert_eq!(format_code("YGGS-"), "YGGS");
        assert_eq!(format_code(" endpointabc123 "), "endpointabc123");
    }
}
