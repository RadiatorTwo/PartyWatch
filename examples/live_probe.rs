//! Captures a window into an MPEG-TS file, for checking the live pipeline.
//!
//! `cargo run --example live_probe -- <title substring> <seconds> <out.ts>`

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
    use std::io::Write;
    use std::time::{Duration, Instant};

    use anyhow::{Context, bail};
    use partywatch::live::feed::Feed;
    use partywatch::live::source::Source;
    use partywatch::live::window;
    use partywatch::proto::LiveStatus;
    use tokio::sync::{broadcast::error::RecvError, watch};

    tracing_subscriber::fmt::init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [needle, seconds, out] = args.as_slice() else {
        bail!("usage: live_probe <title substring> <seconds> <out.ts>");
    };
    let seconds: u64 = seconds.parse().context("seconds")?;

    let windows = window::list();
    let needle_lc = needle.to_lowercase();
    let Some(entry) = windows
        .iter()
        .find(|w| w.title.to_lowercase().contains(&needle_lc))
    else {
        println!("no window matches {needle:?}; shareable windows:");
        for w in &windows {
            println!("  {:?} ({}, pid {})", w.title, w.process, w.pid);
        }
        return Ok(());
    };
    println!("sharing {:?} ({})", entry.title, entry.process);

    let feed = Feed::new();
    let (_, mut rx) = feed.subscribe();
    let (status, status_rx) = watch::channel(LiveStatus {
        width: 0,
        height: 0,
        fps: 0,
        hardware: false,
        encoder: String::new(),
        viewers: 0,
    });
    let mut file = std::io::BufWriter::new(std::fs::File::create(out)?);
    let writer = std::thread::spawn(move || -> anyhow::Result<(u64, u64, u64)> {
        let (mut chunks, mut keys, mut bytes) = (0, 0, 0);
        loop {
            match rx.blocking_recv() {
                Ok(c) => {
                    file.write_all(&c.data)?;
                    chunks += 1;
                    keys += u64::from(c.key);
                    bytes += c.data.len() as u64;
                }
                Err(RecvError::Lagged(n)) => eprintln!("lagged by {n} chunks"),
                Err(RecvError::Closed) => break,
            }
        }
        file.flush()?;
        Ok((chunks, keys, bytes))
    });

    let source = Source::start(entry, feed, status)?;
    let ended = source.ended();
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;
    let early = rt.block_on(async { tokio::time::timeout_at(deadline.into(), ended).await.ok() });
    let s = status_rx.borrow().clone();
    drop(source);
    let (chunks, keys, bytes) = writer.join().expect("writer panicked")?;

    if let Some(r) = early {
        println!("source ended early: {r:?}");
    }
    println!("encoder:   {} (hardware: {})", s.encoder, s.hardware);
    println!("size:      {}x{} @ {} fps", s.width, s.height, s.fps);
    println!("chunks:    {chunks}");
    println!("keyframes: {keys}");
    println!("bytes:     {bytes} -> {out}");
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("live_probe needs Windows");
}
