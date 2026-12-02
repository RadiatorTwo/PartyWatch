use crate::code::RoomCode;
use crate::mpv::{Launch, Mpv};
use crate::proto::{self, Ctl, Info, Link, Open, State};
use anyhow::{Context, Result};
use iroh::Endpoint;
use iroh::endpoint::{Connection, SendStream};
use iroh_tickets::endpoint::EndpointTicket;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::{mpsc::UnboundedSender, watch};
use tokio::task::JoinSet;
use tracing::warn;

const POLL: Duration = Duration::from_millis(500);
const CHUNK: usize = 256 * 1024;
const PUBLISH_BUDGET: Duration = Duration::from_secs(15);
const LINK_EVERY: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub enum HostEvent {
    /// The room is open. `published` is false if the code may not resolve yet.
    Ready {
        code: String,
        ticket: String,
        published: bool,
    },
    /// A viewer is connected; sent about once a second with the current path.
    Viewer {
        id: String,
        link: Option<Link>,
    },
    ViewerLeft {
        id: String,
    },
}

/// Hosts `file` until mpv is closed or `stop` completes, then closes the connections
/// cleanly so viewers notice at once. Dropping the future also ends everything, mpv
/// included, but viewers then only notice after the QUIC idle timeout.
pub async fn run(
    file: PathBuf,
    relay: bool,
    mpv: &Launch,
    events: UnboundedSender<HostEvent>,
    stop: impl Future<Output = ()>,
) -> Result<()> {
    let size = std::fs::metadata(&file)
        .with_context(|| format!("Datei nicht lesbar: {}", file.display()))?
        .len();
    let name = file
        .file_name()
        .map_or("video".into(), |n| n.to_string_lossy().into_owned());
    let info = Arc::new(Info { name, size });
    let path = file.to_str().context("Dateipfad ist kein gültiges UTF-8")?;

    let code = RoomCode::random();
    let ep = proto::bind(relay, Some(code.secret_key())).await?;
    let player = Mpv::spawn(
        mpv,
        &[path, "--pause", "--keep-open=yes", "--force-window=yes"],
    )
    .await?;

    let (tx, rx) = watch::channel(State {
        pos: 0.0,
        paused: true,
    });
    let mut tasks = JoinSet::new();
    tasks.spawn(announce(ep.clone(), relay, code, events.clone()));
    tasks.spawn(accept(ep.clone(), rx, info, file.clone(), events));

    let mut tick = tokio::time::interval(POLL);
    let mut stop = std::pin::pin!(stop);
    while player.is_alive() {
        tokio::select! {
            _ = &mut stop => break,
            _ = tick.tick() => {}
        }
        let (Ok(pos), Ok(paused)) = (
            player.get_f64("time-pos").await,
            player.get_bool("pause").await,
        ) else {
            continue;
        };
        tx.send_replace(State { pos, paused });
    }
    tasks.shutdown().await;
    ep.close().await;
    Ok(())
}

async fn announce(ep: Endpoint, relay: bool, code: RoomCode, events: UnboundedSender<HostEvent>) {
    let published = relay && proto::wait_published(&ep, PUBLISH_BUDGET).await;
    let _ = events.send(HostEvent::Ready {
        code: code.to_string(),
        ticket: EndpointTicket::new(ep.addr()).to_string(),
        published,
    });
}

async fn accept(
    ep: Endpoint,
    rx: watch::Receiver<State>,
    info: Arc<Info>,
    file: PathBuf,
    events: UnboundedSender<HostEvent>,
) {
    let mut viewers = JoinSet::new();
    while let Some(incoming) = ep.accept().await {
        let (rx, info, file, events) = (rx.clone(), info.clone(), file.clone(), events.clone());
        viewers.spawn(async move {
            let conn = match incoming.await {
                Ok(conn) => conn,
                Err(e) => return warn!("incoming connection failed: {e:#}"),
            };
            let id = conn.remote_id().fmt_short().to_string();
            let ticker = report_link(conn.clone(), id.clone(), events.clone());
            let reason = tokio::select! {
                reason = serve(conn, rx, info, file) => reason,
                _ = ticker => unreachable!("link reporter never ends"),
            };
            tracing::info!("{id} left: {reason:#}");
            let _ = events.send(HostEvent::ViewerLeft { id });
        });
        while viewers.try_join_next().is_some() {}
    }
}

async fn report_link(conn: Connection, id: String, events: UnboundedSender<HostEvent>) {
    loop {
        let link = proto::link(&conn);
        let _ = events.send(HostEvent::Viewer {
            id: id.clone(),
            link,
        });
        tokio::time::sleep(LINK_EVERY).await;
    }
}

/// Handles one client until its connection ends. Returns why it ended.
async fn serve(
    conn: Connection,
    rx: watch::Receiver<State>,
    info: Arc<Info>,
    file: PathBuf,
) -> anyhow::Error {
    let mut streams = JoinSet::new();
    loop {
        let (mut send, mut recv) = match conn.accept_bi().await {
            Ok(s) => s,
            Err(e) => return e.into(),
        };
        let (rx, info, file) = (rx.clone(), info.clone(), file.clone());
        streams.spawn(async move {
            let res = match proto::read_msg::<Open>(&mut recv).await {
                Ok(Open::Control { .. }) => control(&mut send, rx, &info).await,
                Ok(Open::Read { offset, len }) => read_range(&mut send, &file, offset, len).await,
                Ok(_) => Err(anyhow::anyhow!("unsupported request")),
                Err(e) => Err(e),
            };
            if let Err(e) = res {
                tracing::debug!("stream ended: {e:#}");
            }
        });
        // Reap finished stream tasks so the set does not grow for the whole session.
        while streams.try_join_next().is_some() {}
    }
}

async fn control(send: &mut SendStream, mut rx: watch::Receiver<State>, info: &Info) -> Result<()> {
    proto::write_msg(send, info).await?;
    loop {
        let state = *rx.borrow_and_update();
        proto::write_msg(send, &Ctl::State(state)).await?;
        rx.changed().await?;
    }
}

async fn read_range(send: &mut SendStream, file: &Path, offset: u64, len: u64) -> Result<()> {
    let mut f = tokio::fs::File::open(file).await?;
    f.seek(std::io::SeekFrom::Start(offset)).await?;
    let mut f = f.take(len);
    let mut buf = vec![0; CHUNK];
    loop {
        let n = f.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        send.write_all(&buf[..n]).await?;
    }
    send.finish()?;
    Ok(())
}
