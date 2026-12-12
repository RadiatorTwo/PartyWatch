# Live-Modus (Fenster teilen) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The host shares one window live: picture plus only that application's audio, encoded natively on Windows and sent to 2–4 viewers who watch it in mpv.

**Architecture:** New protocol `partywatch/4`; `Info` says file or live. In live mode a Windows-only source (Windows.Graphics.Capture + WASAPI process loopback → Media Foundation H.264/AAC → own MPEG-TS muxer) publishes `Chunk`s (one access unit each, keyframe chunks start with PAT/PMT) into a `Feed` that keeps the current GOP. The host serves each viewer from the `Feed` over one `Open::Live` stream through a time-bounded `Backlog` that drops to the next keyframe when it overflows. The viewer republishes received chunks into a local `Feed` that the existing local HTTP server streams to mpv without a length.

**Tech Stack:** Rust 2024, tokio, iroh 1 (QUIC streams), postcard, axum, eframe; new: crate `windows` (WinRT + COM: Graphics.Capture, Direct3D11, Media Foundation, Core Audio), `bytes`.

**Spec:** `docs/superpowers/specs/2026-12-11-live-fenster-teilen-design.md`

## Global Constraints

- ALPN `partywatch/4`. Control frames stay u32-LE length + postcard, max 64 KiB. Live chunks use their own framing (Task 1), max 8 MiB per chunk.
- Host live mode only on Windows 10 2004 (build 19041) or newer. Everything else in `src/live/` that touches Windows APIs is `#[cfg(windows)]`; pure modules (`ts`, `feed`, `wire`, `fit`) build everywhere.
- No external binaries besides mpv. No ffmpeg.
- Output: at most 1920×1080, aspect kept, even width/height, 30 fps constant (repeat last frame). Hardware H.264 ≈ 6 Mbit/s CBR, low latency, no B-frames, keyframe every 2 s (60 frames). Software fallback: at most 1280×720, ≈ 4 Mbit/s. Audio: AAC-LC 48 kHz stereo 160 kbit/s, ADTS.
- Fixed bitrate, no adaptation during a session.
- Per-viewer backlog limit 3 s of media time; overflow drops to the next keyframe.
- Audio = process tree of the window's PID (`PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`). Never system audio.
- Windows of `explorer.exe`, PartyWatch itself and mpv are never offered. `ApplicationFrameHost.exe` windows use the PID of their `Windows.UI.Core.CoreWindow` child, else are not offered.
- Cursor not captured. Capture border off where the OS allows it (Windows 11).
- Host starts no mpv in live mode. "Teilen beenden" closes the room for everyone. Shared window closed → session ends, host sees `Das geteilte Fenster wurde geschlossen.`
- File mode behaves exactly as before (only the ALPN changes).
- Tests never play user files and never open mpv windows. Hardware-dependent tests are `#[ignore]` and use synthetic frames/sound or only capture into memory.
- User-facing strings German, code/comments English. No AI attribution in commits.
- `cargo clippy --all-targets` warning-free; `cargo test` green after each task.

## Plan Decisions (not in spec)

- The viewer opens the live stream as a bi stream `Open::Live` after `Info` says live (instead of the host opening a uni stream). Keeps the rule "every stream starts with `Open` from the client".
- Chunk = all TS packets of one access unit (one video frame or one AAC frame). Keyframe chunks start with PAT+PMT, so any keyframe chunk is a valid entry point for mpv.
- Viewer local pause: on resume the client runs `loadfile <url> replace`; the local HTTP server starts every request at the latest keyframe, so mpv lands at the live edge.
- Viewer learns its own drop count through `Ctl::Drops(u32)` from the host.
- Encoder label in the GUI: `Hardware (NVENC|AMF|QSV)` from the MFT friendly name (`NVIDIA`→NVENC, `AMD`→AMF, `Intel`→QSV, otherwise just `Hardware`), or `Software`.
- `PARTYWATCH_SOFTWARE_ENCODER=1` forces the software encoder (to test the fallback by hand).
- Version check: `ApiInformation::IsApiContractPresentByMajor("Windows.Foundation.UniversalApiContract", 10)` (= 19041) and `GraphicsCaptureSession::IsSupported()`.

## Review Focus

