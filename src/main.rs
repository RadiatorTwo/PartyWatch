mod client;
mod host;
mod mpv;
mod proto;

use clap::{Parser, Subcommand};
use std::path::PathBuf;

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
    /// Join a host with the ticket it printed.
    Join { ticket: String },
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
        Cmd::Host { file } => host::run(file, relay, &mpv).await,
        Cmd::Join { ticket } => client::run(&ticket, relay, &mpv).await,
    }
}
