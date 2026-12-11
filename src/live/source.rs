//! The live source: captures a window and its process audio, encodes both and
//! publishes MPEG-TS chunks to a `Feed`.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use anyhow::{Context, Result, anyhow};
use tokio::sync::watch;
use tracing::{info, warn};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

use super::audio::AudioCapture;
use super::capture::{Capture, create_device, window_size};
use super::encode::{AudioEncoder, VideoEncoder, force_software};
use super::feed::Feed;
use super::fit::output_size;
use super::ts::TsMuxer;
use super::window::WindowEntry;
use crate::proto::LiveStatus;

const FPS: u32 = 30;
const HARDWARE_MAX: (u32, u32) = (1920, 1080);
const SOFTWARE_MAX: (u32, u32) = (1280, 720);

/// `None` while running; the first worker to finish sets the outcome.
type Outcome = watch::Sender<Option<Result<(), String>>>;

/// Captures, encodes and publishes until the window closes, a fatal error
/// occurs or it is dropped. Dropping stops and joins the worker threads and
/// closes the feed.
pub struct Source {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
    outcome: watch::Receiver<Option<Result<(), String>>>,
    feed: Feed,
}

/// What both workers share.
struct Shared {
    /// QPC time of pts 0, 100 ns units.
    t0: i64,
    feed: Feed,
    /// The muxer, and whether a video keyframe went out yet: until then audio
    /// is dropped so the feed starts at a keyframe.
    mux: Mutex<(TsMuxer, bool)>,
    stop: Arc<AtomicBool>,
    outcome: Outcome,
}

impl Shared {
    /// 100 ns QPC time → 90 kHz pts since `t0`.
    fn pts(&self, qpc: i64) -> u64 {
        ((qpc - self.t0).max(0) as i128 * 9 / 1000) as u64
    }

    fn finish(&self, res: Result<()>) {
        if let Err(e) = &res {
            warn!("live source failed: {e:#}");
        }
        let res = res.map_err(|e| format!("{e:#}"));
        self.outcome.send_if_modified(|o| {
            let first = o.is_none();
            if first {
                *o = Some(res);
            }
            first
        });
        self.stop.store(true, Ordering::SeqCst);
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
}

impl Source {
    pub fn start(
        window: &WindowEntry,
        feed: Feed,
        status: watch::Sender<LiveStatus>,
    ) -> Result<Source> {
        let stop = Arc::new(AtomicBool::new(false));
        let (outcome, outcome_rx) = watch::channel(None);
        let shared = Arc::new(Shared {
            t0: qpc_now(),
            feed: feed.clone(),
            mux: Mutex::new((TsMuxer::new(), false)),
            stop: stop.clone(),
            outcome,
        });
        let (ready_tx, ready) = sync_channel(2);
        let hwnd = window.hwnd;
        let pid = window.pid;
        let mut source = Source {
            stop,
            threads: Vec::new(),
            outcome: outcome_rx,
            feed,
        };
        source.threads.push(worker(
            "live-video",
            shared.clone(),
            ready_tx.clone(),
            move |s, ready| video(s, ready, hwnd, status),
        )?);
        source
            .threads
            .push(worker("live-audio", shared, ready_tx, move |s, ready| {
                audio(s, ready, pid)
            })?);
        for _ in 0..2 {
            // On error, dropping `source` stops and joins the other worker.
            ready
                .recv()
                .map_err(|_| anyhow!("live worker died while starting"))??;
        }
        Ok(source)
    }

    /// `Ok` once the window is closed, `Err` on a fatal error.
    pub fn ended(&self) -> impl Future<Output = Result<()>> + use<> {
        let mut rx = self.outcome.clone();
        async move {
            match rx.wait_for(Option::is_some).await {
                Ok(o) => o.clone().expect("checked").map_err(anyhow::Error::msg),
                // All workers gone without an outcome: only on drop.
                Err(_) => Ok(()),
            }
        }
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        self.feed.close();
    }
}

/// Runs `body` on a named thread; it reports its start on `ready` and its end
/// (including a panic) to the outcome.
fn worker(
    name: &str,
    shared: Arc<Shared>,
    ready: SyncSender<Result<()>>,
    body: impl FnOnce(&Shared, &SyncSender<Result<()>>) -> Result<()> + Send + 'static,
) -> Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let res = std::panic::catch_unwind(AssertUnwindSafe(|| body(&shared, &ready)))
                .unwrap_or_else(|_| Err(anyhow!("live worker panicked")));
            shared.finish(res);
        })
        .context("spawn live worker")
}