1. **Browser is silent** (video paused, muted tab): process loopback delivers no packets; audio track must stay continuous or mpv stalls waiting for audio. Test: Task 6 `gap_fills_silence_up_to_now`.
2. **Host resizes or minimizes the shared window**: content size changes or becomes 0×0; output must keep the fixed size (letterboxed) and keep repeating the last frame, no crash. Test: Task 5 `fit_letterboxes_into_fixed_output`, `fit_rejects_empty_source`.
3. **Viewer joins mid-stream**: first bytes must be PAT/PMT + keyframe. Test: Task 4 `late_viewer_starts_at_keyframe`.
4. **One slow viewer**: others unaffected, slow one drops to next keyframe and sees its drop count. Test: Task 3 `overflow_drops_until_next_keyframe`, Task 4 `slow_viewer_does_not_block_fast_viewer`.
5. **Long session (2 h)**: GOP buffer and PTS must not grow or wrap. Test: Task 3 `feed_keeps_only_current_gop`, Task 2 `pts_wraps_at_33_bits`.

---

### Task 1: Protocol and chunk wire format

**Files:**
- Modify: `src/proto.rs`, `src/host.rs` (uses `info.size`), `src/client.rs` (uses `info.size`), `src/lib.rs`, `Cargo.toml`
- Create: `src/live/mod.rs`, `src/live/wire.rs`

**Interfaces:**
- Produces (`proto`):
  - `pub const ALPN: &[u8] = b"partywatch/4";`
  - `pub struct Info { pub name: String, pub kind: Kind }`, `pub enum Kind { File { size: u64 }, Live }`
  - `Open::Live` (new variant, viewer → host, bi stream; host writes chunks, viewer sends nothing)
  - `Ctl::Live(LiveStatus)`, `Ctl::Drops(u32)` (new variants)
  - `#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)] pub struct LiveStatus { pub width: u32, pub height: u32, pub fps: u32, pub hardware: bool, pub encoder: String, pub viewers: u32 }`
- Produces (`live::wire`):
  - `#[derive(Debug, Clone, PartialEq)] pub struct Chunk { pub pts: u64 /* 90 kHz */, pub key: bool, pub data: bytes::Bytes }`
  - `pub async fn write_chunk(s: &mut SendStream, c: &Chunk) -> Result<()>`
  - `pub async fn read_chunk(s: &mut RecvStream) -> Result<Option<Chunk>>` (`None` on clean end)
  - Framing: `u8 flags (bit0 = key) | u64-LE pts | u32-LE len | data`; `len > 8 MiB` → error.

- [ ] **Step 1: Add dependency `bytes` and module `live` (`pub mod live;` in `lib.rs`, `pub mod wire;` in `live/mod.rs`).**
- [ ] **Step 2: Write failing tests** in `src/live/wire.rs`:
  - `chunk_roundtrip`: over a loopback iroh connection (`proto::bind(false, None)`, like `proto::tests::fetch_piece_roundtrip`) write `Chunk { pts: 123_456, key: true, data: vec![0x47; 376] }` then `Chunk { pts: 789, key: false, data: vec![] }`, finish; reader gets both equal, then `None`.
  - `oversized_chunk_is_rejected`: hand-written header with `len = 8 * 1024 * 1024 + 1` → `read_chunk` returns `Err`.
  - In `proto.rs`: `info_kind_roundtrip`: postcard roundtrip of `Info { name: "x".into(), kind: Kind::File { size: 5 } }` and `Kind::Live`.
- [ ] **Step 3: Run** `cargo test wire info_kind` — expect compile failure.
- [ ] **Step 4: Implement** the types above. Change ALPN. Replace `info.size` uses in `host.rs`/`client.rs`: host builds `Kind::File { size }`; client matches `Kind::File { size }` and for `Kind::Live` bails with `anyhow!("Live-Modus noch nicht unterstützt")` (replaced in Task 4). Host `viewer()` answers `Open::Live` in file mode with an error like other unsupported opens.
- [ ] **Step 5: Run** `cargo test` and `cargo clippy --all-targets` — all green.
- [ ] **Step 6: Commit** `Add live protocol types and chunk framing`.

### Task 2: MPEG-TS muxer and ADTS header

**Files:**
- Create: `src/live/ts.rs`

**Interfaces:**
- Consumes: `live::wire::Chunk`
- Produces:
  - `pub struct TsMuxer` with `pub fn new() -> Self`
  - `pub fn video(&mut self, pts: u64, annexb: &[u8], key: bool) -> Chunk` — key chunks start with PAT+PMT; PES with PTS (and DTS = PTS, no B-frames); PCR (= PTS·300 base) in the adaptation field of the first packet of every video chunk; random_access_indicator set on key.
  - `pub fn audio(&mut self, pts: u64, adts_frame: &[u8]) -> Chunk` (`key: false`)
  - `pub fn adts_header(payload_len: usize) -> [u8; 7]` — AAC-LC, 48 kHz (index 3), 2 channels, no CRC.
  - Constants: PMT PID `0x1000`, video PID `0x100` (stream type `0x1B`), audio PID `0x101` (stream type `0x0F`), PCR PID = video PID, program number 1.
  - PTS is taken modulo 2^33.

