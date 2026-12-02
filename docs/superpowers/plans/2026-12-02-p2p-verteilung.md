# P2P-Verteilung Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Viewers pre-download the whole film in 1 MiB pieces and fetch pieces from each other over direct paths, so the host sends each piece about once.

**Architecture:** New protocol `partywatch/2`. Every connection (host↔viewer, viewer↔viewer) carries `Have` streams (bitmaps) and `Piece` request streams. The host decides with a ledger whether to serve a prefetch request or answer `Elsewhere`. Each viewer runs one swarm actor task that owns the peer list and a pure planner function, and stores pieces in a sparse temp file that mpv reads through the existing local HTTP server.

**Tech Stack:** Rust 2024, tokio, iroh 1.5 (QUIC streams), postcard, axum, eframe; new: `windows-sys` for the sparse-file ioctl.

**Spec:** `docs/superpowers/specs/2026-12-02-p2p-verteilung-design.md`

## Global Constraints

- ALPN `partywatch/2`; frames stay u32-LE length + postcard, max 64 KiB.
- Piece size 1 MiB (`1 << 20`), last piece shorter.
- Viewer↔viewer piece transfer only over direct paths (`proto::link(&conn).relay == false`). Relayed peer connections stay open for `Have` but are never chosen as piece source. Peers still answer every incoming `Piece` request.
- Only the viewer with the smaller `EndpointId` dials a viewer pair. Incoming viewer connections are accepted only from ids in the latest `Peers` list.
- Temp file under `%TEMP%\partywatch\`, random name, deleted at session end. Creation failure → `Nicht genug Speicherplatz für den Film: {gb:.1} GB nötig` (or the OS error if not a space problem).
- Starting values (constants): urgent window 16 pieces; max 4 open requests per source; urgent fallback to host after 3 s; host prefetch sends max 2 at once; peer prefetch sends max 4 at once; host `Elsewhere` retry after 10 s.
- UI copy: client `Vorgeladen: {p} % · {n} Mit-Zuschauer`; host viewer row gets ` · {p} %`.
- User-facing strings German, code/comments English. No AI attribution in commits.
- `cargo clippy --all-targets` stays warning-free; `cargo test` green after each task.

## Plan Decisions (not in spec)

- `Info` stays `{ name, size }`; piece size is a protocol constant (ALPN carries the version). Spec listed `piece_size` in `Info`; dropping it avoids threading a variable size everywhere.
- `Open::Piece` carries `need: Need` instead of `urgent: bool`, with a third value `PrefetchNoDirectPeer`. Reason: a viewer whose only holder of a piece is a relayed peer would otherwise get `Elsewhere` forever and never prefetch. The host serves `PrefetchNoDirectPeer` without the `Elsewhere` check (still within the 2-slot limit).
- Host ledger counts a piece as "taken" from the moment the host starts sending it until that viewer either reports `Have` or the send fails. This closes the gap between "sent" and "Have arrived".
- Planner tie-break uses a per-client random salt (from `SecretKey::generate()`), no `rand` dependency.
- On Windows, `Cache::create` first tries to delete every file in `%TEMP%\partywatch\` (files open by a running instance cannot be deleted, so only crash leftovers go).

## Review Focus

1. **mpv reads near the end of a large file right after join** (MKV cues): must not stall on NTFS zero-fill. Test: Task 3 `write_last_piece_of_large_file_is_fast`.
2. **A viewer leaves while others still need pieces only it had**: host ledger must forget it so prefetch from host resumes. Test: Task 4 `leaving_viewer_frees_its_pieces`.
3. **Host seeks while prefetch saturates links**: urgent pieces must not wait behind prefetch. Test: Task 5 `urgent_blocks_prefetch` and `urgent_goes_to_host_when_no_direct_peer`.
4. **A peer answers `Missing` or drops mid-piece**: piece goes back to the pool, no hang. Test: Task 7 `swarm_survives_peer_leaving`.
5. **Duplicate arrival** (urgent fallback to host while peer still sends): second copy ignored, no corruption. Test: Task 3 `second_write_is_ignored`.

---

### Task 1: Piece math and bitmap

**Files:**
- Create: `src/piece.rs`
- Modify: `src/lib.rs` (add `pub mod piece;`)

**Interfaces:**
- Produces:
  - `pub const PIECE_SIZE: u64 = 1 << 20;`
  - `pub fn piece_count(size: u64) -> u32`
  - `pub fn piece_span(size: u64, index: u32) -> (u64, u64)` — `(offset, len)`
  - `pub fn piece_at(offset: u64) -> u32`
  - `#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)] pub struct Bitmap { len: u32, bits: Vec<u8> }`
  - `Bitmap::empty(len: u32)`, `Bitmap::full(len: u32)`, `has(&self, i: u32) -> bool`, `set(&mut self, i: u32)`, `count(&self) -> u32`, `len(&self) -> u32`, `is_complete(&self) -> bool`, `percent(&self) -> u8` (floor; 100 only when complete; empty file → 100)

