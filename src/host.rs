use crate::code::RoomCode;
use crate::ledger::Ledger;
use crate::mpv::{Launch, Mpv};
use crate::piece::{Bitmap, piece_count, piece_span};
use crate::proto::{
    self, Ctl, Have, Info, Kind, Link, LiveStatus, Need, Open, PieceStatus, Request, State,
};
use crate::serve::{self, Server, Store};
use anyhow::{Context, Result};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, EndpointId};
use iroh_tickets::endpoint::EndpointTicket;
use std::io::{Read, Seek};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc::UnboundedSender, mpsc::unbounded_channel, watch};
use tokio::task::JoinSet;
use tracing::warn;

const POLL: Duration = Duration::from_millis(500);
const PUBLISH_BUDGET: Duration = Duration::from_secs(15);
/// Often enough for the window to show smooth transfer rates.
const LINK_EVERY: Duration = Duration::from_millis(250);
/// Prefetch pieces the host sends at once; playback pieces are not limited.
const PREFETCH_SLOTS: usize = 2;

#[derive(Debug, Clone)]
pub enum HostEvent {
    /// The room is open. `published` is false if the code may not resolve yet.
    Ready {
        code: String,
        ticket: String,
        published: bool,
    },
    /// A viewer is connected; sent four times a second with the current path, the
    /// bytes exchanged so far and how much of the film the viewer has, in percent.
    Viewer {
        id: String,
        link: Option<Link>,
        progress: u8,
    },
    ViewerLeft {
        id: String,
    },
    /// A viewer paused (`true`) or resumed for everyone.
    ViewerPaused {
        id: String,
        paused: bool,
    },
    /// Live mode: the stream's status, with the viewer count filled in; sent on every change.
    Live(LiveStatus),
    /// Live mode: sent with every `Viewer` event. `backlog` is the media time queued for
    /// the viewer, `drops` how often its queue was dropped to the next keyframe.
    ViewerLive {
        id: String,
        backlog: Duration,
        drops: u32,
    },
}

/// Hosts `file` until mpv is closed or `stop` completes, then closes the connections
/// cleanly so viewers notice at once. `viewer_pause` says whether viewers may pause and
/// resume; the host's own mpv always has the last word. Dropping the future also ends everything, mpv
/// included, but viewers then only notice after the QUIC idle timeout.
pub async fn run(
    file: PathBuf,
    relay: bool,
    mpv: &Launch,
    viewer_pause: watch::Receiver<bool>,
    events: UnboundedSender<HostEvent>,
    stop: impl Future<Output = ()>,
) -> Result<()> {
    let size = std::fs::metadata(&file)
        .with_context(|| format!("Datei nicht lesbar: {}", file.display()))?
        .len();
    let name = file
        .file_name()
        .map_or("video".into(), |n| n.to_string_lossy().into_owned());
    let info = Info {
        name,
        kind: Kind::File { size },
    };
    let path = file.to_str().context("Dateipfad ist kein gültiges UTF-8")?;

    let code = RoomCode::random();
    let ep = proto::bind(relay, Some(code.secret_key())).await?;
    let player = Mpv::spawn(
        mpv,
        &[
            path,
            "--hwdec=auto-safe",
            "--pause",
            "--keep-open=yes",
            "--force-window=yes",
        ],
    )
    .await?;

    let (tx, rx) = watch::channel(State {
        pos: 0.0,
        paused: true,
        viewer_pause: *viewer_pause.borrow(),
    });
    let mut tasks = JoinSet::new();
    tasks.spawn(announce(ep.clone(), relay, code, events.clone()));
    let (requests_tx, mut requests) = unbounded_channel();
    let room = Room::open(
        ep.clone(),
        file.clone(),
        info,
        rx,
        events.clone(),
        requests_tx,
    );

    let mut tick = tokio::time::interval(POLL);
    let mut stop = std::pin::pin!(stop);
    while player.is_alive() {
        tokio::select! {
            _ = &mut stop => break,
            _ = tick.tick() => {}
            Some((id, Request::Pause(paused))) = requests.recv() => {
                if *viewer_pause.borrow()
                    && player.set("pause", serde_json::json!(paused)).await.is_ok()
                {
                    let what = if paused { "pausiert" } else { "fortgesetzt" };
                    let text = format!("{id} hat {what}");
                    let _ = player.command(serde_json::json!(["show-text", text])).await;
                    let _ = events.send(HostEvent::ViewerPaused { id, paused });
                }
            }
        }
        let (Ok(pos), Ok(paused)) = (
            player.get_f64("time-pos").await,
            player.get_bool("pause").await,
        ) else {
            continue;
        };
        let viewer_pause = *viewer_pause.borrow();
        tx.send_replace(State {
            pos,
            paused,
            viewer_pause,
        });
    }
    room.close().await;
    tasks.shutdown().await;
    ep.close().await;
    Ok(())
}

