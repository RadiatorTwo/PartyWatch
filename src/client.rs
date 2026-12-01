use crate::mpv::{Launch, Mpv};
use crate::proto::{self, Info, Open, State};
use anyhow::{Context, Result};
use axum::body::Body;
use axum::extract::State as Ext;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use iroh::endpoint::Connection;
use iroh_tickets::endpoint::EndpointTicket;
use serde_json::json;
use tracing::info;

/// Drift below this is ignored, in seconds.
const TOLERANCE: f64 = 0.3;
/// Drift above this is fixed by seeking; below it by playing faster or slower.
const SEEK_ABOVE: f64 = 3.0;

pub async fn run(ticket: &str, relay: bool, mpv: &Launch) -> Result<()> {
    let ticket: EndpointTicket = ticket.trim().parse().context("invalid ticket")?;
    let ep = proto::bind(relay).await?;
    info!("connecting…");
    let connect = ep.connect(ticket.endpoint_addr().clone(), proto::ALPN);
    let conn = tokio::time::timeout(std::time::Duration::from_secs(30), connect)
        .await
        .context("host not reachable within 30 s")?
        .context("cannot reach host")?;
    let (mut send, mut ctl) = conn.open_bi().await?;
    proto::write_msg(&mut send, &Open::Control).await?;
    let info: Info = proto::read_msg(&mut ctl).await?;
    info!(
        "connected, host plays {} ({} MB)",
        info.name,
        info.size / 1_000_000
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/media", listener.local_addr()?);
    let app = axum::Router::new()
        .fallback(media)
        .with_state((conn.clone(), info.size));
    tokio::spawn(async move { axum::serve(listener, app).await });

    let title = format!("--force-media-title={}", info.name);
    let player = Mpv::spawn(
        mpv,
        &[
            &url,
            "--pause",
            "--keep-open=yes",
            "--force-window=yes",
            &title,
        ],
    )
    .await?;

    let mut speed = 1.0;
    while player.is_alive() {
        let Ok(host) = proto::read_msg::<State>(&mut ctl).await else {
            info!("host ended the session");
            break;
        };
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
        match correction(host, pos) {
            Fix::Seek(to) => {
                player.command(json!(["seek", to, "absolute"])).await?;
                speed = set_speed(&player, speed, 1.0).await?;
            }
            Fix::Speed(s) => speed = set_speed(&player, speed, s).await?,
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq)]
enum Fix {
    Seek(f64),
    Speed(f64),
}

fn correction(host: State, local_pos: f64) -> Fix {
    let behind = host.pos - local_pos;
    let drift = behind.abs();
    if drift > SEEK_ABOVE || (host.paused && drift > TOLERANCE) {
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

/// Serves the host's file to the local mpv as HTTP with Range support.
async fn media(
    Ext((conn, size)): Ext<(Connection, u64)>,
    method: Method,
    headers: HeaderMap,
) -> Response {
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
        match open_range(&conn, start, len).await {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("read from host failed: {e:#}");
                return Response::builder()
                    .status(StatusCode::BAD_GATEWAY)
                    .body(Body::empty())
                    .unwrap();
            }
        }
    };
    res.body(body).unwrap()
}

async fn open_range(conn: &Connection, offset: u64, len: u64) -> Result<Body> {
    let (mut send, recv) = conn.open_bi().await?;
    proto::write_msg(&mut send, &Open::Read { offset, len }).await?;
    send.finish()?;
    // Dropping the body (mpv seeks away) drops `recv`, which tells the host to stop sending.
    let chunks = futures_util::stream::try_unfold(recv, |mut r| async move {
        let chunk = r
            .read_chunk(256 * 1024)
            .await
            .map_err(std::io::Error::other)?;
        Ok::<_, std::io::Error>(chunk.map(|c| (c, r)))
    });
    Ok(Body::from_stream(chunks))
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
        assert_eq!(correction(st(10.0, false), 10.1), Fix::Speed(1.0));
        assert_eq!(correction(st(10.0, false), 9.5), Fix::Speed(1.04));
        assert_eq!(correction(st(10.0, false), 10.5), Fix::Speed(0.96));
        assert_eq!(correction(st(10.0, false), 8.0), Fix::Speed(1.10));
        assert_eq!(correction(st(10.0, false), 5.0), Fix::Seek(10.0));
        assert_eq!(correction(st(10.0, true), 9.5), Fix::Seek(10.0));
        assert_eq!(correction(st(10.0, true), 10.1), Fix::Speed(1.0));
    }
}