- [ ] **Step 1: Write failing tests:**
  - `packets_are_188_bytes_with_sync`: every chunk from `video`/`audio` has `len % 188 == 0` and every packet starts with `0x47`.
  - `key_chunk_starts_with_pat_then_pmt`: PID of packet 0 = `0x0000`, packet 1 = `0x1000`; PAT maps program 1 → `0x1000`; PMT lists `0x1B@0x100` and `0x0F@0x101`; CRC32 (MPEG-2) of both sections valid.
  - `non_key_video_has_no_psi`: first packet PID `0x100`.
  - `continuity_counters_increment_per_pid`: across 20 video + 20 audio chunks, CC per PID goes 0..15 and wraps, independent per PID.
  - `pes_carries_pts`: decode PTS from the first video PES of `video(900_000, …)` → `900_000`.
  - `payload_survives_mux`: concatenating payloads of video-PID packets after the PES header gives back the input `annexb` (test with 1000 bytes so it spans several packets and needs stuffing).
  - `pts_wraps_at_33_bits`: `video((1 << 33) + 5, …)` encodes PTS 5.
  - `adts_header_fields`: `adts_header(100)` → `[0xFF, 0xF1, 0x4C, 0x80, 0x0D, 0x7F, 0xFC]` (frame length 107).
- [ ] **Step 2: Run** `cargo test ts::` — fail.
- [ ] **Step 3: Implement** in `src/live/ts.rs`. Stuffing via adaptation field in the last packet of a PES. CRC32/MPEG-2 as a small local function (poly `0x04C11DB7`, init `0xFFFFFFFF`, no reflection).
- [ ] **Step 4: Run** `cargo test ts::` — pass; clippy clean.
- [ ] **Step 5: Commit** `Add MPEG-TS muxer for live streams`.

### Task 3: Feed and per-viewer backlog

**Files:**
- Create: `src/live/feed.rs`

**Interfaces:**
- Consumes: `Chunk`
- Produces:
  - `pub struct Feed` (cheap `Clone`, `Arc` inside): `pub fn new() -> Self`; `pub fn publish(&self, c: Chunk)` (key chunk clears the stored GOP first; then stores and broadcasts); `pub fn subscribe(&self) -> (Vec<Chunk>, broadcast::Receiver<Chunk>)` (GOP snapshot and receiver taken under the same lock, so nothing is missed or doubled); `pub fn close(&self)` (receivers then see `Closed`). Broadcast capacity 1024.
  - `pub struct Backlog`: `pub fn new(limit: Duration) -> Self`; `pub fn push(&mut self, c: Chunk)`; `pub fn lagged(&mut self)` (counts a drop, clears, waits for key); `pub fn pop(&mut self) -> Option<Chunk>`; `pub fn span(&self) -> Duration` (last.pts − first.pts, 90 kHz → time); `pub fn drops(&self) -> u32`.
  - `push` rules: while waiting for a key, non-key chunks are discarded; when `span()` would exceed `limit` after pushing, clear everything, `drops += 1`, wait for key (if the pushed chunk itself is key, keep only it).
  - Backlog starts in "waiting for key" state.

- [ ] **Step 1: Write failing tests:**
  - `feed_keeps_only_current_gop`: publish key, 3 non-key, key, 2 non-key → `subscribe().0` has 3 chunks starting with the second key; after 10 000 more chunks with a key every 60, snapshot length ≤ 60.
  - `subscribe_misses_nothing`: subscribe after 2 chunks of a GOP, publish 2 more → snapshot (2) + received (2) = all 4 in order.
  - `backlog_waits_for_first_key`: push non-key then key then non-key → pops key, non-key.
  - `overflow_drops_until_next_keyframe`: limit 3 s; push key at pts 0 then non-keys every 3000 (1/30 s) up to pts 3.1 s without popping → `drops() == 1`, queue empty; further non-keys discarded; next key accepted and popped.
  - `lagged_counts_a_drop`: `lagged()` → `drops() == 1`, next non-key discarded.
- [ ] **Step 2: Run** `cargo test feed::` — fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — pass; clippy clean.
- [ ] **Step 5: Commit** `Add live feed with GOP buffer and viewer backlog`.

### Task 4: Live networking (host serve, viewer receive, client branch)

