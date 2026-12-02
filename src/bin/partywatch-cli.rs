use clap::{Parser, Subcommand};
use partywatch::client::{self, ClientEvent};
use partywatch::code::JoinTarget;
use partywatch::host::{self, HostEvent};
use partywatch::mpv;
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
    Host { file: PathBuf },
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
        Cmd::Host { file } => {
            let (tx, mut rx) = mpsc::unbounded_channel();
            tokio::spawn(async move {
                while let Some(ev) = rx.recv().await {
                    print_host(ev);
                }
            });
            host::run(file, relay, &mpv, tx, ctrl_c()).await
        }
        Cmd::Join { code } => {
            let target = JoinTarget::parse(&code)?;
            let (tx, mut rx) = mpsc::unbounded_channel();
            tokio::spawn(async move {
                let mut last = None;
                let mut shown = (None, 0);
                while let Some(ev) = rx.recv().await {
                    match ev {
                        ClientEvent::Connected { name } => info!("connected, host plays {name}"),
                        ClientEvent::Link(link) if link.map(|l| l.relay) != last => {
                            last = link.map(|l| l.relay);
                            info!("link: {}", link.map_or("unknown".into(), |l| l.to_string()));
                        }
                        ClientEvent::Link(_) => {}
                        ClientEvent::Progress { percent, peers } => {
                            // Log in 10 % steps and when the peer count changes.
                            let now = (Some(percent / 10), peers);
                            if now != shown {
                                shown = now;
                                info!("preloaded {percent} %, {peers} other viewers");
                            }
                        }
                        ClientEvent::HostEnded => info!("host ended the session"),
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

fn print_host(ev: HostEvent) {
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
        HostEvent::Viewer { id, link, progress } => tracing::debug!(
            "{id}: {} · {progress} %",
            link.map_or("unknown".into(), |l| l.to_string())
        ),
        HostEvent::ViewerLeft { id } => info!("{id} left"),
    }
}
