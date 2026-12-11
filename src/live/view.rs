//! Viewer side of a live room: receives chunks and hands them to the local mpv over HTTP.

use super::feed::Feed;
use super::wire::read_chunk;
use crate::client::ClientEvent;
use crate::mpv::{Launch, Mpv};
use crate::proto::{self, Ctl, Open};
use anyhow::Result;
use axum::body::Body;
use axum::extract::State as Ext;
use axum::http::header;
use axum::response::Response;
use iroh::endpoint::{Connection, RecvStream};
use serde_json::json;
use std::convert::Infallible;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};
use tokio::task::JoinSet;

/// How often mpv is asked for its buffer and pause state.
const POLL: Duration = Duration::from_millis(500);
/// Often enough for the window to show smooth transfer rates.
const LINK_EVERY: Duration = Duration::from_millis(250);

/// Opens the live stream and publishes every chunk into `feed` until the host ends it.
pub async fn receive(conn: &Connection, feed: Feed) -> Result<()> {
    let (mut send, mut recv) = conn.open_bi().await?;
    proto::write_msg(&mut send, &Open::Live).await?;
    send.finish()?;
    while let Some(chunk) = read_chunk(&mut recv).await? {
        feed.publish(chunk);
    }
    Ok(())
}

/// Plays a live room in mpv until mpv is closed, the host ends or `stop` completes.
/// `ctl` is the control stream after `Info`.
pub async fn run_viewer(
    conn: Connection,
    mut ctl: RecvStream,
    info_name: String,
    mpv: &Launch,
    events: UnboundedSender<ClientEvent>,
    stop: impl Future<Output = ()>,
) -> Result<()> {
    let feed = Feed::new();
    let mut tasks = JoinSet::new();
    let (c, f) = (conn.clone(), feed.clone());
    tasks.spawn(async move {
        if let Err(e) = receive(&c, f.clone()).await {
            tracing::warn!("live stream ended: {e:#}");
        }
        // Ends the HTTP body, so mpv reaches the end of the stream.
        f.close();
    });
    let (ctl_tx, mut ctl_rx) = unbounded_channel();
    tasks.spawn(async move {
        while let Ok(msg) = proto::read_msg::<Ctl>(&mut ctl).await {
            if ctl_tx.send(msg).is_err() {
                break;
            }
        }
    });
    let (c, ev) = (conn.clone(), events.clone());
    tasks.spawn(async move {
        loop {
            let _ = ev.send(ClientEvent::Link(proto::link(&c)));
            tokio::time::sleep(LINK_EVERY).await;
        }
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/live", listener.local_addr()?);
    let app = axum::Router::new()
        .route("/live", axum::routing::get(live))
        .with_state(feed.clone());
    tasks.spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let title = format!("--force-media-title={info_name}");
    let player = Mpv::spawn(
        mpv,
        &[
            &url,
            &title,
            "--hwdec=auto-safe",
            "--force-window=yes",
            "--demuxer-lavf-format=mpegts",
            "--cache=yes",
            "--cache-secs=2",
            "--keep-open=no",
        ],
    )
    .await?;

    let mut tick = tokio::time::interval(POLL);
    let mut stop = std::pin::pin!(stop);
    let mut paused = false;
    while player.is_alive() {
        tokio::select! {
            _ = &mut stop => break,
            msg = ctl_rx.recv() => match msg {
                Some(Ctl::Live(status)) => {
                    let _ = events.send(ClientEvent::Live(status));
                }
                Some(Ctl::Drops(n)) => {
                    let _ = events.send(ClientEvent::Drops(n));
                }
                Some(Ctl::State(_) | Ctl::Peers(_)) => {}
                None => {
                    let _ = events.send(ClientEvent::HostEnded);
                    break;
                }
            },
            _ = tick.tick() => {
                if let Ok(secs) = player.get_f64("demuxer-cache-duration").await {
                    let _ = events.send(ClientEvent::Buffer(secs));
                }
                if let Ok(now) = player.get_bool("pause").await {
                    // Resuming jumps back to the live edge: the server starts each
                    // request at the latest keyframe.
                    if paused && !now {
                        let _ = player.command(json!(["loadfile", url, "replace"])).await;
                    }
                    paused = now;
                }
            }
        }
    }
    tasks.shutdown().await;
    feed.close();
    Ok(())
}

async fn live(Ext(feed): Ext<Feed>) -> Response {
    Response::builder()
        .header(header::CONTENT_TYPE, "video/mp2t")
        .body(live_body(&feed))
        .unwrap()
}

/// The current GOP, then every new chunk until the feed closes. A reader that falls
/// behind skips to the next keyframe. No length: the stream is endless.
fn live_body(feed: &Feed) -> Body {
    let (gop, rx) = feed.subscribe();
    let chunks = futures_util::stream::unfold(
        (gop.into_iter(), rx, false),
        |(mut gop, mut rx, mut skip)| async move {
            if let Some(c) = gop.next() {
                return Some((Ok::<_, Infallible>(c.data), (gop, rx, skip)));
            }
            loop {
                match rx.recv().await {
                    Ok(c) if skip && !c.key => {}
                    Ok(c) => return Some((Ok(c.data), (gop, rx, false))),
                    Err(RecvError::Lagged(_)) => skip = true,
                    Err(RecvError::Closed) => return None,
                }
            }
        },
    );
    Body::from_stream(chunks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::wire::Chunk;

    fn ch(pts: u64, key: bool) -> Chunk {
        Chunk {
            pts,
            key,
            data: vec![pts as u8; 3].into(),
        }
    }

    #[tokio::test]
    async fn body_starts_at_latest_keyframe() {
        let feed = Feed::new();
        for c in [ch(1, true), ch(2, false), ch(3, true), ch(4, false)] {
            feed.publish(c);
        }
        let body = live_body(&feed);
        feed.publish(ch(5, false));
        feed.close();
        let got = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        assert_eq!(&got[..], &[3, 3, 3, 4, 4, 4, 5, 5, 5]);
    }
}