- [ ] **Step 1: Write failing tests** in `src/piece.rs`:

```rust
#[test]
fn math() {
    assert_eq!(piece_count(0), 0);
    assert_eq!(piece_count(1), 1);
    assert_eq!(piece_count(PIECE_SIZE), 1);
    assert_eq!(piece_count(PIECE_SIZE + 1), 2);
    assert_eq!(piece_span(PIECE_SIZE + 10, 1), (PIECE_SIZE, 10));
    assert_eq!(piece_span(3 * PIECE_SIZE, 2), (2 * PIECE_SIZE, PIECE_SIZE));
    assert_eq!(piece_at(PIECE_SIZE - 1), 0);
    assert_eq!(piece_at(PIECE_SIZE), 1);
}

#[test]
fn bitmap() {
    let mut b = Bitmap::empty(10);
    assert!(!b.has(9));
    b.set(9);
    b.set(9);
    assert!(b.has(9));
    assert_eq!(b.count(), 1);
    assert_eq!(b.percent(), 10);
    assert!(Bitmap::full(10).is_complete());
    assert_eq!(Bitmap::full(10).count(), 10);
    assert_eq!(Bitmap::empty(0).percent(), 100);
    let wire = postcard::to_allocvec(&b).unwrap();
    assert_eq!(postcard::from_bytes::<Bitmap>(&wire).unwrap(), b);
}
```

- [ ] **Step 2:** `cargo test piece::` → FAIL (module missing).
- [ ] **Step 3:** Implement. `Bitmap::full` must not set bits beyond `len` (so `count` is exact).
- [ ] **Step 4:** `cargo test piece::` → PASS.
- [ ] **Step 5:** Commit `Add piece math and bitmap`.

---

### Task 2: Protocol v2 messages

**Files:**
- Modify: `src/proto.rs`

**Interfaces:**
- Consumes: `piece::{Bitmap, PIECE_SIZE}`
- Produces (replace old `Open`):

```rust
pub const ALPN: &[u8] = b"partywatch/2";

pub enum Open {
    /// Viewer → host only. `addr` lets the host pass the viewer on to others.
    Control { addr: EndpointAddr },
    /// Sender's possession: one `Have::All`, then `Have::One` per new piece.
    Have,
    Piece { index: u32, need: Need },
}
pub enum Need { Playback, Prefetch, PrefetchNoDirectPeer }   // Copy, PartialEq
pub enum Ctl { State(State), Peers(Vec<EndpointAddr>) }       // host → viewer after Info
pub enum Have { All(Bitmap), One(u32) }
pub enum PieceStatus { Ok, Missing, Elsewhere }               // Copy, PartialEq
```
All derive `Debug, Serialize, Deserialize`.
  - `pub async fn fetch_piece(conn: &Connection, index: u32, need: Need, len: u64) -> Result<Result<Vec<u8>, PieceStatus>>` — opens bi, writes `Open::Piece`, finishes send, reads `PieceStatus`; on `Ok` reads to end with limit `len` and fails (`bail!`) if the byte count differs from `len`.
  - `pub async fn send_piece(send: &mut SendStream, status: PieceStatus, bytes: &[u8]) -> Result<()>` — writes status, then bytes if `Ok`, then `finish`.