pub(crate) async fn announce(
    ep: Endpoint,
    relay: bool,
    code: RoomCode,
    events: UnboundedSender<HostEvent>,
) {
    let published = relay && proto::wait_published(&ep, PUBLISH_BUDGET).await;
    let _ = events.send(HostEvent::Ready {
        code: code.to_string(),
        ticket: EndpointTicket::new(ep.addr()).to_string(),
        published,
    });
}

/// Accepts viewers on an endpoint and serves them the film. Dropping it ends all viewers.
pub struct Room {
    tasks: JoinSet<()>,
    bytes_sent: Arc<AtomicU64>,
}

impl Room {
    pub fn open(
        ep: Endpoint,
        file: PathBuf,
        info: Info,
        state: watch::Receiver<State>,
        events: UnboundedSender<HostEvent>,
        requests: UnboundedSender<(String, Request)>,
    ) -> Room {
        let size = file_size(&info);
        let ledger = Arc::new(Mutex::new(Ledger::new(piece_count(size))));
        let bytes_sent = Arc::new(AtomicU64::new(0));
        let store = HostStore {
            file,
            size,
            ledger: ledger.clone(),
            bytes_sent: bytes_sent.clone(),
        };
        let shared = Arc::new(Shared {
            info,
            state,
            events,
            requests,
            ledger,
            peers: watch::Sender::new(Vec::new()),
            server: Arc::new(Server::new(Arc::new(store), PREFETCH_SLOTS)),
            haves: broadcast::Sender::new(1),
        });
        let mut tasks = JoinSet::new();
        tasks.spawn(accept(ep, shared));
        Room { tasks, bytes_sent }
    }

    /// Piece payload bytes sent so far.
    pub fn bytes_sent(&self) -> u64 {
        self.bytes_sent.load(Ordering::Relaxed)
    }

    /// Ends all viewer tasks. Closing the endpoint is up to the caller.
    pub async fn close(mut self) {
        self.tasks.shutdown().await;
    }
}

/// Everything the viewer connections of one room share.
struct Shared {
    info: Info,
    state: watch::Receiver<State>,
    events: UnboundedSender<HostEvent>,
    /// Viewer requests from the control streams, tagged with the viewer's short id.
    requests: UnboundedSender<(String, Request)>,
    ledger: Arc<Mutex<Ledger>>,
    /// Connected viewers, in join order.
    peers: watch::Sender<Vec<(EndpointId, EndpointAddr)>>,
    server: Arc<Server>,
    /// Never sends, the host has every piece; it keeps the `Have` streams to viewers open.
    haves: broadcast::Sender<u32>,
}

fn file_size(info: &Info) -> u64 {
    match info.kind {
        Kind::File { size } => size,
        Kind::Live => 0,
    }
}

/// Serves pieces from the original file; the ledger decides who gets a prefetch piece.
struct HostStore {
    file: PathBuf,
    size: u64,
    ledger: Arc<Mutex<Ledger>>,
    bytes_sent: Arc<AtomicU64>,
}

impl Store for HostStore {
    fn piece_count(&self) -> u32 {
        piece_count(self.size)
    }

    fn admit(&self, from: EndpointId, index: u32, need: Need) -> Option<PieceStatus> {
        let claimed = self.ledger.lock().unwrap().claim(from, index, need);
        (!claimed).then_some(PieceStatus::Elsewhere)
    }

    fn read(&self, index: u32) -> Result<Vec<u8>> {
        let (offset, len) = piece_span(self.size, index);
        let mut f = std::fs::File::open(&self.file)?;
        f.seek(std::io::SeekFrom::Start(offset))?;
        let mut buf = vec![0; len as usize];
        f.read_exact(&mut buf)?;
        Ok(buf)
    }

    fn sent(&self, from: EndpointId, index: u32, ok: bool) {
        if ok {
            let (_, len) = piece_span(self.size, index);
            self.bytes_sent.fetch_add(len, Ordering::Relaxed);
        } else {
            self.ledger.lock().unwrap().failed(from, index);
        }
    }
}