**Files:**
- Create: `src/live/host.rs`, `src/live/view.rs`
- Modify: `src/host.rs` (make `announce` `pub(crate)`; add `HostEvent` variants), `src/client.rs` (branch on `Kind::Live`; add `ClientEvent` variants; `Connected` gains `live`), `src/bin/partywatch-cli.rs` (log new events), `src/gui/mod.rs` (compile only: match new variants, `Connected { name, .. }`)

**Interfaces:**
- Consumes: `Feed`, `Backlog`, `wire::{read_chunk, write_chunk}`, `proto::{Open, Ctl, Info, Kind, LiveStatus}`
- Produces:
  - `HostEvent::Live(LiveStatus)` and `HostEvent::ViewerLive { id: String, backlog: Duration, drops: u32 }` (sent with the `Viewer` link event, every 250 ms). Live viewers also get `HostEvent::Viewer { id, link, progress: 0 }` and `ViewerLeft`.
  - `ClientEvent::Connected { name: String, live: bool }`, `ClientEvent::Live(LiveStatus)`, `ClientEvent::Buffer(f64)` (seconds), `ClientEvent::Drops(u32)`.
  - `pub struct LiveRoom` in `live/host.rs`: `pub fn open(ep: Endpoint, name: String, feed: Feed, status: watch::Receiver<LiveStatus>, events: UnboundedSender<HostEvent>) -> LiveRoom`; `pub async fn close(self)`. Accepts viewers; per viewer: `Open::Control { addr }` → write `Info { name, kind: Kind::Live }`, then `Ctl::Live(status)` on every change with `viewers` filled in by the room, and `Ctl::Drops(n)` whenever that viewer's count changes; `Open::Live` → subscribe to feed, feeder task fills a `Backlog::new(3 s)` (broadcast `Lagged` → `backlog.lagged()`), writer task pops and `write_chunk`s.
  - `pub async fn run_viewer(conn: Connection, ctl: RecvStream, info_name: String, mpv: &Launch, events: UnboundedSender<ClientEvent>, stop: impl Future<Output = ()>) -> Result<()>` in `live/view.rs`, called from `client::run` when `info.kind == Kind::Live` (after `Connected { live: true }`). Opens `Open::Live`, republishes chunks into a local `Feed`, serves it at `http://127.0.0.1:{port}/live` (axum, body = GOP snapshot then broadcast, no `Content-Length`, `Content-Type: video/mp2t`), spawns mpv, polls mpv every 500 ms.
  - `pub async fn receive(conn: &Connection, feed: Feed) -> Result<()>` in `live/view.rs` (opens `Open::Live`, reads chunks into `feed` until end) — split out so tests run without mpv.
  - mpv live args (starting values, tune by hand later): `url`, `--force-media-title={name}`, `--hwdec=auto-safe`, `--force-window=yes`, `--demuxer-lavf-format=mpegts`, `--cache=yes`, `--cache-secs=2`, `--keep-open=no`. No `--pause`.
  - Viewer loop: `Ctl::Live` → `ClientEvent::Live`; `Ctl::Drops` → `ClientEvent::Drops`; mpv `demuxer-cache-duration` → `ClientEvent::Buffer`; mpv `pause` going `true → false` → `["loadfile", url, "replace"]`; control stream end → `ClientEvent::HostEnded`. No position sync, no `Request::Pause`.

- [ ] **Step 1: Write failing tests** in `src/live/host.rs` (loopback endpoints with `proto::bind(false, None)`; viewer side uses `Open::Control` + `receive`):
  - `late_viewer_starts_at_keyframe`: publish key (data = a real `TsMuxer::video(..., key=true)` chunk), 5 non-key; then viewer joins and receives → first chunk is key, `data[0] == 0x47` and PID of packet 0 is `0x0000`; then the 5 non-key in order; then live chunks published after join.
  - `control_stream_sends_info_and_status`: viewer reads `Info { kind: Kind::Live, .. }`, then `Ctl::Live` with `viewers == 1`; host changes status → viewer reads the new one.
  - `slow_viewer_does_not_block_fast_viewer`: two viewers; one never reads its live stream; publish 10 s of chunks (key every 60, pts step 3000, 20 KB each) → fast viewer receives all of them; host sends `HostEvent::ViewerLive` for the slow one with `drops >= 1`; slow viewer's control stream carries `Ctl::Drops(n)` with `n >= 1`.
  - `room_close_ends_viewers`: `close()` → viewer's control stream ends (read error/None).