- [ ] **Step 1: Write failing test** `fetch_piece_roundtrip` (tokio test, in `proto.rs`): bind two endpoints with `bind(false, None)`, server task accepts one connection, reads `Open`, answers `send_piece(Ok, &[7; 100])` for index 0 and `Elsewhere` for index 1. Assert `fetch_piece(.., 0, Need::Prefetch, 100)` → `Ok(Ok(vec![7;100]))`, index 1 → `Ok(Err(PieceStatus::Elsewhere))`, and index 0 with `len = 99` → `Err`. Connect with `ep.connect(server.addr(), ALPN)`.
- [ ] **Step 2:** `cargo test proto::` → FAIL.
- [ ] **Step 3:** Implement. Keep `Open::Read { offset, len }` as a fourth variant until Task 8 removes it, so host and client keep working between tasks. Host `control` sends `Ctl::State` instead of bare `State`; client reads `Ctl` and ignores `Peers` for now; client sends `Open::Control { addr: ep.addr() }`.
- [ ] **Step 4:** `cargo test` → PASS, `cargo clippy --all-targets` clean.
- [ ] **Step 5:** Commit `Add protocol v2 messages`.

---

### Task 3: Piece cache (sparse temp file)

**Files:**
- Create: `src/cache.rs`
- Modify: `src/lib.rs`, `Cargo.toml` (`[target.'cfg(windows)'.dependencies] windows-sys = { version = "0.61", features = ["Win32_Foundation", "Win32_System_IO", "Win32_System_Ioctl"] }`)

**Interfaces:**
- Consumes: `piece::*`
- Produces:
  - `pub struct Cache` (use as `Arc<Cache>`), deletes its file on `Drop`.
  - `pub fn create(size: u64) -> Result<Arc<Cache>>` — dir `std::env::temp_dir().join("partywatch")`, random hex name `.part`, `set_len(size)`, mark sparse on Windows via `DeviceIoControl(FSCTL_SET_SPARSE)` before `set_len`. Error text from Global Constraints when the OS reports disk full (`ErrorKind::StorageFull`) else context `Temp-Datei konnte nicht angelegt werden`.
  - `pub fn create_in(dir: &Path, size: u64) -> Result<Arc<Cache>>` (used by `create` and tests)
  - `pub fn size(&self) -> u64`
  - `pub fn bitmap(&self) -> Bitmap` (snapshot)
  - `pub fn has(&self, i: u32) -> bool`
  - `pub fn write_piece(&self, i: u32, bytes: &[u8]) -> Result<bool>` — `false` and no write if already present; marks present only after the write succeeded; wakes waiters.
  - `pub fn read_piece(&self, i: u32) -> Result<Vec<u8>>`
  - `pub async fn wait_piece(&self, i: u32)` — `tokio::sync::Notify`; create the `notified()` future and `enable()` it before checking `has`.
  - `pub async fn wait_complete(&self)`
  - File I/O: one `std::fs::File` behind a `Mutex`, positional `seek_write`/`seek_read` (`FileExt`); pieces are ≤ 1 MiB so blocking briefly in async context is acceptable.

- [ ] **Step 1: Write failing tests** (tempdir via `std::env::temp_dir().join(<unique>)`):
  - `write_read_and_wait`: size `2*PIECE_SIZE+5`; spawn `wait_piece(2)`; `write_piece(2, &[1;5])` → `true`; waiter finishes; `read_piece(2) == vec![1;5]`; `bitmap().count() == 1`.
  - `second_write_is_ignored`: write piece 0 with `[1;..]`, then with `[2;..]` → returns `false`, `read_piece(0)` still all 1.
  - `drop_deletes_file`: path exists before drop, gone after.
  - `write_last_piece_of_large_file_is_fast` (`#[cfg(windows)]`): size 8 GiB, write last piece, assert elapsed < 2 s.
