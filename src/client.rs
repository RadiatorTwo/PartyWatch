use crate::cache::{self, Cache};
use crate::code::JoinTarget;
use crate::mpv::{Launch, Mpv};
use crate::piece::{piece_at, piece_span};
use crate::planner;
use crate::proto::{self, Ctl, Info, Link, Open, State};
use crate::swarm::{Swarm, SwarmEvent};
use anyhow::{Context, Result, bail};
use axum::body::{Body, Bytes};
use axum::extract::State as Ext;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use iroh::EndpointAddr;
use serde_json::json;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::sync::watch;
use tokio::task::JoinSet;

/// Drift below this is ignored, in seconds.
const TOLERANCE: f64 = 0.3;
/// Drift above this is fixed by seeking; below it by playing faster or slower.
const SEEK_ABOVE: f64 = 3.0;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long to wait for the relay before telling the host our address.
const ONLINE_BUDGET: Duration = Duration::from_secs(5);
const LINK_EVERY: Duration = Duration::from_secs(1);
const UNREACHABLE: &str = "Host nicht erreichbar. Code prüfen, läuft der Host noch?";

#[derive(Debug, Clone)]
pub enum ClientEvent {
    /// Connected; `name` is the file the host plays.
    Connected {
        name: String,
    },
    /// Current connection path, about once a second.
    Link(Option<Link>),
    /// Share of the film in the local cache, and connected other viewers.
    Progress {
        percent: u8,
        peers: usize,
    },
    HostEnded,
}

/// Joins a host until mpv is closed, the host ends or `stop` completes, then closes the
/// connection cleanly. Dropping the future also ends everything.
pub async fn run(
    target: JoinTarget,
    relay: bool,
    mpv: &Launch,
    events: UnboundedSender<ClientEvent>,
    stop: impl Future<Output = ()>,
) -> Result<()> {
    let addr = match target {
        JoinTarget::Code(_) if !relay => {
            bail!("Beitritt per Code braucht Relays (ohne --no-relay starten)")
        }
        JoinTarget::Code(code) => EndpointAddr::new(code.secret_key().public()),
        JoinTarget::Ticket(addr) => addr,
    };
    let ep = proto::bind(relay, None).await?;
    let connect = ep.connect(addr, proto::ALPN);
    let conn = tokio::time::timeout(CONNECT_TIMEOUT, connect)
        .await
        .context(UNREACHABLE)?
        .context(UNREACHABLE)?;
    if relay {
        let _ = tokio::time::timeout(ONLINE_BUDGET, ep.online()).await;
    }
    let (mut send, mut ctl) = conn.open_bi().await?;
    proto::write_msg(&mut send, &Open::Control { addr: ep.addr() }).await?;
    let info: Info = proto::read_msg(&mut ctl).await?;
    let cache = cache::create(info.size)?;
    let _ = events.send(ClientEvent::Connected {
        name: info.name.clone(),
    });

    let mut tasks = JoinSet::new();
    // Reads the control stream; `send` is kept so the host does not see it finish.
    let (state_tx, mut states) = unbounded_channel();
    let (peers_tx, peers) = watch::channel(Vec::new());
    tasks.spawn(async move {
        let _send = send;
        while let Ok(msg) = proto::read_msg::<Ctl>(&mut ctl).await {
            match msg {
                Ctl::State(state) => {
                    let _ = state_tx.send(state);
                }
                Ctl::Peers(list) => {
                    peers_tx.send_replace(list);
                }
            }
        }
    });
    // Only now: before `Info` the host answers piece requests with `Elsewhere`.
    let (swarm_tx, mut swarm_events) = unbounded_channel();
    let swarm = Arc::new(Mutex::new(Some(Swarm::start(
        ep.clone(),
        conn.clone(),
        cache.clone(),
        peers,
        swarm_tx,
    ))));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/media", listener.local_addr()?);
    let app = axum::Router::new()
        .fallback(media)
        .with_state((cache.clone(), swarm.clone()));
    tasks.spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let (c, ev) = (conn.clone(), events.clone());
    tasks.spawn(async move {
        loop {
            let _ = ev.send(ClientEvent::Link(proto::link(&c)));
            tokio::time::sleep(LINK_EVERY).await;
        }
    });

    let title = format!("--force-media-title={}", info.name);
    let player = Mpv::spawn(
        mpv,
        &[
            &url,
            // A bounded cache keeps mpv's HTTP reads, and so the urgent playback requests,
            // near the real playback position while still absorbing network jitter.
            "--cache=yes",
            "--cache-secs=15",
            "--hwdec=auto-safe",
            "--pause",
            "--keep-open=yes",
            "--force-window=yes",
            &title,
        ],
    )
    .await?;

    let mut speed = 1.0;
    let mut first = true;
    let mut stop = std::pin::pin!(stop);
    let mut failed = None;
    let mut windowed = false;
    while player.is_alive() {
        let msg = tokio::select! {
            _ = &mut stop => break,
            Some(ev) = swarm_events.recv() => match ev {
                SwarmEvent::Progress { percent, peers } => {
                    let _ = events.send(ClientEvent::Progress { percent, peers });
                    continue;
                }
                SwarmEvent::Failed(e) => {
                    failed = Some(e);
                    break;
                }
            },
            msg = states.recv() => msg,
        };
        let Some(host) = msg else {
            let _ = events.send(ClientEvent::HostEnded);
            break;
        };
        // mpv knows the duration once the file is open; the urgent window follows the bitrate.
        if !windowed && let Ok(duration) = player.get_f64("duration").await {
            windowed = true;
            let pieces = planner::window(info.size, duration);
            tracing::info!("urgent window: {pieces} pieces for {duration:.0} s");
            if let Some(swarm) = &*swarm.lock().unwrap() {
                swarm.set_window(pieces);
            }
        }
        // Skip corrections while mpv is still loading or catching up after a seek.
        let busy = player.get_bool("seeking").await.unwrap_or(true)
            || player.get_bool("paused-for-cache").await.unwrap_or(false);
        let (Ok(pos), Ok(paused)) = (
            player.get_f64("time-pos").await,
            player.get_bool("pause").await,
        ) else {
            continue;
        };
        if paused != host.paused {
            player.set("pause", json!(host.paused)).await?;
        }
        if busy {
            continue;
        }
        tracing::debug!(
            "host {:.2}s, local {:.2}s, drift {:+.2}s",
            host.pos,
            pos,
            host.pos - pos
        );
        let fix = correction(first, host, pos);
        first = false;
        match fix {
            Fix::Seek(to) => {
                player.command(json!(["seek", to, "absolute"])).await?;
                speed = set_speed(&player, speed, 1.0).await?;
            }
            Fix::Speed(s) => speed = set_speed(&player, speed, s).await?,
        }
    }
    tasks.shutdown().await;
    let swarm = swarm.lock().unwrap().take();
    if let Some(swarm) = swarm {
        swarm.close().await;
    }
    // The temp file goes once the last stream of mpv's connections has ended.
    drop(cache);
    ep.close().await;
    match failed {
        Some(e) => Err(anyhow::anyhow!(e)),
        None => Ok(()),
    }
}

