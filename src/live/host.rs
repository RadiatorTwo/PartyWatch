//! Host side of a live room: accepts viewers and streams the feed to each of them.
//! Per viewer, a feeder fills a bounded `Backlog` from the feed and a writer drains it
//! onto the viewer's live stream, so a slow viewer only ever loses its own data.

use super::feed::{Backlog, Feed};
use super::window::{self, WindowEntry};
use super::wire::write_chunk;
#[cfg(windows)]
use crate::code::RoomCode;
use crate::host::HostEvent;
#[cfg(windows)]
use crate::host::announce;
use crate::proto::{self, Ctl, Info, Kind, LiveStatus, Open};
use anyhow::{Result, anyhow, bail};
use iroh::Endpoint;
use iroh::endpoint::{Connection, SendStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::{Notify, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

/// Media time a viewer's queue may hold before it drops to the next keyframe.
const BACKLOG: Duration = Duration::from_secs(3);
/// Often enough for the window to show smooth transfer rates.
const LINK_EVERY: Duration = Duration::from_millis(250);

/// Shares `window` until `stop` completes or the window is closed, then closes the
/// room and the endpoint so viewers notice at once.
#[cfg(windows)]
pub async fn run(
    window: WindowEntry,
    relay: bool,
    events: UnboundedSender<HostEvent>,
    stop: impl Future<Output = ()>,
) -> Result<()> {
    use super::source::Source;
    use anyhow::Context as _;

    window::supported().map_err(anyhow::Error::msg)?;
    let code = RoomCode::random();
    let ep = proto::bind(relay, Some(code.secret_key())).await?;
    let feed = Feed::new();
    let (status, status_rx) = watch::channel(LiveStatus {
        width: 0,
        height: 0,
        fps: 0,
        hardware: false,
        encoder: String::new(),
        viewers: 0,
    });
    // Starting blocks on capture and encoder setup.
    let started = {
        let (window, feed) = (window.clone(), feed.clone());
        tokio::task::spawn_blocking(move || Source::start(&window, feed, status)).await
    };
    let source = match started
        .map_err(anyhow::Error::from)
        .and_then(|r| r)
        .context("Aufnahme konnte nicht gestartet werden")
    {
        Ok(s) => s,
        Err(e) => {
            ep.close().await;
            return Err(e);
        }
    };
    let mut tasks = JoinSet::new();
    tasks.spawn(announce(ep.clone(), relay, code, events.clone()));
    // The room reports every status change as `HostEvent::Live`.
    let room = LiveRoom::open(ep.clone(), window.title, feed, status_rx, events);

    let res = tokio::select! {
        _ = stop => Ok(()),
        r = source.ended() => match r {
            Ok(()) => Err(anyhow!("Das geteilte Fenster wurde geschlossen.")),
            Err(e) => Err(e.context("Übertragung abgebrochen")),
        },
    };
    // Dropping joins the worker threads and closes the feed.
    let _ = tokio::task::spawn_blocking(move || drop(source)).await;
    room.close().await;
    tasks.shutdown().await;
    ep.close().await;
    res
}

/// Live mode needs Windows.
#[cfg(not(windows))]
pub async fn run(
    _window: WindowEntry,
    _relay: bool,
    _events: UnboundedSender<HostEvent>,
    _stop: impl Future<Output = ()>,
) -> Result<()> {
    window::supported().map_err(anyhow::Error::msg)
}

/// Accepts viewers on an endpoint and streams the feed to them. Closing the feed ends
/// every live stream; `close` ends the viewers' connections.
pub struct LiveRoom {
    tasks: JoinSet<()>,
}

impl LiveRoom {
    pub fn open(
        ep: Endpoint,
        name: String,
        feed: Feed,
        status: watch::Receiver<LiveStatus>,
        events: UnboundedSender<HostEvent>,
    ) -> LiveRoom {
        let shared = Arc::new(Shared {
            name,
            feed,
            status,
            events,
            viewers: watch::Sender::new(0),
        });
        let mut tasks = JoinSet::new();
        tasks.spawn(report_status(shared.clone()));
        tasks.spawn(accept(ep, shared));
        LiveRoom { tasks }
    }

    /// Ends all viewer connections. Closing the endpoint is up to the caller.
    pub async fn close(mut self) {
        self.tasks.shutdown().await;
    }
}

struct Shared {
    name: String,
    feed: Feed,
    status: watch::Receiver<LiveStatus>,
    events: UnboundedSender<HostEvent>,
    /// Viewers with an open control stream.
    viewers: watch::Sender<u32>,
}

impl Shared {
    /// The status with the room's viewer count; marks both as seen.
    fn status(
        &self,
        status: &mut watch::Receiver<LiveStatus>,
        viewers: &mut watch::Receiver<u32>,
    ) -> LiveStatus {
        LiveStatus {
            viewers: *viewers.borrow_and_update(),
            ..status.borrow_and_update().clone()
        }
    }
}

/// Counts a viewer for as long as it lives.
struct Counted<'a>(&'a watch::Sender<u32>);

impl<'a> Counted<'a> {
    fn new(viewers: &'a watch::Sender<u32>) -> Self {
        viewers.send_modify(|n| *n += 1);
        Self(viewers)
    }
}

impl Drop for Counted<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

/// One viewer connection's live queue.
struct ViewerState {
    backlog: Mutex<Backlog>,
    /// Wakes the writer after a push.
    wake: Notify,
    drops: watch::Sender<u32>,
    /// A live stream was opened; a connection gets only one.
    live: AtomicBool,
}

impl ViewerState {
    fn new() -> Self {
        Self {
            backlog: Mutex::new(Backlog::new(BACKLOG)),
            wake: Notify::new(),
            drops: watch::Sender::new(0),
            live: AtomicBool::new(false),
        }
    }

    fn update(&self, f: impl FnOnce(&mut Backlog)) {
        let drops = {
            let mut b = self.backlog.lock().unwrap();
            f(&mut b);
            b.drops()
        };
        self.drops
            .send_if_modified(|d| std::mem::replace(d, drops) != drops);
        self.wake.notify_one();
    }
}

/// Tells the host about every status or viewer count change.
async fn report_status(shared: Arc<Shared>) {
    let mut status = shared.status.clone();
    let mut viewers = shared.viewers.subscribe();
    loop {
        let s = shared.status(&mut status, &mut viewers);
        let _ = shared.events.send(HostEvent::Live(s));
        tokio::select! {
            r = status.changed() => if r.is_err() { return },
            r = viewers.changed() => if r.is_err() { return },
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
    let short = conn.remote_id().fmt_short().to_string();
    let state = Arc::new(ViewerState::new());
    let reason = tokio::select! {
        reason = streams(&conn, &shared, &state) => reason,
        _ = report_link(&conn, &short, &shared, &state) => unreachable!("link reporter never ends"),
    };
    info!("{short} left: {reason:#}");
    let _ = shared.events.send(HostEvent::ViewerLeft { id: short });
}

/// Accepts the viewer's streams until the connection closes and returns why.
async fn streams(
    conn: &Connection,
    shared: &Arc<Shared>,
    state: &Arc<ViewerState>,
) -> anyhow::Error {
    let mut tasks = JoinSet::new();
    loop {
        let (send, mut recv) = match conn.accept_bi().await {
            Ok(s) => s,
            Err(e) => return e.into(),
        };
        let (shared, state) = (shared.clone(), state.clone());
        tasks.spawn(async move {
            // `recv` stays alive with the task, so the viewer's side is never stopped.
            let res = match proto::read_msg::<Open>(&mut recv).await {
                Ok(Open::Control { .. }) => control(send, &shared, &state).await,
                Ok(Open::Live) => live(send, &shared, &state).await,
                Ok(_) => Err(anyhow!("unsupported request in live mode")),
                Err(e) => Err(e),
            };
            if let Err(e) = res {
                debug!("stream ended: {e:#}");
            }
        });
        while tasks.try_join_next().is_some() {}
    }
}

async fn report_link(conn: &Connection, id: &str, shared: &Shared, state: &ViewerState) {
    loop {
        let _ = shared.events.send(HostEvent::Viewer {
            id: id.to_string(),
            link: proto::link(conn),
            progress: 0,
        });
        let backlog = state.backlog.lock().unwrap().span();
        let _ = shared.events.send(HostEvent::ViewerLive {
            id: id.to_string(),
            backlog,
            drops: *state.drops.borrow(),
        });
        tokio::time::sleep(LINK_EVERY).await;
    }
}

/// Sends `Info`, then `Ctl::Live` on every status or viewer count change and
/// `Ctl::Drops` whenever this viewer's drop count changes.
async fn control(mut send: SendStream, shared: &Shared, state: &ViewerState) -> Result<()> {
    let _counted = Counted::new(&shared.viewers);
    let mut status = shared.status.clone();
    let mut viewers = shared.viewers.subscribe();
    let mut drops = state.drops.subscribe();
    if *drops.borrow() > 0 {
        drops.mark_changed();
    }
    let info = Info {
        name: shared.name.clone(),
        kind: Kind::Live,
    };
    proto::write_msg(&mut send, &info).await?;
    let mut msg = Ctl::Live(shared.status(&mut status, &mut viewers));
    loop {
        proto::write_msg(&mut send, &msg).await?;
        msg = tokio::select! {
            r = status.changed() => {
                r?;
                Ctl::Live(shared.status(&mut status, &mut viewers))
            }
            r = viewers.changed() => {
                r?;
                Ctl::Live(shared.status(&mut status, &mut viewers))
            }
            r = drops.changed() => {
                r?;
                Ctl::Drops(*drops.borrow_and_update())
            }
        };
    }
}

/// Streams the feed to the viewer, starting at the current GOP, until the feed closes.
async fn live(mut send: SendStream, shared: &Shared, state: &ViewerState) -> Result<()> {
    if state.live.swap(true, Ordering::Relaxed) {
        bail!("live stream already open");
    }
    let (gop, mut rx) = shared.feed.subscribe();
    state.update(|b| gop.into_iter().for_each(|c| b.push(c)));
    let ended = AtomicBool::new(false);
    let feeder = async {
        loop {
            match rx.recv().await {
                Ok(c) => state.update(|b| b.push(c)),
                Err(RecvError::Lagged(_)) => state.update(Backlog::lagged),
                Err(RecvError::Closed) => break,
            }
        }
        ended.store(true, Ordering::Relaxed);
        state.wake.notify_one();
        Ok::<_, anyhow::Error>(())
    };
    let writer = async {
        loop {
            let next = state.backlog.lock().unwrap().pop();
            match next {
                Some(c) => write_chunk(&mut send, &c).await?,
                None if ended.load(Ordering::Relaxed) => break,
                // A push in between left a permit, so this returns at once.
                None => state.wake.notified().await,
            }
        }
        send.finish()?;
        Ok(())
    };
    tokio::try_join!(feeder, writer)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::ts::TsMuxer;
    use crate::live::view::receive;
    use crate::live::wire::Chunk;
    use crate::proto::{self, Ctl, Info, Kind, Open};
    use bytes::Bytes;
    use iroh::EndpointAddr;
    use iroh::endpoint::{Connection, RecvStream, SendStream};
    use std::time::Duration;
    use tokio::sync::broadcast;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(10);

    fn status(width: u32) -> LiveStatus {
        LiveStatus {
            width,
            height: 720,
            fps: 30,
            hardware: true,
            encoder: "NVIDIA H.264 Encoder MFT".into(),
            viewers: 0,
        }
    }

    struct Room {
        ep: Endpoint,
        room: LiveRoom,
        feed: Feed,
        status: watch::Sender<LiveStatus>,
        events: UnboundedReceiver<HostEvent>,
    }

    async fn room() -> Room {
        let ep = proto::bind(false, None).await.unwrap();
        let feed = Feed::new();
        let (status, rx) = watch::channel(status(1920));
        let (tx, events) = unbounded_channel();
        let room = LiveRoom::open(ep.clone(), "Fenster".into(), feed.clone(), rx, tx);
        Room {
            ep,
            room,
            feed,
            status,
            events,
        }
    }

    /// A viewer with an open control stream. Keep `ep` and `_send` alive.
    struct Viewer {
        ep: Endpoint,
        conn: Connection,
        _send: SendStream,
        ctl: RecvStream,
    }

    async fn join(host: EndpointAddr) -> Viewer {
        let ep = proto::bind(false, None).await.unwrap();
        let conn = ep.connect(host, proto::ALPN).await.unwrap();
        let (mut send, ctl) = conn.open_bi().await.unwrap();
        proto::write_msg(&mut send, &Open::Control { addr: ep.addr() })
            .await
            .unwrap();
        Viewer {
            ep,
            conn,
            _send: send,
            ctl,
        }
    }

    /// Receives into a fresh local feed; returns its receiver.
    fn watch_live(conn: &Connection) -> broadcast::Receiver<Chunk> {
        let local = Feed::new();
        let (_, rx) = local.subscribe();
        let conn = conn.clone();
        tokio::spawn(async move { receive(&conn, local).await });
        rx
    }

    async fn next(rx: &mut broadcast::Receiver<Chunk>) -> Chunk {
        timeout(WAIT, rx.recv()).await.unwrap().unwrap()
    }

    async fn ctl(v: &mut Viewer) -> Ctl {
        timeout(WAIT, proto::read_msg::<Ctl>(&mut v.ctl))
            .await
            .unwrap()
            .unwrap()
    }

    fn plain(pts: u64, key: bool, len: usize) -> Chunk {
        Chunk {
            pts,
            key,
            data: Bytes::from(vec![pts as u8; len]),
        }
    }

    #[tokio::test]
    async fn late_viewer_starts_at_keyframe() {
        let r = room().await;
        let mut mux = TsMuxer::new();
        r.feed
            .publish(mux.video(0, &[0, 0, 0, 1, 0x65, 0x88, 0x84], true));
        for i in 1..=5 {
            r.feed.publish(plain(i * 3000, false, 100));
        }
        let mut v = join(r.ep.addr()).await;
        let _: Info = proto::read_msg(&mut v.ctl).await.unwrap();
        let mut rx = watch_live(&v.conn);

        let first = next(&mut rx).await;
        assert!(first.key);
        assert_eq!(first.data[0], 0x47);
        let pid = (u16::from(first.data[1] & 0x1F) << 8) | u16::from(first.data[2]);
        assert_eq!(pid, 0x0000, "keyframe chunk starts with the PAT");
        for i in 1..=5 {
            assert_eq!(next(&mut rx).await, plain(i * 3000, false, 100));
        }
        r.feed.publish(plain(18_000, false, 100));
        r.feed.publish(plain(21_000, true, 100));
        assert_eq!(next(&mut rx).await, plain(18_000, false, 100));
        assert_eq!(next(&mut rx).await, plain(21_000, true, 100));
    }

    #[tokio::test]
    async fn control_stream_sends_info_and_status() {
        let r = room().await;
        let mut v = join(r.ep.addr()).await;
        let info: Info = timeout(WAIT, proto::read_msg(&mut v.ctl))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            info,
            Info {
                name: "Fenster".into(),
                kind: Kind::Live
            }
        );
        let Ctl::Live(s) = ctl(&mut v).await else {
            panic!("expected Ctl::Live");
        };
        assert_eq!(
            s,
            LiveStatus {
                viewers: 1,
                ..status(1920)
            }
        );
        r.status.send_replace(status(1280));
        let Ctl::Live(s) = ctl(&mut v).await else {
            panic!("expected Ctl::Live");
        };
        assert_eq!(
            s,
            LiveStatus {
                viewers: 1,
                ..status(1280)
            }
        );
    }

    #[tokio::test]
    async fn slow_viewer_does_not_block_fast_viewer() {
        let mut r = room().await;
        let mut slow = join(r.ep.addr()).await;
        let slow_id = slow.ep.id().fmt_short().to_string();
        let _: Info = proto::read_msg(&mut slow.ctl).await.unwrap();
        // Opens the live stream and never reads it.
        let (mut slow_send, _slow_live) = slow.conn.open_bi().await.unwrap();
        proto::write_msg(&mut slow_send, &Open::Live).await.unwrap();

        let mut fast = join(r.ep.addr()).await;
        let _: Info = proto::read_msg(&mut fast.ctl).await.unwrap();
        let mut rx = watch_live(&fast.conn);

        // 6 GOPs of 2 s = 12 s of media. Each GOP goes out once the fast viewer has the
        // previous one, so its own backlog never overflows.
        let mut pts = 0;
        for _gop in 0..6 {
            let sent: Vec<Chunk> = (0..60)
                .map(|i| {
                    let c = plain(pts, i == 0, 20_000);
                    pts += 3000;
                    c
                })
                .collect();
            for c in &sent {
                r.feed.publish(c.clone());
            }
            for c in &sent {
                assert_eq!(&next(&mut rx).await, c);
            }
        }

        let drops = timeout(WAIT, async {
            loop {
                if let Some(HostEvent::ViewerLive { id, drops, .. }) = r.events.recv().await
                    && id == slow_id
                    && drops >= 1
                {
                    return drops;
                }
            }
        })
        .await
        .expect("host reports drops for the slow viewer");
        assert!(drops >= 1);
        let n = timeout(WAIT, async {
            loop {
                if let Ctl::Drops(n) = proto::read_msg::<Ctl>(&mut slow.ctl).await.unwrap() {
                    return n;
                }
            }
        })
        .await
        .expect("slow viewer learns its drops");
        assert!(n >= 1);
    }

    #[tokio::test]
    async fn room_close_ends_viewers() {
        let r = room().await;
        let mut v = join(r.ep.addr()).await;
        let _: Info = proto::read_msg(&mut v.ctl).await.unwrap();
        r.room.close().await;
        let ended = timeout(WAIT, async {
            while proto::read_msg::<Ctl>(&mut v.ctl).await.is_ok() {}
        })
        .await;
        assert!(ended.is_ok(), "control stream did not end");
    }
}