- [ ] **Step 2: Run** `cargo test live::host` — fail.
- [ ] **Step 3: Implement** `LiveRoom`, `receive`, `run_viewer`, the client branch and the new events; update CLI logging (`live` stream status, drops) and make the GUI compile (handling comes in Task 9).
- [ ] **Step 4: Run** `cargo test` — all green (file-mode tests unchanged); clippy clean.
- [ ] **Step 5: Commit** `Serve and receive live streams over iroh`.

### Task 5: Window list and capture (Windows)

**Files:**
- Modify: `Cargo.toml` (`[target.'cfg(windows)'.dependencies] windows = { version = "<current>", features = [...] }` — features as needed for `Graphics_Capture`, `Graphics_DirectX_Direct3D11`, `Foundation_Metadata`, `Win32_Graphics_Direct3D`, `Win32_Graphics_Direct3D11`, `Win32_Graphics_Dxgi`, `Win32_Graphics_Dxgi_Common`, `Win32_System_WinRT_Graphics_Capture`, `Win32_System_WinRT_Direct3D11`, `Win32_UI_WindowsAndMessaging`, `Win32_System_Threading`, `Win32_System_Performance`)
- Create: `src/live/fit.rs` (pure), `src/live/window.rs`, `src/live/capture.rs`

**Interfaces:**
- Produces (`live::fit`, pure):
  - `pub fn output_size(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32)` — scale down to fit, keep aspect, round down to even, never upscale, minimum 2×2.
  - `pub fn fit(src_w: u32, src_h: u32, out_w: u32, out_h: u32) -> Option<Rect>` with `pub struct Rect { pub x: u32, pub y: u32, pub w: u32, pub h: u32 }` — letterboxed target rect, centered; `None` if source is 0 in any dimension.
- Produces (`live::window`):
  - `#[derive(Debug, Clone, PartialEq)] pub struct WindowEntry { pub hwnd: isize, pub title: String, pub process: String, pub pid: u32 }`
  - `pub fn list() -> Vec<WindowEntry>` (visible, non-cloaked top-level windows with title; sorted by title)
  - `pub fn offered(process: &str, pid: u32, own_pids: &[u32]) -> bool` (pure): false for `explorer.exe` (case-insensitive), `mpv.exe`, own PIDs.
  - `pub fn supported() -> Result<(), String>` — `Err("Fenster teilen braucht Windows 10 Version 2004 oder neuer.")` when the check fails. Non-Windows: `Err("Fenster teilen gibt es nur unter Windows.")`, `list()` empty.
  - `ApplicationFrameHost.exe`: use PID/exe of the `Windows.UI.Core.CoreWindow` child; none → not offered.
- Produces (`live::capture`, Windows):
  - `pub struct Capture` — `pub fn start(device: &ID3D11Device, hwnd: isize, out_w: u32, out_h: u32) -> Result<Capture>`; `pub fn next_frame(&mut self) -> Result<Option<VideoFrame>>` blocks until the next 30 fps tick (QPC clock) and returns the latest captured content converted to NV12 at `out_w×out_h` (letterboxed via `fit`, black bars), or the previous frame again if nothing new arrived; `Ok(None)` once the window is closed (`GraphicsCaptureItem::Closed`).
  - `pub struct VideoFrame { pub texture: ID3D11Texture2D /* NV12 */, pub qpc: i64 /* 100 ns */ }`
  - `pub fn create_device() -> Result<ID3D11Device>` (BGRA + video support, multithread protected).
  - Session settings: `IsCursorCaptureEnabled(false)`; `IsBorderRequired(false)` only if the property is present (`ApiInformation::IsPropertyPresent`), errors there are ignored.
  - BGRA → NV12 and scaling with `ID3D11VideoProcessor`.

- [ ] **Step 1: Write failing tests** (pure, run everywhere):
  - `output_size_caps_and_keeps_aspect`: `(2560,1440,1920,1080)→(1920,1080)`; `(1000,1000,1920,1080)→(1000,1000)`; `(3001,1001,1920,1080)→(1920,640)`; `(1279,719,1280,720)→(1278,718)`.
  - `fit_letterboxes_into_fixed_output`: `fit(800,600,1920,1080)` → `Rect{x:240,y:0,w:1440,h:1080}`; `fit(1920,540,1920,1080)` → `Rect{x:0,y:270,w:1920,h:540}`.
  - `fit_rejects_empty_source`: `fit(0,600,1920,1080) == None`, `fit(800,0,…) == None`.
  - `offered_filters_shell_and_self`: `offered("Explorer.EXE",1,&[])==false`, `offered("mpv.exe",2,&[])==false`, `offered("chrome.exe",3,&[3])==false`, `offered("firefox.exe",4,&[3])==true`.