#[derive(Debug, PartialEq)]
enum Fix {
    Seek(f64),
    Speed(f64),
}

/// `first`: the first correction after joining; jump straight to the host instead of
/// catching up slowly.
fn correction(first: bool, host: State, local_pos: f64) -> Fix {
    let behind = host.pos - local_pos;
    let drift = behind.abs();
    if drift > SEEK_ABOVE || ((first || host.paused) && drift > TOLERANCE) {
        Fix::Seek(host.pos)
    } else if host.paused || drift <= TOLERANCE {
        Fix::Speed(1.0)
    } else {
        let step = if drift > 1.0 { 0.10 } else { 0.04 };
        Fix::Speed(1.0 + step * behind.signum())
    }
}

async fn set_speed(mpv: &Mpv, current: f64, wanted: f64) -> Result<f64> {
    if current != wanted {
        mpv.set("speed", json!(wanted)).await?;
    }
    Ok(wanted)
}

/// `None` once the session closed the swarm.
type SharedSwarm = Arc<Mutex<Option<Swarm>>>;

/// Serves the film to the local mpv as HTTP with Range support, from the piece cache
/// that the swarm fills.
async fn media(
    Ext((cache, swarm)): Ext<(Arc<Cache>, SharedSwarm)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
    let size = cache.size();
    let range = headers.get(header::RANGE).and_then(|v| v.to_str().ok());
    let (start, end, status) = match range.map(|r| parse_range(r, size)) {
        None => (0, size.saturating_sub(1), StatusCode::OK),
        Some(Some((s, e))) => (s, e, StatusCode::PARTIAL_CONTENT),
        Some(None) => {
            return Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                .body(Body::empty())
                .unwrap();
        }
    };
    let len = if size == 0 { 0 } else { end - start + 1 };
    let mut res = Response::builder()
        .status(status)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, len)
        .header(header::CONTENT_TYPE, "application/octet-stream");
    if status == StatusCode::PARTIAL_CONTENT {
        res = res.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{size}"));
    }
    let body = if method == Method::HEAD || len == 0 {
        Body::empty()
    } else {
        range_body(cache, swarm, start, end)
    };
    res.body(body).unwrap()
}