- [ ] **Step 2:** `cargo test cache::` → FAIL.
- [ ] **Step 3:** Implement, including the Windows leftover sweep from Plan Decisions in `create`.
- [ ] **Step 4:** `cargo test cache::` → PASS.
- [ ] **Step 5:** Commit `Add sparse piece cache`.

---

### Task 4: Host ledger

**Files:**
- Create: `src/ledger.rs`, `src/lib.rs`

**Interfaces:**
- Consumes: `piece::Bitmap`, `proto::Need`, `iroh::EndpointId`
- Produces: `pub struct Ledger` (pure, no I/O; host wraps it in `Mutex`)
  - `pub fn new(pieces: u32) -> Self`
  - `pub fn join(&mut self, viewer: EndpointId)`
  - `pub fn leave(&mut self, viewer: EndpointId)`
  - `pub fn have_all(&mut self, viewer: EndpointId, map: Bitmap)` / `pub fn have(&mut self, viewer: EndpointId, i: u32)` — sets has, clears that viewer's in-flight mark
  - `pub fn claim(&mut self, viewer: EndpointId, i: u32, need: Need) -> bool` — `Prefetch`: `false` if any *other* viewer has or is being sent `i`; otherwise marks `i` in flight for `viewer` and returns `true`. `Playback`/`PrefetchNoDirectPeer`: always mark and `true`.
  - `pub fn failed(&mut self, viewer: EndpointId, i: u32)` — clears in-flight mark
  - `pub fn percent(&self, viewer: EndpointId) -> u8`

- [ ] **Step 1: Write failing tests** (ids from `SecretKey::generate().public()`):
  - `prefetch_goes_out_once`: a, b joined; `claim(a,5,Prefetch)` true; `claim(b,5,Prefetch)` false; `claim(b,5,Playback)` true; `claim(b,5,PrefetchNoDirectPeer)` true.
  - `failed_send_frees_piece`: `claim(a,5,Prefetch)`; `failed(a,5)`; `claim(b,5,Prefetch)` true.
  - `have_keeps_piece_taken`: `claim(a,5,..)`; `have(a,5)`; `claim(b,5,Prefetch)` false.
  - `leaving_viewer_frees_its_pieces`: a has 5 (`have_all`); `leave(a)`; `claim(b,5,Prefetch)` true.
  - `percent_per_viewer`: 4 pieces, `have(a,0)` → `percent(a) == 25`.
- [ ] **Step 2:** `cargo test ledger::` → FAIL.
- [ ] **Step 3:** Implement (per viewer: `has: Bitmap`, `sending: HashSet<u32>`).
- [ ] **Step 4:** `cargo test ledger::` → PASS.
- [ ] **Step 5:** Commit `Add host piece ledger`.

---

### Task 5: Planner

**Files:**
- Create: `src/planner.rs`, `src/lib.rs`

**Interfaces:**
- Consumes: `piece::Bitmap`, `proto::Need`
- Produces:

```rust
pub const URGENT_WINDOW: u32 = 16;
pub const MAX_PER_SOURCE: usize = 4;

pub enum Src { Host, Peer(usize) }              // Copy, PartialEq, Debug; usize = index into `peers`
pub struct PeerView<'a> { pub has: &'a Bitmap, pub direct: bool, pub open: usize }
pub struct View<'a> {
    pub mine: &'a Bitmap,
    pub in_flight: &'a HashSet<u32>,           // pieces with an open request anywhere
    pub host_refused: &'a HashSet<u32>,        // got Elsewhere, retry later
    pub play: u32,                             // piece mpv reads now
    pub host_open: usize,
    pub peers: &'a [PeerView<'a>],
    pub salt: u64,
}
pub struct Request { pub index: u32, pub src: Src, pub need: Need }
pub fn next(v: &View) -> Option<Request>
```

