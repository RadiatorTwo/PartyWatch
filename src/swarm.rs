//! Viewer side of the piece swarm. One actor task owns all state: connections to the host
//! and to other viewers, their bitmaps and the open requests. Helper tasks (fetches,
//! per-connection serving, dialing, accepting) report back over one channel.

use crate::cache::Cache;
use crate::piece::{Bitmap, piece_count, piece_span};
use crate::planner::{self, CRITICAL, MAX_PER_SOURCE, PeerView, Src, View};
use crate::proto::{self, ALPN, Have, Need, Open, PieceStatus};
use crate::serve::{self, Server, Store};
use anyhow::{Result, anyhow};
use iroh::endpoint::{Connection, RecvStream, SendStream};
use iroh::{Endpoint, EndpointAddr, EndpointId, SecretKey};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{broadcast, oneshot, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

/// Prefetch pieces a viewer sends to others at once; playback pieces are not limited.
const PREFETCH_SLOTS: usize = 4;
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// A playback piece open this long at a peer is also requested from the host.
const URGENT_FALLBACK: Duration = Duration::from_secs(3);
/// After this, a piece the host refused is asked for again.
const REFUSED_RETRY: Duration = Duration::from_secs(10);
const TICK: Duration = Duration::from_secs(1);
/// How long an incoming connection may wait for its id to show up in our peer list;
/// the dialer may learn about us from the host a little earlier than we learn about it.
const LIST_GRACE: Duration = Duration::from_secs(5);
/// Waits before dialing a lost peer again, by attempt; the last one repeats.
const REDIAL: [Duration; 3] = [
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
];
/// `play` until mpv reads something: no piece is urgent.
const NO_PLAY: u32 = u32::MAX;
/// Weight of a new measurement in a peer's seconds per piece.
const SECS_WEIGHT: f64 = 0.3;

#[derive(Debug, Clone, PartialEq)]
pub enum SwarmEvent {
    /// Sent on change. `peers` = connected other viewers.
    Progress { percent: u8, peers: usize },
    /// Writing to the cache failed; the swarm has stopped. A user message.
    Failed(String),
}

/// A running swarm. Dropping it stops all its tasks.
pub struct Swarm {
    tasks: JoinSet<()>,
    play: watch::Sender<u32>,
    window: watch::Sender<u32>,
    stop: oneshot::Sender<()>,
    conns: watch::Receiver<Vec<Connection>>,
}

impl Swarm {
    /// Starts prefetching over `host`, which must have completed the control handshake.
    /// `peers` is the host's latest viewer list. The host connection stays the caller's.
    pub fn start(
        ep: Endpoint,
        host: Connection,
        cache: Arc<Cache>,
        peers: watch::Receiver<Vec<EndpointAddr>>,
        events: UnboundedSender<SwarmEvent>,
    ) -> Swarm {
        let (play, play_rx) = watch::channel(NO_PLAY);
        let (window, window_rx) = watch::channel(CRITICAL);
        let (stop, stop_rx) = oneshot::channel();
        let (conns_tx, conns) = watch::channel(Vec::new());
        let (tx, rx) = mpsc::unbounded_channel();
        let pieces = piece_count(cache.size());
        let salt = u64::from_le_bytes(SecretKey::generate().to_bytes()[..8].try_into().unwrap());
        let actor = Actor {
            server: Arc::new(Server::new(
                Arc::new(CacheStore(cache.clone())),
                PREFETCH_SLOTS,
            )),
            // Each piece is announced at most once, so receivers never lag.
            haves: broadcast::Sender::new(pieces.max(1) as usize),
            ep,
            host,
            host_key: 0,
            host_up: true,
            cache,
            pieces,
            listed: peers,
            play: play_rx,
            window: window_rx,
            peers: HashMap::new(),
            dialing: HashSet::new(),
            redial: HashMap::new(),
            requests: HashMap::new(),
            host_refused: HashMap::new(),
            next_key: 1,
            tx,
            helpers: JoinSet::new(),
            events,
            last: None,
            salt,
            failed: false,
            conns: conns_tx,
            published: Vec::new(),
        };
        let mut tasks = JoinSet::new();
        tasks.spawn(actor.run(rx, stop_rx));
        Swarm {
            tasks,
            play,
            window,
            stop,
            conns,
        }
    }

    /// Connections to other viewers, updated when one comes or goes. For statistics:
    /// their paths and byte counters.
    pub fn connections(&self) -> watch::Receiver<Vec<Connection>> {
        self.conns.clone()
    }

    /// The piece mpv reads now; pieces from here on become urgent.
    pub fn set_play(&self, piece: u32) {
        self.play.send_replace(piece);
    }

    /// How many pieces from the playing one on are urgent; see `planner::window`.
    pub fn set_window(&self, pieces: u32) {
        self.window.send_replace(pieces);
    }

    /// Stops all tasks and closes the connections to other viewers.
    pub async fn close(self) {
        let Swarm {
            mut tasks,
            play: _play,
            window: _window,
            stop,
            conns: _conns,
        } = self;
        let _ = stop.send(());
        while tasks.join_next().await.is_some() {}
    }
}

/// Serves only pieces that are in the cache: `read_piece` returns zeros for others.
struct CacheStore(Arc<Cache>);

impl Store for CacheStore {
    fn piece_count(&self) -> u32 {
        piece_count(self.0.size())
    }

    fn admit(&self, _: EndpointId, index: u32, _: Need) -> Option<PieceStatus> {
        (!self.0.has(index)).then_some(PieceStatus::Missing)
    }

    fn read(&self, index: u32) -> Result<Vec<u8>> {
        self.0.read_piece(index)
    }

    fn sent(&self, _: EndpointId, _: u32, _: bool) {}
}

enum Msg {
    /// An accepted connection from a listed viewer.
    Connected(Connection),
    /// A dial attempt ended.
    Dialed(EndpointId, Option<Connection>),
    /// Serving a connection ended. `key` tells it from a newer connection to the same id.
    Gone {
        key: u64,
    },
    Have {
        key: u64,
        have: Have,
    },
    Fetched {
        key: u64,
        outcome: Outcome,
    },
}

enum Outcome {
    /// Written to the cache; `false` if it was already there.
    Stored(bool),
    Refused(PieceStatus),
    Failed,
    /// The cache could not be written: no use asking for more pieces.
    WriteFailed(String),
}

struct Peer {
    key: u64,
    conn: Connection,
    has: Bitmap,
    direct: bool,
    /// Measured seconds per piece over its link; `None` until a piece came.
    secs: Option<f64>,
}

struct Req {
    index: u32,
    /// `None` = the host.
    from: Option<EndpointId>,
    need: Need,
    since: Instant,
    /// Requests open at the same source when this one started, itself included.
    load: usize,
    /// Also asked for elsewhere: a slow playback piece at the host, or an urgent piece
    /// stuck in prefetch as playback. Each request is backed up at most once.
    fallback: bool,
}

struct Actor {
    ep: Endpoint,
    host: Connection,
    host_key: u64,
    /// False once the host connection ended; then nothing more is asked of it.
    host_up: bool,
    cache: Arc<Cache>,
    server: Arc<Server>,
    pieces: u32,
    listed: watch::Receiver<Vec<EndpointAddr>>,
    play: watch::Receiver<u32>,
    window: watch::Receiver<u32>,
    peers: HashMap<EndpointId, Peer>,
    dialing: HashSet<EndpointId>,
    /// Lost peers we dial: when to try again and how many tries so far.
    redial: HashMap<EndpointId, (Instant, usize)>,
    requests: HashMap<u64, Req>,
    host_refused: HashMap<u32, Instant>,
    /// Newly stored pieces, sent to every connection's `Have` stream.
    haves: broadcast::Sender<u32>,
    next_key: u64,
    tx: UnboundedSender<Msg>,
    helpers: JoinSet<()>,
    events: UnboundedSender<SwarmEvent>,
    last: Option<SwarmEvent>,
    salt: u64,
    /// Set by a cache write error; ends the actor.
    failed: bool,
    /// Peer connections as shown by `Swarm::connections`, and their keys.
    conns: watch::Sender<Vec<Connection>>,
    published: Vec<u64>,
}

enum Wake {
    Stop,
    Msg(Msg),
    Listed(bool),
    Tick,
    Other,
}

impl Actor {
    async fn run(mut self, mut rx: UnboundedReceiver<Msg>, mut stop: oneshot::Receiver<()>) {
        self.helpers.spawn(accept(
            self.ep.clone(),
            self.listed.clone(),
            self.tx.clone(),
        ));
        self.serve(self.host.clone(), self.host_key);
        self.listed.mark_changed();
        let mut listed_open = true;
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let wake = tokio::select! {
                biased;
                _ = &mut stop => Wake::Stop,
                Some(msg) = rx.recv() => Wake::Msg(msg),
                r = self.listed.changed(), if listed_open => Wake::Listed(r.is_ok()),
                _ = self.play.changed() => Wake::Other,
                _ = tick.tick() => Wake::Tick,
            };
            match wake {
                Wake::Stop => break,
                Wake::Msg(msg) => self.handle(msg),
                Wake::Listed(true) => self.list_changed(),
                Wake::Listed(false) => listed_open = false,
                Wake::Tick => self.expire(),
                Wake::Other => {}
            }
            if self.failed {
                break;
            }
            while self.helpers.try_join_next().is_some() {}
            for p in self.peers.values_mut() {
                p.direct = proto::link(&p.conn).is_some_and(|l| !l.relay);
            }
            self.plan();
            self.report();
            self.publish();
        }
        for p in self.peers.values() {
            p.conn.close(0u32.into(), b"bye");
        }
        self.helpers.shutdown().await;
    }

    fn key(&mut self) -> u64 {
        self.next_key += 1;
        self.next_key
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Connected(conn) => self.connected(conn),
            Msg::Dialed(id, conn) => {
                self.dialing.remove(&id);
                match conn {
                    Some(conn) => self.connected(conn),
                    None => self.lost(id),
                }
            }
            Msg::Gone { key } if key == self.host_key => {
                warn!("host connection ended, no more pieces from the host");
                self.host_up = false;
            }
            Msg::Gone { key } => {
                if let Some(id) = self.peer_by_key(key)
                    && let Some(p) = self.peers.remove(&id)
                {
                    p.conn.close(0u32.into(), b"bye");
                    self.lost(id);
                }
            }
            Msg::Have { key, have } => {
                let pieces = self.pieces;
                let Some(p) = self.peer_by_key(key).and_then(|id| self.peers.get_mut(&id)) else {
                    return;
                };
                match have {
                    Have::All(map) if map.len() == pieces => {
                        self.host_refused.retain(|i, _| !map.has(*i));
                        p.has = map;
                    }
                    Have::One(i) if i < pieces => {
                        p.has.set(i);
                        self.host_refused.remove(&i);
                    }
                    _ => debug!("ignored bad Have from {}", p.conn.remote_id().fmt_short()),
                }
            }
            Msg::Fetched { key, outcome } => {
                let Some(req) = self.requests.remove(&key) else {
                    return;
                };
                if let (Outcome::Stored(_), Some(id)) = (&outcome, req.from)
                    && let Some(p) = self.peers.get_mut(&id)
                {
                    // Pieces sharing the link take turns: time per piece of the link.
                    let secs = req.since.elapsed().as_secs_f64() / req.load as f64;
                    p.secs = Some(p.secs.map_or(secs, |old| old + SECS_WEIGHT * (secs - old)));
                }
                match outcome {
                    Outcome::Stored(true) => {
                        let _ = self.haves.send(req.index);
                    }
                    Outcome::Refused(PieceStatus::Elsewhere) if req.from.is_none() => {
                        self.host_refused.insert(req.index, Instant::now());
                    }
                    Outcome::WriteFailed(e) => {
                        warn!("piece {}: {e}", req.index);
                        self.failed = true;
                        let _ = self.events.send(SwarmEvent::Failed(e));
                    }
                    _ => {}
                }
            }
        }
    }

    fn peer_by_key(&self, key: u64) -> Option<EndpointId> {
        self.peers
            .iter()
            .find(|(_, p)| p.key == key)
            .map(|(id, _)| *id)
    }

    fn is_listed(&self, id: EndpointId) -> bool {
        self.listed.borrow().iter().any(|a| a.id == id)
    }

    fn connected(&mut self, conn: Connection) {
        let id = conn.remote_id();
        if !self.is_listed(id) {
            conn.close(1u32.into(), b"not in room");
            return;
        }
        self.redial.remove(&id);
        let key = self.key();
        self.serve(conn.clone(), key);
        let peer = Peer {
            key,
            conn,
            has: Bitmap::empty(self.pieces),
            direct: false,
            secs: None,
        };
        if let Some(old) = self.peers.insert(id, peer) {
            old.conn.close(0u32.into(), b"replaced");
        }
    }

    /// Answers the connection's requests and exchanges `Have` streams over it.
    fn serve(&mut self, conn: Connection, key: u64) {
        // Subscribe before the snapshot: a piece in between is announced twice, not never.
        let updates = self.haves.subscribe();
        let initial = self.cache.bitmap();
        let (server, tx) = (self.server.clone(), self.tx.clone());
        self.helpers.spawn(async move {
            let t = tx.clone();
            let on_have = move |have| {
                let _ = t.send(Msg::Have { key, have });
            };
            let on_other = |_: Open, _: SendStream, _: RecvStream| async {
                Err::<(), _>(anyhow!("unsupported request"))
            };
            let reason = tokio::select! {
                e = serve::dispatch(&conn, server, on_have, on_other) => e,
                r = serve::send_haves(&conn, initial, updates) => {
                    r.err().unwrap_or_else(|| anyhow!("have updates ended"))
                }
            };
            debug!(
                "{}: connection ended: {reason:#}",
                conn.remote_id().fmt_short()
            );
            let _ = tx.send(Msg::Gone { key });
        });
    }

    /// Closes connections to viewers no longer listed and dials new ones with a larger id.
    fn list_changed(&mut self) {
        let listed = self.listed.borrow_and_update().clone();
        self.peers.retain(|id, p| {
            let keep = listed.iter().any(|a| a.id == *id);
            if !keep {
                p.conn.close(0u32.into(), b"left room");
            }
            keep
        });
        self.redial
            .retain(|id, _| listed.iter().any(|a| a.id == *id));
        let own = self.ep.id();
        for addr in listed {
            // Lost peers wait for their turn in `expire`.
            if addr.id > own && !self.redial.contains_key(&addr.id) {
                self.dial(addr);
            }
        }
    }

    /// Schedules another dial to a lost peer if we are the dialing side and it is listed.
    fn lost(&mut self, id: EndpointId) {
        if id <= self.ep.id() || !self.is_listed(id) {
            return;
        }
        let tries = self.redial.get(&id).map_or(0, |r| r.1);
        let wait = REDIAL[tries.min(REDIAL.len() - 1)];
        self.redial.insert(id, (Instant::now() + wait, tries + 1));
    }

    /// Dials `addr` unless already connected to it or dialing it.
    fn dial(&mut self, addr: EndpointAddr) {
        let id = addr.id;
        if self.peers.contains_key(&id) || !self.dialing.insert(id) {
            return;
        }
        let (ep, tx) = (self.ep.clone(), self.tx.clone());
        self.helpers.spawn(async move {
            let conn = match tokio::time::timeout(DIAL_TIMEOUT, ep.connect(addr, ALPN)).await {
                Ok(Ok(conn)) => Some(conn),
                Ok(Err(e)) => {
                    info!("{}: could not connect: {e:#}", id.fmt_short());
                    None
                }
                Err(_) => {
                    info!("{}: connecting timed out", id.fmt_short());
                    None
                }
            };
            let _ = tx.send(Msg::Dialed(id, conn));
        });
    }

    /// Lets refused pieces be asked for again, sends slow playback pieces right ahead of
    /// mpv to the host too and dials lost peers whose wait is over.
    fn expire(&mut self) {
        let now = Instant::now();
        let due: Vec<EndpointAddr> = self
            .listed
            .borrow()
            .iter()
            .filter(|a| self.redial.get(&a.id).is_some_and(|r| r.0 <= now))
            .cloned()
            .collect();
        for addr in due {
            self.dial(addr);
        }
        self.host_refused
            .retain(|_, at| at.elapsed() < REFUSED_RETRY);
        let play = *self.play.borrow();
        let slow: Vec<u32> = self
            .requests
            .values_mut()
            .filter(|r| {
                r.from.is_some()
                    && r.need == Need::Playback
                    && planner::in_critical(play, r.index)
                    && !r.fallback
                    && r.since.elapsed() > URGENT_FALLBACK
            })
            .map(|r| {
                r.fallback = true;
                r.index
            })
            .collect();
        if self.host_up {
            for index in slow {
                self.fetch(index, None, Need::Playback);
            }
        }
    }

    /// Asks the planner for requests until it has none and starts them. Urgent pieces
    /// stuck in prefetch are asked for once more as playback first.
    fn plan(&mut self) {
        let mine = self.cache.bitmap();
        let play = *self.play.borrow();
        let window = *self.window.borrow();
        let ids: Vec<EndpointId> = self.peers.keys().copied().collect();
        loop {
            let next = {
                let open = |from| self.requests.values().filter(|r| r.from == from).count();
                let in_flight: HashSet<u32> = self.requests.values().map(|r| r.index).collect();
                let host_refused: HashSet<u32> = self.host_refused.keys().copied().collect();
                let peers: Vec<PeerView> = ids
                    .iter()
                    .map(|id| {
                        let p = &self.peers[id];
                        PeerView {
                            has: &p.has,
                            direct: p.direct,
                            open: open(Some(*id)),
                            secs: p.secs,
                        }
                    })
                    .collect();
                let view = View {
                    mine: &mine,
                    in_flight: &in_flight,
                    host_refused: &host_refused,
                    play,
                    window,
                    host_open: if self.host_up {
                        open(None)
                    } else {
                        MAX_PER_SOURCE
                    },
                    peers: &peers,
                    salt: self.salt,
                };
                self.requests
                    .iter()
                    .filter(|(_, r)| r.need != Need::Playback && !r.fallback)
                    .find_map(|(key, r)| {
                        let asked = r.from.and_then(|id| ids.iter().position(|i| *i == id));
                        planner::escalate(&view, r.index, asked).map(|req| (Some(*key), req))
                    })
                    .or_else(|| planner::next(&view).map(|req| (None, req)))
            };
            let Some((stuck, req)) = next else { break };
            if let Some(key) = stuck {
                self.requests.get_mut(&key).unwrap().fallback = true;
                if req.src == Src::Host && !self.host_up {
                    continue;
                }
            }
            let from = match req.src {
                Src::Host => None,
                Src::Peer(i) => Some(ids[i]),
            };
            self.fetch(req.index, from, req.need);
        }
    }

    fn fetch(&mut self, index: u32, from: Option<EndpointId>, need: Need) {
        let conn = match from {
            None => self.host.clone(),
            Some(id) => self.peers[&id].conn.clone(),
        };
        let key = self.key();
        let load = 1 + self.requests.values().filter(|r| r.from == from).count();
        self.requests.insert(
            key,
            Req {
                index,
                from,
                need,
                since: Instant::now(),
                load,
                fallback: false,
            },
        );
        let (cache, tx) = (self.cache.clone(), self.tx.clone());
        self.helpers.spawn(async move {
            let (_, len) = piece_span(cache.size(), index);
            let outcome = match proto::fetch_piece(&conn, index, need, len).await {
                Ok(Ok(bytes)) => {
                    match tokio::task::spawn_blocking(move || cache.write_piece(index, &bytes))
                        .await
                    {
                        Ok(Ok(new)) => Outcome::Stored(new),
                        Ok(Err(e)) => Outcome::WriteFailed(format!("{e:#}")),
                        Err(e) => Outcome::WriteFailed(format!(
                            "Schreiben in die Temp-Datei fehlgeschlagen: {e}"
                        )),
                    }
                }
                Ok(Err(status)) => Outcome::Refused(status),
                Err(e) => {
                    debug!("piece {index}: {e:#}");
                    Outcome::Failed
                }
            };
            let _ = tx.send(Msg::Fetched { key, outcome });
        });
    }

    fn report(&mut self) {
        let event = SwarmEvent::Progress {
            percent: self.cache.bitmap().percent(),
            peers: self.peers.len(),
        };
        if self.last.as_ref() != Some(&event) {
            self.last = Some(event.clone());
            let _ = self.events.send(event);
        }
    }

    /// Updates `conns` when the set of peer connections changed.
    fn publish(&mut self) {
        let mut now: Vec<(u64, &Connection)> =
            self.peers.values().map(|p| (p.key, &p.conn)).collect();
        now.sort_by_key(|(key, _)| *key);
        if now
            .iter()
            .map(|(key, _)| *key)
            .eq(self.published.iter().copied())
        {
            return;
        }
        self.published = now.iter().map(|(key, _)| *key).collect();
        self.conns
            .send_replace(now.into_iter().map(|(_, c)| c.clone()).collect());
    }
}

/// Accepts connections from viewers in the host's peer list; others are closed.
async fn accept(
    ep: Endpoint,
    listed: watch::Receiver<Vec<EndpointAddr>>,
    tx: UnboundedSender<Msg>,
) {
    let mut handshakes = JoinSet::new();
    while let Some(incoming) = ep.accept().await {
        let (mut listed, tx) = (listed.clone(), tx.clone());
        handshakes.spawn(async move {
            let conn = match incoming.await {
                Ok(conn) => conn,
                Err(e) => return debug!("incoming connection failed: {e:#}"),
            };
            let id = conn.remote_id();
            let known = listed.wait_for(|l| l.iter().any(|a| a.id == id));
            if matches!(tokio::time::timeout(LIST_GRACE, known).await, Ok(Ok(_))) {
                let _ = tx.send(Msg::Connected(conn));
            } else {
                conn.close(1u32.into(), b"not in room");
            }
        });
        while handshakes.try_join_next().is_some() {}
    }
}