- [ ] **Step 2: Run** `cargo test fit:: window::` — fail.
- [ ] **Step 3: Implement** `fit.rs`, `window.rs`.
- [ ] **Step 4: Run** — pass.
- [ ] **Step 5: Write ignored hardware test** `capture_delivers_30fps` in `capture.rs`: pick the first `list()` entry, capture into memory for 2 s at its `output_size`, assert 55–65 frames, NV12 texture of the requested size, `qpc` strictly increasing.
- [ ] **Step 6: Implement** `Capture`, `create_device`.
- [ ] **Step 7: Run** `cargo test -- --ignored capture_delivers_30fps` on Windows — pass. `cargo clippy --all-targets` clean.
- [ ] **Step 8: Commit** `Capture a window as NV12 frames at 30 fps`.

### Task 6: Process audio capture (Windows)

**Files:**
- Modify: `Cargo.toml` (add features `Win32_Media_Audio`, `Win32_System_Com`, `Win32_System_Com_StructuredStorage`, `Win32_System_Variant` as needed)
- Create: `src/live/audio.rs`

**Interfaces:**
- Produces:
  - `pub struct AudioCapture` — `pub fn start(pid: u32) -> Result<AudioCapture>` (`ActivateAudioInterfaceAsync` on `VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK` with `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`, `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`; format PCM 16-bit, 48 000 Hz, 2 ch; event-driven); `pub fn read(&mut self) -> Result<AudioBlock>` waits up to 20 ms and returns everything up to "now".
  - `pub struct AudioBlock { pub qpc: i64 /* start, 100 ns */, pub samples: Vec<i16> /* interleaved stereo */ }` — continuous: each block starts where the previous ended.
  - `pub fn gap_frames(expected_qpc: i64, now_qpc: i64) -> u32` (pure): number of 48 kHz frames between the two times, 0 if `now <= expected`. Used to insert silence when the device delivered nothing (silent flag or no packets).

- [ ] **Step 1: Write failing tests:**
  - `gap_fills_silence_up_to_now`: `gap_frames(0, 10_000_000) == 48_000`; `gap_frames(0, 208_333) == 999` (rounded down); `gap_frames(5, 5) == 0`; `gap_frames(10, 5) == 0`.
- [ ] **Step 2: Run** — fail. **Step 3: Implement** `gap_frames`. **Step 4: Run** — pass.
- [ ] **Step 5: Write ignored hardware test** `own_process_capture_is_continuous`: `AudioCapture::start(std::process::id())` (silent process), read for 1 s → total frames within 48 000 ± 2 400, all samples 0, block `qpc` continuous (next.qpc == prev.qpc + frames·10⁷/48 000 ± 1).
- [ ] **Step 6: Implement** `AudioCapture`: packets with `AUDCLNT_BUFFERFLAGS_SILENT` → zeros; when no packet arrived up to now, append `gap_frames` of zeros; timestamps from `GetBuffer`'s QPC position for the first packet, then counted by samples (re-anchor only if the device timestamp drifts more than 50 ms from the counted position, inserting silence or dropping samples).
- [ ] **Step 7: Run** `cargo test -- --ignored own_process_capture_is_continuous` — pass; clippy clean.
- [ ] **Step 8: Commit** `Capture the audio of one process tree`.

### Task 7: Media Foundation encoders (Windows)

**Files:**
- Modify: `Cargo.toml` (add `Win32_Media_MediaFoundation`)
- Create: `src/live/encode.rs`

**Interfaces:**
- Consumes: `capture::{VideoFrame, create_device}`
- Produces:
  - `pub struct VideoEncoder` — `pub fn hardware(device: &ID3D11Device, w: u32, h: u32) -> Result<VideoEncoder>` (`MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER, NV12 → H264)`, first that accepts the DXGI device manager; async MFT event model); `pub fn software(w: u32, h: u32) -> Result<VideoEncoder>` (Microsoft H.264 encoder MFT, frames copied from GPU via a staging texture). Settings from Global Constraints: CBR (`eAVEncCommonRateControlMode_CBR`), `CODECAPI_AVLowLatencyMode`, `CODECAPI_AVEncMPVDefaultBPictureCount = 0`, `CODECAPI_AVEncMPVGOPSize = 60`, profile Main or High.
  - `pub fn encode(&mut self, frame: &VideoFrame, pts: u64) -> Result<Vec<EncodedVideo>>`; `pub fn force_keyframe(&mut self)` (`CODECAPI_AVEncVideoForceKeyFrame`); `pub fn name(&self) -> &str` (MFT friendly name); `pub fn is_hardware(&self) -> bool`.
  - `pub struct EncodedVideo { pub pts: u64, pub key: bool, pub annexb: Vec<u8> }` — each keyframe has SPS+PPS in front (prepend from `MF_MT_MPEG_SEQUENCE_HEADER` if the MFT does not emit them inline).
  - `pub struct AudioEncoder` — `pub fn new() -> Result<AudioEncoder>` (Microsoft AAC encoder, 48 kHz, 2 ch, 16-bit in, 20 000 bytes/s, payload type 0); `pub fn encode(&mut self, block: &AudioBlock, pts: u64) -> Result<Vec<EncodedAudio>>`.
  - `pub struct EncodedAudio { pub pts: u64, pub adts: Vec<u8> }` — raw AAC frame with `ts::adts_header` in front; pts advances 1024 samples per frame (1920 ticks at 90 kHz).
  - `pub fn force_software() -> bool` — `PARTYWATCH_SOFTWARE_ENCODER=1`.
  - Media Foundation is started once (`MFStartup`) per encoder thread; COM MTA.

