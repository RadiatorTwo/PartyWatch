//! The window: share a film or join by code.

use crate::client::{self, ClientEvent};
use crate::code::JoinTarget;
use crate::host::{self, HostEvent};
use crate::mpv::{self, Launch};
use crate::proto::Link;
use eframe::egui::{self, Color32, RichText};
use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::time::Duration;
use tokio::runtime::Runtime;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

/// How long closing the window waits for sessions to say goodbye to their peers.
const CLOSE_GRACE: Duration = Duration::from_secs(2);
const VIDEO_EXTENSIONS: &[&str] = &["mkv", "mp4", "avi", "mov", "webm", "m4v", "ts"];

pub fn run() -> eframe::Result {
    let rt = Runtime::new().expect("tokio runtime");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([420.0, 300.0])
            .with_title("PartyWatch"),
        ..Default::default()
    };
    eframe::run_native(
        "PartyWatch",
        options,
        Box::new(|_| Ok(Box::new(App::new(rt)))),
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

enum View {
    Start,
    Hosting {
        name: String,
        ready: Option<Ready>,
        /// Link and progress in percent per viewer.
        viewers: BTreeMap<String, (Option<Link>, u8)>,
        /// Whether viewers may pause; the running host follows changes.
        viewer_pause: watch::Sender<bool>,
        /// Last pause or resume by a viewer, as shown.
        last_pause: Option<String>,
    },
    Joined {
        name: Option<String>,
        link: Option<Link>,
        /// Percent in the cache and connected other viewers.
        progress: Option<(u8, usize)>,
        pause_allowed: Option<bool>,
        host_ended: bool,
    },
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
            viewers: BTreeMap::new(),
            viewer_pause,
            last_pause: None,
        };
    }

    fn join(&mut self, ctx: &egui::Context) {
        let target = match JoinTarget::parse(&self.input) {
            Ok(t) => t,
            Err(e) => return self.error = Some(e.to_string()),
        };
        let launch = Self::launch();
        self.start(ctx, Msg::Client, |tx, stop| async move {
            client::run(target, true, &launch, tx, async {
                let _ = stop.await;
            })
            .await
        });
        self.view = View::Joined {
            name: None,
            link: None,
            progress: None,
            pause_allowed: None,
            host_ended: false,
        };
    }

    fn handle(&mut self, msg: Msg) {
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
                    last_pause,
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
                    viewers.insert(id, (link, progress));
                }
                HostEvent::ViewerLeft { id } => {
                    viewers.remove(&id);
                }
                HostEvent::ViewerPaused { id, paused } => {
                    let what = if paused { "pausiert" } else { "fortgesetzt" };
                    *last_pause = Some(format!("{id} hat {what}"));
                }
            },
            (
                Msg::Client(ev),
                View::Joined {
                    name,
                    link,
                    progress,
                    pause_allowed,
                    host_ended,
                },
            ) => match ev {
                ClientEvent::Connected { name: n } => *name = Some(n),
                ClientEvent::Link(l) => *link = l,
                ClientEvent::Progress { percent, peers } => *progress = Some((percent, peers)),
                ClientEvent::PauseAllowed(a) => *pause_allowed = Some(a),
                ClientEvent::HostEnded => *host_ended = true,
            },
            _ => {}
        }
    }

    fn start_view(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(24.0);
            if ui
                .add_sized([220.0, 36.0], egui::Button::new("Film teilen…"))
                .clicked()
                && let Some(file) = rfd::FileDialog::new()
                    .add_filter("Video", VIDEO_EXTENSIONS)
                    .pick_file()
            {
                self.share(ui.ctx(), file);
                return;
            }
            ui.add_space(16.0);
            ui.label("oder");
            ui.add_space(16.0);
            ui.horizontal(|ui| {
                ui.add_space((ui.available_width() - 300.0).max(0.0) / 2.0);
                ui.label("Code");
                let field = ui.add(
                    egui::TextEdit::singleline(&mut self.input)
                        .hint_text("XXXX-XXXX")
                        .desired_width(140.0),
                );
                let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.button("Beitreten").clicked() || enter {
                    self.join(ui.ctx());
                }
            });
            if let Some(err) = &self.error {
                ui.add_space(12.0);
                ui.colored_label(Color32::LIGHT_RED, err);
            }
        });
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

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        while let Ok((id, msg)) = self.rx.try_recv() {
            if id == self.session {
                self.handle(msg);
            }
        }
        if self.task.is_some() {
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }

        egui::CentralPanel::default_margins().show(ui, |ui| match &self.view {
            View::Start => self.start_view(ui),
            View::Hosting {
                name,
                ready,
                viewers,
                viewer_pause,
                last_pause,
            } => {
                ui.label(format!("Du teilst: {name}"));
                ui.add_space(8.0);
                match ready {
                    None => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Code wird vorbereitet…");
                        });
                    }
                    Some(r) => {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&r.code).monospace().size(32.0).strong());
                            if ui.button("Kopieren").clicked() {
                                ui.ctx().copy_text(r.code.clone());
                            }
                            if ui.small_button("Ticket kopieren").clicked() {
                                ui.ctx().copy_text(r.ticket.clone());
                            }
                        });
                        if !r.published {
                            ui.colored_label(
                                Color32::YELLOW,
                                "Code evtl. nicht auffindbar – im Zweifel Ticket kopieren",
                            );
                        }
                    }
                }
                ui.separator();
                ui.label("Zuschauer");
                if viewers.is_empty() {
                    ui.weak("Noch niemand da");
                }
                for (id, (link, progress)) in viewers {
                    let link = link.map_or("verbinde…".into(), |l| l.to_string());
                    ui.label(format!("{id}: {link} · {progress} %"));
                }
                ui.add_space(8.0);
                let mut allow = *viewer_pause.borrow();
                if ui
                    .checkbox(&mut allow, "Zuschauer dürfen pausieren")
                    .changed()
                {
                    viewer_pause.send_replace(allow);
                }
                if let Some(last) = last_pause {
                    ui.weak(last);
                }
                ui.add_space(8.0);
                if ui.button("Beenden").clicked() {
                    self.stop();
                }
            }
            View::Joined {
                name,
                link,
                progress,
                pause_allowed,
                host_ended,
            } => {
                let status = match (host_ended, name, link) {
                    (true, _, _) => "Host hat beendet".to_string(),
                    (false, None, _) => "Verbinde…".to_string(),
                    (false, Some(_), Some(l)) => format!("Verbunden ({l})"),
                    (false, Some(_), None) => "Verbunden".to_string(),
                };
                ui.heading(status);
                if let Some(n) = name {
                    ui.label(format!("Film: {n}"));
                }
                if let Some((p, n)) = progress {
                    ui.label(format!("Vorgeladen: {p} % · {n} Mit-Zuschauer"));
                }
                match pause_allowed {
                    Some(true) => ui.label("Pausieren im mpv-Fenster gilt für alle"),
                    Some(false) => ui.weak("Host hat Pausieren gesperrt"),
                    None => ui.label(""),
                };
                ui.add_space(8.0);
                let label = if *host_ended { "Zurück" } else { "Verlassen" };
                if ui.button(label).clicked() {
                    self.stop();
                }
            }
        });
    }
}