/// Starts the encoder of the given kind and a capture at its size.
fn open_video(
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    hwnd: isize,
    hardware: bool,
) -> Result<(VideoEncoder, Capture, u32, u32)> {
    let (ww, wh) = window_size(hwnd)?;
    let (max_w, max_h) = if hardware { HARDWARE_MAX } else { SOFTWARE_MAX };
    let (w, h) = output_size(ww, wh, max_w, max_h);
    let encoder = if hardware {
        VideoEncoder::hardware(device, w, h)?
    } else {
        VideoEncoder::software(w, h)?
    };
    let capture = Capture::start(device, hwnd, w, h)?;
    Ok((encoder, capture, w, h))
}

fn video(
    s: &Shared,
    ready: &SyncSender<Result<()>>,
    hwnd: isize,
    status: watch::Sender<LiveStatus>,
) -> Result<()> {
    let started = (|| {
        let device = create_device()?;
        let opened = if force_software() {
            info!("software encoder forced");
            None
        } else {
            open_video(&device, hwnd, true)
                .inspect_err(|e| warn!("hardware encoding unavailable: {e:#}"))
                .ok()
        };
        let opened = match opened {
            Some(o) => o,
            None => open_video(&device, hwnd, false)?,
        };
        Ok((device, opened))
    })();
    let (device, (mut encoder, mut capture, w, h)) = match started {
        Ok(v) => v,
        Err(e) => {
            let _ = ready.send(Err(e));
            return Ok(());
        }
    };
    set_status(&status, &encoder, w, h);
    let _ = ready.send(Ok(()));

    while !s.stopped() {
        let Some(frame) = capture.next_frame()? else {
            info!("shared window closed");
            return Ok(());
        };
        let pts = s.pts(frame.qpc);
        let out = match encoder.encode(&frame, pts) {
            Ok(out) => out,
            Err(e) if encoder.is_hardware() => {
                warn!("hardware encoder failed, switching to software: {e:#}");
                drop(frame);
                // The new encoder comes first, so COM stays up on this thread.
                let (sw, cap, w, h) = open_video(&device, hwnd, false)?;
                encoder = sw;
                capture = cap;
                encoder.force_keyframe();
                set_status(&status, &encoder, w, h);
                continue;
            }
            Err(e) => return Err(e),
        };
        let mut m = s.mux.lock().unwrap();
        for v in out {
            if !m.1 && !v.key {
                continue;
            }
            m.1 = true;
            let chunk = m.0.video(v.pts, &v.annexb, v.key);
            s.feed.publish(chunk);
        }
    }
    Ok(())
}

fn audio(s: &Shared, ready: &SyncSender<Result<()>>, pid: u32) -> Result<()> {
    let started = AudioCapture::start(pid).and_then(|c| Ok((c, AudioEncoder::new()?)));
    let (mut capture, mut encoder) = match started {
        Ok(v) => {
            let _ = ready.send(Ok(()));
            v
        }
        Err(e) => {
            let _ = ready.send(Err(e));
            return Ok(());
        }
    };
    while !s.stopped() {
        let block = capture.read()?;
        if block.samples.is_empty() {
            continue;
        }
        let out = encoder.encode(&block, s.pts(block.qpc))?;
        let mut m = s.mux.lock().unwrap();
        if !m.1 {
            continue;
        }
        for a in out {
            let chunk = m.0.audio(a.pts, &a.adts);
            s.feed.publish(chunk);
        }
    }
    Ok(())
}

fn set_status(status: &watch::Sender<LiveStatus>, encoder: &VideoEncoder, w: u32, h: u32) {
    let hardware = encoder.is_hardware();
    let encoder = encoder_label(encoder.name(), hardware);
    info!("live: {w}x{h} @ {FPS} fps, {encoder}");
    status.send_modify(|s| {
        *s = LiveStatus {
            width: w,
            height: h,
            fps: FPS,
            hardware,
            encoder,
            viewers: s.viewers,
        }
    });
}

/// `Hardware (NVENC|AMF|QSV)` from the MFT friendly name, else `Hardware`; or `Software`.
pub fn encoder_label(name: &str, hardware: bool) -> String {
    if !hardware {
        return "Software".into();
    }
    let vendor = [("NVIDIA", "NVENC"), ("AMD", "AMF"), ("Intel", "QSV")]
        .into_iter()
        .find(|(v, _)| name.contains(v));
    match vendor {
        Some((_, api)) => format!("Hardware ({api})"),
        None => "Hardware".into(),
    }
}