Rules for `next`, in order:
1. Urgent = pieces `play .. play+URGENT_WINDOW` (clamped to `mine.len()`) not in `mine`. First such piece not in `in_flight`: source = direct peer with the piece and `open < MAX_PER_SOURCE`, least `open` (ties: lowest index); else `Host` if `host_open < MAX_PER_SOURCE`; else `None`. `need = Playback`.
2. If any urgent piece is missing (in flight or not), return `None` — no prefetch while playback waits.
3. Prefetch: candidates = missing, not in flight. Order by owner count among **direct** peers ascending (rarest first), tie by `(index as u64 ^ salt).wrapping_mul(0x9E3779B97F4A7C15)`. First candidate with a usable source wins:
   - direct peer with piece and free slot (least `open`) → `Need::Prefetch`
   - else, if no direct peer has it, not in `host_refused`, and `host_open < MAX_PER_SOURCE` → `Host`, `need = PrefetchNoDirectPeer` if a relayed peer has it, else `Prefetch`.

The actor calls `next` repeatedly until `None`, adding each result to `in_flight` and the source's `open`.

- [ ] **Step 1: Write failing tests:**
  - `urgent_goes_to_direct_peer`: 40 pieces, none mine, `play = 0`, peer0 direct has all → `Request{index:0, src:Peer(0), need:Playback}`.
  - `urgent_goes_to_host_when_no_direct_peer`: peer0 relayed has all → `src: Host, need: Playback`.
  - `urgent_blocks_prefetch`: mine = all except piece 3; 3 in flight → `None`.
  - `prefetch_rarest_first`: mine = pieces 0..16, peer0 direct has {20,21}, peer1 direct has {21} → index 20 from `Peer(0)`, `Prefetch`.
  - `prefetch_from_host_no_direct_peer`: mine 0..16, peer0 relayed has {30}; pieces ≥16 except 30 owned by nobody → result for 30 when only 30 missing: `Host, PrefetchNoDirectPeer`; and a piece nobody has → `Host, Prefetch`.
  - `refused_piece_skipped`: only piece 20 missing, in `host_refused`, no peer → `None`.
  - `respects_slots`: peer0 `open = 4`, host_open = 4 → `None`.
- [ ] **Step 2:** `cargo test planner::` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** `cargo test planner::` → PASS.
- [ ] **Step 5:** Commit `Add piece planner`.

---

### Task 6: Serving side and host room

**Files:**
- Create: `src/serve.rs`
- Modify: `src/host.rs`, `src/bin/partywatch-cli.rs`, `src/gui.rs` (host row only)
- Test: `tests/host.rs`

**Interfaces:**
- Consumes: Tasks 1–4.
- Produces in `serve.rs` (shared by host and viewers):

```rust
/// Where answered pieces come from.
pub trait Store: Send + Sync + 'static {
    fn piece_count(&self) -> u32;
    /// Decide before reading. `None` = answer with that status.
    fn admit(&self, from: EndpointId, index: u32, need: Need) -> Option<PieceStatus>;
    fn read(&self, index: u32) -> Result<Vec<u8>>;
    fn sent(&self, from: EndpointId, index: u32, ok: bool);   // host: ledger.failed on !ok
}
pub struct Server { store: Arc<dyn Store>, prefetch: Arc<Semaphore> }
impl Server {
    pub fn new(store: Arc<dyn Store>, prefetch_slots: usize) -> Self;
    /// Answers one `Open::Piece` stream; `Need::Playback` skips the semaphore.
    pub async fn answer(&self, from: EndpointId, send: SendStream, index: u32, need: Need) -> Result<()>;
}
/// Sends `Have::All(initial)` then `Have::One` for every index from `updates` until it closes.
pub async fn send_haves(conn: &Connection, initial: Bitmap, updates: broadcast::Receiver<u32>) -> Result<()>;
/// Reads one `Have` stream, calling `on` per message.
pub async fn read_haves(recv: &mut RecvStream, on: impl FnMut(Have)) -> Result<()>;
```