- [ ] **Step 1: Write ignored hardware tests** (synthetic input only):
  - `software_h264_encodes_synthetic_frames`: 90 NV12 frames 1280×720 (moving gradient written into a texture), pts step 3000 → output non-empty; first output `key == true` and starts with `00 00 00 01` and contains NAL types 7, 8, 5; a later output with `key == true` appears within frames 60–61 (GOP 60); no output pts decreases.
  - `hardware_h264_encodes_or_is_absent`: `VideoEncoder::hardware(...)` → either `Err` (no hardware MFT; test passes and prints why) or same checks as above at 1920×1080.
  - `aac_encodes_sine`: 1 s 440 Hz sine → ~47 frames, each starts with `0xFF 0xF1`, frame length in header == `adts.len()`, pts step 1920.
- [ ] **Step 2: Run** `cargo test -- --ignored encode` — fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — pass on the dev machine (hardware test either passes or reports absent). Clippy clean.
- [ ] **Step 5: Commit** `Encode H.264 and AAC with Media Foundation`.

### Task 8: Live source pipeline and host entry point

**Files:**
- Create: `src/live/source.rs`
- Modify: `src/live/host.rs` (add `run`), `src/live/mod.rs`
- Create: `examples/live_probe.rs`

**Interfaces:**
- Consumes: Tasks 2, 3, 5, 6, 7; `host::announce`; `LiveRoom`
- Produces:
  - `pub struct Source` — `pub fn start(window: &WindowEntry, feed: Feed, status: watch::Sender<LiveStatus>) -> Result<Source>`; runs video and audio on their own OS threads (blocking Windows APIs), common clock `t0` = QPC at start; `pts = (qpc − t0) · 9 / 1000` (100 ns → 90 kHz); muxes with one `TsMuxer` behind a mutex and publishes to `feed`. `pub fn ended(&self) -> impl Future<Output = Result<()>>` — `Ok` when the window closed, `Err` on fatal errors.
  - Encoder choice: hardware unless `force_software()`; on hardware failure at start or during the run: log, rebuild capture output at `output_size(…, 1280, 720)` and `VideoEncoder::software`, force keyframe, update `status` (`hardware: false`, new size). Software failure is fatal.
  - `status` filled with width/height/30/hardware/encoder name; `viewers` is overwritten by `LiveRoom`.
  - `pub async fn run(window: WindowEntry, relay: bool, events: UnboundedSender<HostEvent>, stop: impl Future<Output = ()>) -> Result<()>` in `live/host.rs`: `supported()?`, bind endpoint with a fresh `RoomCode`, `announce`, start `Source`, open `LiveRoom` with name = window title, forward status changes as `HostEvent::Live`, wait for `stop` or `ended()`. Window closed → close room, then `bail!("Das geteilte Fenster wurde geschlossen.")`. Always `room.close()` and `ep.close()` before returning.
  - `examples/live_probe.rs`: `cargo run --example live_probe -- <title substring> <seconds> <out.ts>`; prints the window list if no match, otherwise writes the feed to the file and prints the encoder, size, chunk count, keyframe count.

- [ ] **Step 1: Write ignored hardware test** `source_produces_playable_ts` in `source.rs`: start on the first `list()` entry for 3 s, collect all chunks from a subscriber → first chunk is key with PAT/PMT; video keyframes about every 60 video chunks; both PID `0x100` and `0x101` present; per PID, PES PTS never decreases; audio and video PTS at the end within 200 ms of each other.
- [ ] **Step 2: Run** `cargo test -- --ignored source_produces_playable_ts` — fail.
- [ ] **Step 3: Implement** `Source`, `run`, `live_probe`.
- [ ] **Step 4: Run** the ignored test — pass. `cargo run --example live_probe -- "<some window>" 5 %TEMP%\probe.ts` writes a file and prints stats. Do not open it in mpv yourself; ask the user whether they want to check it.
- [ ] **Step 5: Commit** `Run the live source and host a live room`.

