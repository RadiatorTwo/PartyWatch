use clap::{Parser, Subcommand};
use partywatch::client::{self, ClientEvent};
use partywatch::code::JoinTarget;
use partywatch::host::{self, HostEvent};
use partywatch::mpv;
use partywatch::proto::LiveStatus;
use std::collections::HashMap;
use std::path::PathBuf;
use tokio::sync::mpsc;
use tracing::{info, warn};

/// Watch a local video together over the internet, peer to peer.
#[derive(Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
    /// Path to the mpv executable. Default: mpv next to partywatch, else mpv on PATH.
    #[arg(long, global = true, env = "PARTYWATCH_MPV")]
    mpv: Option<String>,
    /// Extra option passed to mpv, repeatable (e.g. --mpv-arg=--fs).
    #[arg(long = "mpv-arg", global = true, allow_hyphen_values = true)]
    mpv_args: Vec<String>,
    /// Disable iroh relays: only direct connections (LAN, open ports).
    #[arg(long, global = true)]
    no_relay: bool,
}

#[derive(Subcommand)]
enum Cmd {
    /// Play a file and let others join.
    Host {
        file: PathBuf,
        /// Do not let viewers pause and resume for everyone.
        #[arg(long)]
        no_viewer_pause: bool,
    },
    /// Join a host with its room code (or the full ticket).
    Join { code: String },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "partywatch=info".into()),
        )
        .init();
    let cli = Cli::parse();
    let relay = !cli.no_relay;
    let mpv = mpv::Launch {
        bin: cli.mpv.unwrap_or_else(mpv::bundled_or_path),
        extra: cli.mpv_args,
    };
    match cli.cmd {
        Cmd::Host {
            file,
            no_viewer_pause,
        } => {
            let (tx, mut rx) = mpsc::unbounded_channel();
            tokio::spawn(async move {
                let (mut shown, mut drops) = (HashMap::new(), HashMap::new());
                while let Some(ev) = rx.recv().await {
                    print_host(ev, &mut shown, &mut drops);
                }
            });
            let (_allow, allowed) = tokio::sync::watch::channel(!no_viewer_pause);
            host::run(file, relay, &mpv, allowed, tx, ctrl_c()).await
        }
        Cmd::Join { code } => {
            let target = JoinTarget::parse(&code)?;
            let (tx, mut rx) = mpsc::unbounded_channel();
            tokio::spawn(async move {
                let mut last = None;
                let mut shown = (None, 0);
                while let Some(ev) = rx.recv().await {
                    match ev {
                        ClientEvent::Connected { name, live: false } => {
                            info!("connected, host plays {name}")
                        }
                        ClientEvent::Connected { name, live: true } => {
                            info!("connected, host shares {name} live")
                        }
                        ClientEvent::Link(link) if link.map(|l| l.relay) != last => {
                            last = link.map(|l| l.relay);
                            info!("link: {}", link.map_or("unknown".into(), |l| l.to_string()));
                        }
                        ClientEvent::Link(_) | ClientEvent::Peers(_) => {}
                        ClientEvent::Progress { percent, peers } => {
                            // Log in 10 % steps and when the peer count changes.
                            let now = (Some(percent / 10), peers);
                            if now != shown {
                                shown = now;
                                info!("preloaded {percent} %, {peers} other viewers");
                            }
                        }
                        ClientEvent::PauseAllowed(true) => {
                            info!("pausing in mpv pauses for everyone")
                        }
                        ClientEvent::PauseAllowed(false) => info!("host forbids pausing"),
                        ClientEvent::HostEnded => info!("host ended the session"),
                        ClientEvent::Live(s) => info!("live: {}", live_status(&s)),
                        ClientEvent::Buffer(secs) => tracing::debug!("buffer {secs:.1} s"),
                        ClientEvent::Drops(n) => warn!("{n} drops, connection too slow"),
                    }
                }
            });
            client::run(target, relay, &mpv, tx, ctrl_c()).await
        }
    }
}

async fn ctrl_c() {
    let _ = tokio::signal::ctrl_c().await;
}

/// `shown`: the 10 % step last logged per viewer; `drops`: its drop count last logged.
fn print_host(ev: HostEvent, shown: &mut HashMap<String, u8>, drops: &mut HashMap<String, u32>) {
    match ev {
        HostEvent::Ready {
            code,
            ticket,
            published,
        } => {
            println!(
                "
Code:   {code}
Ticket: {ticket}
"
            );
            if !published {
                warn!("code may not resolve (no relay or DNS not confirmed); use the ticket");
            }
        }
        HostEvent::Viewer { id, link, progress } => {
            tracing::debug!(
                "{id}: {} · {progress} %",
                link.map_or("unknown".into(), |l| l.to_string())
            );
            if progress_step(shown, &id, progress) {
                info!("{id} preloaded {progress} %");
            }
        }
        HostEvent::ViewerLeft { id } => {
            shown.remove(&id);
            drops.remove(&id);
            info!("{id} left");
        }
        HostEvent::ViewerPaused { id, paused } => {
            info!("{id} {}", if paused { "paused" } else { "resumed" });
        }
        HostEvent::Live(s) => info!("live: {}", live_status(&s)),
        HostEvent::ViewerLive {
            id,
            backlog,
            drops: n,
        } => {
            tracing::debug!("{id}: backlog {:.1} s, {n} drops", backlog.as_secs_f64());
            if drops.insert(id.clone(), n).unwrap_or(0) != n {
                warn!("{id}: {n} drops, connection too slow");
            }
        }
    }
}

fn live_status(s: &LiveStatus) -> String {
    format!(
        "{}x{} @ {} fps, {}, {} viewers",
        s.width, s.height, s.fps, s.encoder, s.viewers
    )
}

/// True when `progress` reached another 10 % step for viewer `id`.
fn progress_step(shown: &mut HashMap<String, u8>, id: &str, progress: u8) -> bool {
    let step = progress / 10;
    shown.insert(id.to_string(), step) != Some(step)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_logged_on_10_percent_steps() {
        let mut shown = HashMap::new();
        let logged: Vec<u8> = [0, 5, 9, 10, 15, 31, 31, 100]
            .into_iter()
            .filter(|&p| progress_step(&mut shown, "a", p))
            .collect();
        assert_eq!(logged, [0, 10, 31, 100]);
        assert!(progress_step(&mut shown, "b", 50));
    }
}