async fn accept(ep: Endpoint, shared: Arc<Shared>) {
    let mut viewers = JoinSet::new();
    while let Some(incoming) = ep.accept().await {
        let shared = shared.clone();
        viewers.spawn(async move {
            match incoming.await {
                Ok(conn) => viewer(conn, shared).await,
                Err(e) => warn!("incoming connection failed: {e:#}"),
            }
        });
        while viewers.try_join_next().is_some() {}
    }
}

/// Handles one viewer until its connection ends.
async fn viewer(conn: Connection, shared: Arc<Shared>) {
    let id = conn.remote_id();
    let short = id.fmt_short().to_string();
    let ledger = shared.ledger.clone();
    let on_have = move |have| {
        let mut ledger = ledger.lock().unwrap();
        match have {
            Have::All(map) => ledger.have_all(id, map),
            Have::One(i) => ledger.have(id, i),
        }
    };
    let (c, s) = (conn.clone(), shared.clone());
    let on_other = move |open, mut send: SendStream, mut recv: RecvStream| {
        let (conn, shared) = (c.clone(), s.clone());
        async move {
            match open {
                Open::Control { addr } => control(&conn, &mut send, &mut recv, &shared, addr).await,
                _ => Err(anyhow::anyhow!("unsupported request")),
            }
        }
    };
    let reason = tokio::select! {
        reason = serve::dispatch(&conn, shared.server.clone(), on_have, on_other) => reason,
        _ = report_link(&conn, &short, &shared) => unreachable!("link reporter never ends"),
    };
    tracing::info!("{short} left: {reason:#}");
    shared.ledger.lock().unwrap().leave(id);
    shared.peers.send_modify(|p| p.retain(|(p, _)| *p != id));
    let _ = shared.events.send(HostEvent::ViewerLeft { id: short });
}

async fn report_link(conn: &Connection, id: &str, shared: &Shared) {
    loop {
        let progress = shared.ledger.lock().unwrap().percent(conn.remote_id());
        let _ = shared.events.send(HostEvent::Viewer {
            id: id.to_string(),
            link: proto::link(conn),
            progress,
        });
        tokio::time::sleep(LINK_EVERY).await;
    }
}

/// Registers the viewer, then sends `Info`, `Ctl::State` on every state change and
/// `Ctl::Peers` (everyone but this viewer) on every change of the viewer list.
/// Alongside, a `Have` stream tells the viewer the host has every piece, and the
/// viewer's `Request`s go on to the host loop.
async fn control(
    conn: &Connection,
    send: &mut SendStream,
    recv: &mut RecvStream,
    shared: &Shared,
    addr: EndpointAddr,
) -> Result<()> {
    let id = conn.remote_id();
    if addr.id != id {
        // Others would dial and allow this address under a foreign id.
        warn!("{}: rejected address for foreign id", id.fmt_short());
        conn.close(1u32.into(), b"address id mismatch");
        anyhow::bail!("address id mismatch");
    }
    shared.ledger.lock().unwrap().join(id);
    shared.peers.send_modify(|p| {
        p.retain(|(p, _)| *p != id);
        p.push((id, addr));
    });
    let full = Bitmap::full(piece_count(file_size(&shared.info)));
    let short = id.fmt_short().to_string();
    tokio::try_join!(
        send_ctl(send, id, shared),
        serve::send_haves(conn, full, shared.haves.subscribe()),
        read_requests(recv, short, shared)
    )?;
    Ok(())
}

/// Passes the viewer's requests on until it stops sending; never fails.
async fn read_requests(recv: &mut RecvStream, id: String, shared: &Shared) -> Result<()> {
    while let Ok(req) = proto::read_msg::<Request>(recv).await {
        let _ = shared.requests.send((id.clone(), req));
    }
    Ok(())
}

async fn send_ctl(send: &mut SendStream, id: EndpointId, shared: &Shared) -> Result<()> {
    let mut state = shared.state.clone();
    let mut peers = shared.peers.subscribe();
    state.mark_changed();
    peers.mark_changed();
    proto::write_msg(send, &shared.info).await?;
    // `changed()` marks the value as seen, so each branch sends what it saw.
    loop {
        let msg = tokio::select! {
            biased;
            r = state.changed() => {
                r?;
                Ctl::State(*state.borrow_and_update())
            }
            r = peers.changed() => {
                r?;
                let all = peers.borrow_and_update();
                let others = all.iter().filter(|(p, _)| *p != id);
                Ctl::Peers(others.map(|(_, a)| a.clone()).collect())
            }
        };
        proto::write_msg(send, &msg).await?;
    }
}