### Task 9: GUI

**Files:**
- Modify: `src/gui/mod.rs`, `src/gui/stats.rs`, possibly `src/gui/widgets.rs`

**Interfaces:**
- Consumes: `live::window::{list, supported, WindowEntry}`, `live::host::run`, `HostEvent::{Live, ViewerLive}`, `ClientEvent::{Connected{live}, Live, Buffer, Drops}`
- Produces:
  - `pub fn encoder_label(s: &LiveStatus) -> String` in `stats.rs`: software → `Software`; hardware with name containing `NVIDIA` → `Hardware (NVENC)`, `AMD` → `Hardware (AMF)`, `Intel` → `Hardware (QSV)`, else `Hardware`.
  - `pub fn format_secs(s: f64) -> String` in `stats.rs`: one decimal with comma, `1.4 → "1,4 s"`.
  - `View::Pick { windows: Vec<WindowEntry> }`; `View::Hosting` gains `live: Option<LiveStatus>` and `is_live: bool`; `ViewerRow` gains `live: Option<(Duration, u32)>`; `View::Joined` gains `live: bool`, `status: Option<LiveStatus>`, `buffer: Option<f64>`, `drops: u32`.
- UI (follow spec "Verbindungsanzeige" sketches and existing theme/widgets):
  - Start view: second card "Fenster teilen" with subtitle `Browser oder andere Anwendung live zeigen – mit ihrem Ton.` and button `Fenster auswählen…`; disabled with the `supported()` message as subtitle when unsupported.
  - Pick view: list rows `title` + muted `process`; buttons `Aktualisieren`, `Abbrechen`; click a row starts `live::host::run`.
  - Host view (live): section `Du teilst` shows the window title; line `{w}×{h} · {fps} fps · {encoder_label}`; viewer rows show link, `↑ rate`, `Rückstand {format_secs}` and, if drops > 0, warn color `⚠ {n} Aussetzer`; footer hint `↑ = was du an diesen Zuschauer sendest.`; toggle "Zuschauer dürfen pausieren" hidden.
  - Viewer view (live): section label `Live` instead of `Film`; card instead of "Vorgeladen": `Host  {link}  ↓ {rate}`, `Puffer {format_secs}  Aussetzer {n}`, `{viewers} Zuschauer`; card turns warn color with `Verbindung zu langsam` once `drops > 0`.
  - Window height per view adjusted in `wanted_height`.

- [ ] **Step 1: Write failing tests** in `stats.rs`: `encoder_labels` (the four cases plus software); `secs_format` (`1.4 → "1,4 s"`, `0.0 → "0,0 s"`, `12.36 → "12,4 s"`).
- [ ] **Step 2: Run** — fail. **Step 3: Implement** helpers. **Step 4: Run** — pass.
- [ ] **Step 5: Implement** views and event handling.
- [ ] **Step 6: Run** `cargo test`, `cargo clippy --all-targets`, `cargo build --release` — green. Start the GUI (`cargo run --release`) and check start view and pick view only (list shows windows, explorer missing). Do not start a share with mpv without asking the user.
- [ ] **Step 7: Commit** `Add window sharing to the GUI`.

### Task 10: Docs and end-to-end check with the user

**Files:**
- Modify: `README.md`

- [ ] **Step 1: Update README**: new section "Fenster teilen (Live)": what it does, Windows 10 2004+, only the app's audio (all browser tabs), no DRM content, viewers cannot pause or seek, expected delay 3–5 s, `PARTYWATCH_SOFTWARE_ENCODER=1`.
- [ ] **Step 2: Commit** `Document live window sharing`.
- [ ] **Step 3: Ask the user** to run an end-to-end test (host shares a browser window, one or two viewers join): picture, sound only from the browser, A/V sync, delay, connection display, window resize/minimize/close, viewer pause and resume. Tune mpv live args and backlog from the findings in a follow-up commit.

## Spec coverage notes

- Teilen beenden / window closed / host gone → Task 4 (`room_close_ends_viewers`), Task 8 (`run`).
- CLI can join live rooms → Task 4 (client branch is shared; CLI logs new events). Host live in CLI → non-goal.
- Software fallback, encoder shown → Tasks 7, 8, 9.
- Store apps, explorer filter → Task 5.