/// Current QPC time in 100 ns units.
fn qpc_now() -> i64 {
    let (mut c, mut f) = (0, 1);
    // SAFETY: valid out pointers; QPC cannot fail on XP and later.
    unsafe {
        let _ = QueryPerformanceFrequency(&raw mut f);
        let _ = QueryPerformanceCounter(&raw mut c);
    }
    (c as i128 * 10_000_000 / f as i128) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::ts::{AUDIO_PID, PMT_PID, VIDEO_PID};
    use crate::live::window;
    use crate::live::wire::Chunk;
    use std::collections::HashMap;
    use std::time::Duration;
    use tokio::sync::broadcast::error::TryRecvError;

    fn pid(p: &[u8]) -> u16 {
        (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2])
    }

    /// PES PTS of every packet in the chunk that starts a PES, with its PID.
    fn pes_pts(chunk: &[u8]) -> Vec<(u16, u64)> {
        assert_eq!(chunk.len() % 188, 0, "chunk is not whole TS packets");
        let mut out = Vec::new();
        for p in chunk.chunks(188) {
            assert_eq!(p[0], 0x47, "lost sync");
            let pid = pid(p);
            if p[1] & 0x40 == 0 || (pid != VIDEO_PID && pid != AUDIO_PID) {
                continue;
            }
            let start = if p[3] & 0x20 != 0 {
                5 + p[4] as usize
            } else {
                4
            };
            let pes = &p[start..];
            assert_eq!(&pes[..3], &[0, 0, 1], "PES start code");
            let b = &pes[9..14];
            let pts = (u64::from(b[0] >> 1 & 7) << 30)
                | (u64::from(b[1]) << 22)
                | (u64::from(b[2] >> 1) << 15)
                | (u64::from(b[3]) << 7)
                | u64::from(b[4] >> 1);
            out.push((pid, pts));
        }
        out
    }

    #[test]
    fn encoder_labels() {
        assert_eq!(
            encoder_label("NVIDIA H.264 Encoder MFT", true),
            "Hardware (NVENC)"
        );
        assert_eq!(encoder_label("AMDh264Encoder", true), "Hardware (AMF)");
        assert_eq!(
            encoder_label("Intel® Quick Sync Video H.264 Encoder MFT", true),
            "Hardware (QSV)"
        );
        assert_eq!(encoder_label("Other MFT", true), "Hardware");
        assert_eq!(encoder_label("H264 Encoder MFT", false), "Software");
    }

    /// Captures a real window into memory only; nothing is shown or played.
    #[test]
    #[ignore = "needs a GPU, an audio device and a visible window"]
    fn source_produces_playable_ts() {
        let entry = window::list().into_iter().next().expect("no window");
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
        let source = Source::start(&entry, feed, status).expect("start");
        let s = status_rx.borrow().clone();
        println!("{s:?}");
        assert!(s.width > 0 && s.height > 0 && s.fps == 30, "status not set");
        std::thread::sleep(Duration::from_secs(3));
        drop(source);

        let mut chunks: Vec<Chunk> = Vec::new();
        loop {
            match rx.try_recv() {
                Ok(c) => chunks.push(c),
                Err(TryRecvError::Closed) => break,
                Err(e) => panic!("feed: {e:?}"),
            }
        }

        let first = chunks.first().expect("no chunks");
        assert!(first.key, "first chunk is not a keyframe");
        assert_eq!(pid(&first.data[..188]), 0x0000, "PAT first");
        assert_eq!(pid(&first.data[188..376]), PMT_PID, "PMT second");

        let mut last: HashMap<u16, u64> = HashMap::new();
        let mut video = 0usize;
        let mut keys = Vec::new();
        for c in &chunks {
            for (pid, pts) in pes_pts(&c.data) {
                if let Some(&prev) = last.get(&pid) {
                    assert!(pts >= prev, "PID {pid:#x}: PTS {pts} after {prev}");
                }
                last.insert(pid, pts);
                if pid == VIDEO_PID {
                    if c.key {
                        keys.push(video);
                    }
                    video += 1;
                }
            }
        }
        let audio = chunks.len() - video;
        println!(
            "{} chunks: {video} video, {audio} audio, keyframes at {keys:?}",
            chunks.len()
        );
        assert!(keys.len() >= 2, "keyframes at {keys:?} of {video}");
        for w in keys.windows(2) {
            assert!((58..=62).contains(&(w[1] - w[0])), "keyframes at {keys:?}");
        }
        let (v, a) = (last[&VIDEO_PID], last[&AUDIO_PID]);
        println!(
            "last PTS: video {v}, audio {a}, diff {} ms",
            (v as i64 - a as i64) / 90
        );
        assert!(v.abs_diff(a) <= 18_000, "video {v} vs audio {a}");
    }
}
