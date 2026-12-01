use crate::mpv::{Launch, Mpv};
use crate::proto::{self, Info, Open, State};
use anyhow::{Context, Result};
use iroh::endpoint::{Connection, SendStream};
use iroh_tickets::endpoint::EndpointTicket;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::watch;
use tracing::{info, warn};

const POLL: Duration = Duration::from_millis(500);
const CHUNK: usize = 256 * 1024;

pub async fn run(file: PathBuf, relay: bool, mpv: &Launch) -> Result<()> {
    let size = std::fs::metadata(&file)
        .with_context(|| format!("cannot open {}", file.display()))?
        .len();
    let name = file
        .file_name()
        .map_or("video".into(), |n| n.to_string_lossy().into_owned());
    let info = Arc::new(Info { name, size });

    let ep = proto::bind(relay).await?;
    if relay
        && tokio::time::timeout(Duration::from_secs(10), ep.online())
            .await
            .is_err()
    {
        warn!("no relay reached within 10 s; only direct connections will work");
    }
    let ticket = EndpointTicket::new(ep.addr());
    println!("\nShare this with your friends:\n\n  partywatch join {ticket}\n");

    let path = file.to_str().context("file path is not valid UTF-8")?;
    let player = Mpv::spawn(
        mpv,
        &[path, "--pause", "--keep-open=yes", "--force-window=yes"],
    )
    .await?;

    let (tx, rx) = watch::channel(State {
        pos: 0.0,
        paused: true,
    });
    let ep2 = ep.clone();
    tokio::spawn(async move {
        while let Some(incoming) = ep2.accept().await {
            let (rx, info, file) = (rx.clone(), info.clone(), file.clone());
            tokio::spawn(async move {
                match incoming.await {
                    Ok(conn) => {
                        let who = conn.remote_id().fmt_short().to_string();
                        info!("{who} joined");
                        let reason = serve(conn, rx, info, file).await;
                        info!("{who} left: {reason:#}");
                    }
                    Err(e) => warn!("incoming connection failed: {e:#}"),
                }
            });
        }
    });

    let mut tick = tokio::time::interval(POLL);
    while player.is_alive() {
        tick.tick().await;
        let (Ok(pos), Ok(paused)) = (
            player.get_f64("time-pos").await,
            player.get_bool("pause").await,
        ) else {
            continue;
        };
        tx.send_replace(State { pos, paused });
    }
    info!("mpv closed, shutting down");
    ep.close().await;
    Ok(())
}

/// Handles one client until its connection ends. Returns why it ended.
async fn serve(
    conn: Connection,
    rx: watch::Receiver<State>,
    info: Arc<Info>,
    file: PathBuf,
) -> anyhow::Error {
    loop {
        let (mut send, mut recv) = match conn.accept_bi().await {
            Ok(s) => s,
            Err(e) => return e.into(),
        };
        let (rx, info, file) = (rx.clone(), info.clone(), file.clone());
        tokio::spawn(async move {
            let res = match proto::read_msg::<Open>(&mut recv).await {
                Ok(Open::Control) => control(&mut send, rx, &info).await,
                Ok(Open::Read { offset, len }) => read_range(&mut send, &file, offset, len).await,
                Err(e) => Err(e),
            };
            if let Err(e) = res {
                tracing::debug!("stream ended: {e:#}");
            }
        });
    }
}

async fn control(send: &mut SendStream, mut rx: watch::Receiver<State>, info: &Info) -> Result<()> {
    proto::write_msg(send, info).await?;
    loop {
        let state = *rx.borrow_and_update();
        proto::write_msg(send, &state).await?;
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