- Produces in `host.rs`:
  - `HostEvent::Viewer { id, link, progress: u8 }` (new field)
  - `pub struct Room` with `pub fn open(ep: Endpoint, file: PathBuf, info: Info, state: watch::Receiver<State>, events: UnboundedSender<HostEvent>) -> Room`, `pub fn bytes_sent(&self) -> u64` (piece payload bytes, `AtomicU64`), `pub async fn close(self)`. `run()` keeps its signature and uses `Room`.
  - Host `Store`: reads from the original file; `admit` → `ledger.claim` false ⇒ `Some(Elsewhere)`; host has every piece. Prefetch slots: 2.
  - Per viewer connection: on `Open::Control { addr }` → `ledger.join`, insert `(id, addr)` into a `watch<Vec<(EndpointId, EndpointAddr)>>`, send `Info`, then `Ctl::State` on state change and `Ctl::Peers(all except this viewer)` on list change. Open one `Have` stream to the viewer with `Bitmap::full`. Accept the viewer's `Have` stream → ledger. On connection end → `ledger.leave`, remove from list, `ViewerLeft`.
  - Remove `Open::Read` handling from host (client still uses it until Task 8 — host keeps answering `Read` until Task 8, then deletes it).

- CLI `print_host`: debug line includes `· {progress} %`. GUI host row: `"{id}: {link} · {progress} %"`.

- [ ] **Step 1: Write failing test** `tests/host.rs::prefetch_piece_served_once`: create a 3-piece file (`3*PIECE_SIZE` random-ish bytes), `bind(false, None)` host endpoint, `Room::open`. Two raw client endpoints connect, each open `Open::Control { addr: ep.addr() }`, read `Info` and first `Ctl`. Client A `fetch_piece(1, Prefetch)` → bytes equal file slice. Client B `fetch_piece(1, Prefetch)` → `Elsewhere`. B `fetch_piece(1, Playback)` → bytes. `room.bytes_sent() == 2 * PIECE_SIZE`. B receives `Ctl::Peers` containing A's id (read `Ctl` messages until a non-empty `Peers` arrives, 5 s timeout).
- [ ] **Step 2:** `cargo test --test host` → FAIL.
- [ ] **Step 3:** Implement `serve.rs` and host `Room`; update CLI/GUI for `progress`.
- [ ] **Step 4:** `cargo test` → PASS; clippy clean; manual: `partywatch-cli host <file>` + old-path `join` still plays (client unchanged, uses `Open::Read`).
- [ ] **Step 5:** Commit `Serve pieces from host with ledger`.

---

### Task 7: Viewer swarm actor

**Files:**
- Create: `src/swarm.rs`
- Test: `tests/swarm.rs`

**Interfaces:**
- Consumes: `Cache`, `planner::next`, `serve::{Server, Store, send_haves, read_haves}`, `proto::fetch_piece`.
- Produces:

```rust
pub enum SwarmEvent { Progress { percent: u8, peers: usize } }  // sent on change; peers = connected viewer peers
pub struct Swarm { /* tasks, play: watch::Sender<u32> */ }
impl Swarm {
    pub fn start(ep: Endpoint, host: Connection, cache: Arc<Cache>,
                 peers: watch::Receiver<Vec<EndpointAddr>>,
                 events: UnboundedSender<SwarmEvent>) -> Swarm;
    pub fn set_play(&self, piece: u32);
    pub async fn close(self);
}
```

Behavior (one actor task owns all state; helper tasks report back over one `mpsc` channel):
- Viewer `Store` over the cache: `admit` → `Some(Missing)` if not present, else `None`; prefetch slots 4.
- Accept loop on `ep`: drop connections whose `remote_id` is not in the latest peer list. Serve `Open::Have` and `Open::Piece` streams on host and peer connections alike.
- On peer list change: dial ids greater than own id that are not connected (`ep.connect(addr, ALPN)`, 10 s timeout, no retry; failure logged at `info`); close connections to ids no longer listed.
- On every connection: open `Have` stream (`send_haves` with `cache.bitmap()` and a `broadcast` of new pieces), read the peer's `Have` into its bitmap.
- Every second and on every event: refresh `direct` per peer via `proto::link`; call `planner::next` until `None`; spawn a fetch per request; on `Ok(bytes)` → `cache.write_piece`, broadcast index if newly written; on `Missing`/error → drop from `in_flight`; on `Elsewhere` → add to `host_refused` with timestamp (remove after 10 s or when any `Have` for it arrives).
- Urgent fallback: a `Playback` request to a peer open > 3 s → also request it from the host (`Playback`) once.
- Emits `SwarmEvent::Progress` when percent or peer count changes.

