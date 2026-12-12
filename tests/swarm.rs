use iroh::{Endpoint, EndpointAddr};
use partywatch::cache::{self, Cache};
use partywatch::host::Room;
use partywatch::piece::{PIECE_SIZE, piece_count, piece_span};
use partywatch::proto::{self, ALPN, Ctl, Info, Kind, Open, State};
use partywatch::swarm::{Swarm, SwarmEvent};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::{self, UnboundedReceiver};
use tokio::sync::watch;

const SIZE: u64 = 48 * PIECE_SIZE;
const DONE_WITHIN: Duration = Duration::from_secs(60);

/// A film in its own temp dir and a room serving it. The state sender keeps control streams open.
async fn room(tag: &str) -> (PathBuf, Vec<u8>, Endpoint, Room, watch::Sender<State>) {
    let dir = std::env::temp_dir().join(format!("pw-swarm-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("film.bin");
    // No 8-byte word repeats, so a piece in the wrong place is noticed.
    let data: Vec<u8> = (0..SIZE / 8)
        .flat_map(|k| k.wrapping_mul(0x9E37_79B9_7F4A_7C15).to_le_bytes())
        .collect();
    std::fs::write(&path, &data).unwrap();

    let host = proto::bind(false, None).await.unwrap();
    let (state_tx, state) = watch::channel(State {
        pos: 0.0,
        paused: true,
        viewer_pause: true,
    });
    let (events, _) = mpsc::unbounded_channel();
    let info = Info {
        name: "film.bin".into(),
        kind: Kind::File { size: SIZE },
    };
    let (requests, _) = mpsc::unbounded_channel();
    let room = Room::open(host.clone(), path, info, state, events, requests);
    (dir, data, host, room, state_tx)
}

/// Joins like a client: control handshake, `Ctl::Peers` into a watch, then the swarm.
/// The endpoint is returned so a test can leave the room completely.
async fn join_viewer(host: EndpointAddr, dir: &Path) -> Viewer {
    let ep = proto::bind(false, None).await.unwrap();
    let conn = ep.connect(host, ALPN).await.unwrap();
    let (mut send, mut ctl) = conn.open_bi().await.unwrap();
    proto::write_msg(&mut send, &Open::Control { addr: ep.addr() })
        .await
        .unwrap();
    let info: Info = proto::read_msg(&mut ctl).await.unwrap();
    assert_eq!(info.kind, Kind::File { size: SIZE });
    let (peers_tx, peers) = watch::channel(Vec::new());
    tokio::spawn(async move {
        let _send = send;
        while let Ok(msg) = proto::read_msg::<Ctl>(&mut ctl).await {
            if let Ctl::Peers(p) = msg {
                peers_tx.send_replace(p);
            }
        }
    });
    let cache = cache::create_in(dir, SIZE).unwrap();
    let (events, events_rx) = mpsc::unbounded_channel();
    let swarm = Swarm::start(ep.clone(), conn, cache.clone(), peers, events);
    (swarm, cache, ep, events_rx)
}

type Viewer = (Swarm, Arc<Cache>, Endpoint, UnboundedReceiver<SwarmEvent>);

/// Waits for a `Progress` event with `peers` connected viewers.
async fn wait_peers(events: &mut UnboundedReceiver<SwarmEvent>, peers: usize) {
    let wait = async {
        while let Some(SwarmEvent::Progress { peers: n, .. }) = events.recv().await {
            if n == peers {
                return;
            }
        }
        panic!("swarm events ended");
    };
    tokio::time::timeout(Duration::from_secs(10), wait)
        .await
        .unwrap_or_else(|_| panic!("never had {peers} peers"));
}

async fn assert_complete(cache: &Cache, data: &[u8]) {
    tokio::time::timeout(DONE_WITHIN, cache.wait_complete())
        .await
        .expect("viewer did not complete in time");
    for i in 0..piece_count(SIZE) {
        let (offset, len) = piece_span(SIZE, i);
        let want = &data[offset as usize..(offset + len) as usize];
        assert!(cache.read_piece(i).unwrap() == want, "piece {i} differs");
    }
}

#[tokio::test]
async fn three_viewers_get_identical_file_host_sends_little() {
    let (dir, data, host, room, _state) = room("three").await;
    let mut viewers = Vec::new();
    for _ in 0..3 {
        viewers.push(join_viewer(host.addr(), &dir).await);
    }
    for (_, cache, _, _) in &viewers {
        assert_complete(cache, &data).await;
    }
    let sent = room.bytes_sent();
    println!("host sent {:.2}x the file size", sent as f64 / SIZE as f64);
    assert!(sent <= 3 * SIZE / 2, "host sent {sent} bytes");

    for (swarm, _, ep, _) in viewers {
        swarm.close().await;
        ep.close().await;
    }
    room.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn swarm_survives_peer_leaving() {
    let (dir, data, host, room, _state) = room("leave").await;
    let (a, a_cache, a_ep, _) = join_viewer(host.addr(), &dir).await;
    let b = join_viewer(host.addr(), &dir).await;
    let c = join_viewer(host.addr(), &dir).await;

    tokio::time::timeout(DONE_WITHIN, async {
        while a_cache.bitmap().percent() < 30 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("A did not reach 30 %");
    a.close().await;
    a_ep.close().await;
    drop(a_cache);

    assert_complete(&b.1, &data).await;
    assert_complete(&c.1, &data).await;

    for (swarm, _, ep, _) in [b, c] {
        swarm.close().await;
        ep.close().await;
    }
    room.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn lost_peer_connection_is_redialed() {
    let (dir, _, host, room, _state) = room("redial").await;
    let a = join_viewer(host.addr(), &dir).await;
    let b = join_viewer(host.addr(), &dir).await;
    let (mut small, large) = if a.2.id() < b.2.id() { (a, b) } else { (b, a) };
    wait_peers(&mut small.3, 1).await;

    // A second connection from the dialing side replaces the swarm's one at the other
    // side, which closes the original; then this one is closed too.
    let extra = small.2.connect(large.2.addr(), ALPN).await.unwrap();
    wait_peers(&mut small.3, 0).await;
    extra.close(0u32.into(), b"test");
    wait_peers(&mut small.3, 1).await;

    for (swarm, _, ep, _) in [small, large] {
        swarm.close().await;
        ep.close().await;
    }
    room.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}