/// Streams bytes `start..=end` piece by piece, waiting for each piece to arrive.
/// Dropping the body (mpv seeks away) just ends the stream.
fn range_body(cache: Arc<Cache>, swarm: SharedSwarm, start: u64, end: u64) -> Body {
    let last = piece_at(end);
    let pieces = futures_util::stream::try_unfold(piece_at(start), move |i| {
        let (cache, swarm) = (cache.clone(), swarm.clone());
        async move {
            if i > last {
                return Ok(None);
            }
            if let Some(swarm) = &*swarm.lock().unwrap() {
                swarm.set_play(i);
            }
            cache.wait_piece(i).await;
            let (offset, len) = piece_span(cache.size(), i);
            let piece = tokio::task::spawn_blocking(move || cache.read_piece(i))
                .await
                .map_err(std::io::Error::other)?
                .map_err(std::io::Error::other)?;
            let from = start.saturating_sub(offset) as usize;
            let to = (end + 1 - offset).min(len) as usize;
            Ok::<_, std::io::Error>(Some((Bytes::from(piece).slice(from..to), i + 1)))
        }
    });
    Body::from_stream(pieces)
}

/// Parses a single `bytes=` range into inclusive `(start, end)`; `None` if unsatisfiable.
fn parse_range(header: &str, size: u64) -> Option<(u64, u64)> {
    let spec = header.strip_prefix("bytes=")?.split(',').next()?.trim();
    let (a, b) = spec.split_once('-')?;
    let last = size.checked_sub(1)?;
    let (start, end) = match (a.trim(), b.trim()) {
        ("", n) => (size.saturating_sub(n.parse().ok()?), last),
        (s, "") => (s.parse().ok()?, last),
        (s, e) => (s.parse().ok()?, e.parse::<u64>().ok()?.min(last)),
    };
    (start <= end).then_some((start, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges() {
        assert_eq!(parse_range("bytes=0-", 100), Some((0, 99)));
        assert_eq!(parse_range("bytes=10-19", 100), Some((10, 19)));
        assert_eq!(parse_range("bytes=90-500", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=-10", 100), Some((90, 99)));
        assert_eq!(parse_range("bytes=100-", 100), None);
        assert_eq!(parse_range("bytes=0-", 0), None);
        assert_eq!(parse_range("items=0-1", 100), None);
    }

    fn st(pos: f64, paused: bool) -> State {
        State { pos, paused }
    }

    #[test]
    fn corrections() {
        assert_eq!(correction(false, st(10.0, false), 10.1), Fix::Speed(1.0));
        assert_eq!(correction(false, st(10.0, false), 9.5), Fix::Speed(1.04));
        assert_eq!(correction(false, st(10.0, false), 10.5), Fix::Speed(0.96));
        assert_eq!(correction(false, st(10.0, false), 8.0), Fix::Speed(1.10));
        assert_eq!(correction(false, st(10.0, false), 5.0), Fix::Seek(10.0));
        assert_eq!(correction(false, st(10.0, true), 9.5), Fix::Seek(10.0));
        assert_eq!(correction(false, st(10.0, true), 10.1), Fix::Speed(1.0));
    }

    #[test]
    fn first_sync_seeks_instead_of_speeding_up() {
        assert_eq!(correction(true, st(1.33, false), 0.10), Fix::Seek(1.33));
        assert_eq!(correction(true, st(1.33, false), 1.20), Fix::Speed(1.0));
    }

    #[tokio::test]
    async fn range_body_slices_across_pieces() {
        use crate::piece::PIECE_SIZE;
        let dir = std::env::temp_dir().join(format!("pw-client-test-{}", std::process::id()));
        let size = 2 * PIECE_SIZE + 5;
        let cache = cache::create_in(&dir, size).unwrap();
        let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        for i in 0..3 {
            let (o, l) = piece_span(size, i);
            cache
                .write_piece(i, &data[o as usize..(o + l) as usize])
                .unwrap();
        }
        let swarm = Arc::new(Mutex::new(None));
        let (start, end) = (PIECE_SIZE - 3, 2 * PIECE_SIZE + 2);
        let body = range_body(cache, swarm, start, end);
        let got = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(&got[..], &data[start as usize..=end as usize]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