- [ ] **Step 1: Write failing tests** in `tests/swarm.rs` (all endpoints `bind(false, None)`, file 48 MiB of non-repeating bytes, caches via `Cache::create_in` under a unique temp dir; viewers join with the same raw control handshake as Task 6 and feed `Ctl::Peers` into a `watch`; a helper `join_viewer(host_addr) -> (Swarm, Arc<Cache>)` lives in the test file):
  - `three_viewers_get_identical_file_host_sends_little`: 3 viewers, `tokio::time::timeout(60 s, cache.wait_complete())` each; every cache `read_piece` equals the source; `room.bytes_sent() <= 3 * size / 2`.
  - `swarm_survives_peer_leaving`: 3 viewers; after viewer A reaches ≥ 30 %, `A.close()` and drop its cache; B and C still complete within 60 s with correct bytes.
- [ ] **Step 2:** `cargo test --test swarm` → FAIL.
- [ ] **Step 3:** Implement.
- [ ] **Step 4:** `cargo test` → PASS (run `--test swarm` 3× to catch flakiness); clippy clean.
- [ ] **Step 5:** Commit `Add viewer swarm`.

---

### Task 8: Wire swarm into client, mpv, CLI and GUI

**Files:**
- Modify: `src/client.rs`, `src/proto.rs` (delete `Open::Read`), `src/host.rs` (delete `Read` handling), `src/gui.rs`, `src/bin/partywatch-cli.rs`, `README.md`

**Interfaces:**
- Consumes: `Swarm`, `SwarmEvent`, `Cache::create`.
- Produces: `ClientEvent::Progress { percent: u8, peers: usize }`.

Changes:
- After connecting: wait `ep.online()` up to 5 s when `relay`, then `Open::Control { addr: ep.addr() }`. Create the cache with `Cache::create(info.size)` (error aborts join, message from Global Constraints).
- One task reads `Ctl` from the control stream: `State` → `mpsc` to the sync loop (sync loop logic unchanged, reads the channel instead of the stream; channel closed = `HostEnded`), `Peers` → `watch` for the swarm.
- `media` handler: state is `(Arc<Cache>, Arc<Swarm>)`. Body = stream over the pieces of the range: per piece `swarm.set_play(i)`, `cache.wait_piece(i)`, read, slice to the range, yield. Response headers unchanged.
- Forward `SwarmEvent::Progress` as `ClientEvent::Progress`.
- GUI `View::Joined` gets `progress: Option<(u8, usize)>`, shown as `Vorgeladen: {p} % · {n} Mit-Zuschauer` under the link line.
- CLI join: log progress in 10 % steps and when the peer count changes.
- README: section on P2P distribution (viewers share among themselves over direct connections, temp space = film size, all participants need the new version).

- [ ] **Step 1:** Delete `Open::Read` and the host `read_range`; `cargo build` shows the client call sites to replace.
- [ ] **Step 2:** Implement the changes above.
- [ ] **Step 3:** `cargo test` and `cargo clippy --all-targets` → PASS / clean.
- [ ] **Step 4: Manual check** (LAN, `--no-relay`, tickets): `partywatch-cli host <film>`, two `partywatch-cli join <ticket>`. Expect: both play in sync; progress logs climb to 100 %; peer count 1 each; seeking on the host plays within a few seconds; temp files under `%TEMP%\partywatch\` vanish after closing. Then same via GUI with code over relays.
- [ ] **Step 5:** Commit `Stream from swarm cache to mpv`.
