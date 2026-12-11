use iroh::endpoint::{Connection, RecvStream, SendStream};
use partywatch::host::{HostEvent, Room};
use partywatch::piece::{Bitmap, PIECE_SIZE};
use partywatch::proto::{self, ALPN, Ctl, Info, Kind, Need, Open, PieceStatus, Request, State};
use partywatch::serve;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, watch};

/// A raw viewer: endpoint, connection, and its control stream after `Info` and the first `Ctl`.
async fn viewer(
    host: iroh::EndpointAddr,
) -> (iroh::Endpoint, Connection, (SendStream, RecvStream)) {
    let ep = proto::bind(false, None).await.unwrap();
    let conn = ep.connect(host, ALPN).await.unwrap();
    let (mut send, mut ctl) = conn.open_bi().await.unwrap();
    proto::write_msg(&mut send, &Open::Control { addr: ep.addr() })
        .await
        .unwrap();
    let info: Info = proto::read_msg(&mut ctl).await.unwrap();
    assert_eq!(
        info.kind,
        Kind::File {
            size: 3 * PIECE_SIZE
        }
    );
    let _: Ctl = proto::read_msg(&mut ctl).await.unwrap();
    (ep, conn, (send, ctl))
}

/// A 3-piece film in its own temp dir, and a room serving it.
async fn room(
    tag: &str,
) -> (
    std::path::PathBuf,
    Vec<u8>,
    iroh::Endpoint,
    Room,
    mpsc::UnboundedReceiver<HostEvent>,
    watch::Sender<State>,
    mpsc::UnboundedReceiver<(String, Request)>,
) {
    let dir = std::env::temp_dir().join(format!("pw-host-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("film.bin");
    let data: Vec<u8> = (0..3 * PIECE_SIZE)
        .map(|i| (i * 31 + i / 7) as u8)
        .collect();
    std::fs::write(&path, &data).unwrap();

    let host = proto::bind(false, None).await.unwrap();
    // The sender must stay alive: the host ends control streams when it is dropped.
    let (state_tx, state) = watch::channel(State {
        pos: 0.0,
        paused: true,
        viewer_pause: true,
    });
    let (events, events_rx) = mpsc::unbounded_channel();
    let info = Info {
        name: "film.bin".into(),
        kind: Kind::File {
            size: 3 * PIECE_SIZE,
        },
    };
    let (requests, requests_rx) = mpsc::unbounded_channel();
    let room = Room::open(host.clone(), path, info, state, events, requests);
    (dir, data, host, room, events_rx, state_tx, requests_rx)
}

#[tokio::test]
async fn spoofed_address_is_rejected() {
    let (dir, _, host, room, _events, _state, _req) = room("spoof").await;

    let ep = proto::bind(false, None).await.unwrap();
    let conn = ep.connect(host.addr(), ALPN).await.unwrap();
    let (mut send, mut ctl) = conn.open_bi().await.unwrap();
    let foreign = iroh::EndpointAddr::new(iroh::SecretKey::generate().public());
    proto::write_msg(&mut send, &Open::Control { addr: foreign })
        .await
        .unwrap();
    assert!(proto::read_msg::<Info>(&mut ctl).await.is_err());

    let (_b_ep, _b, (_b_send, mut b_ctl)) = viewer(host.addr()).await;
    match proto::read_msg(&mut b_ctl).await.unwrap() {
        Ctl::Peers(p) => assert!(p.is_empty(), "spoofed viewer listed: {p:?}"),
        Ctl::State(_) | Ctl::Live(_) | Ctl::Drops(_) => panic!("expected the first peer list"),
    }

    room.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn joined_viewer_gets_later_changes() {
    let (dir, _, host, room, _events, state, _req) = room("changes").await;
    let (_a_ep, _a, (_a_send, mut a_ctl)) = viewer(host.addr()).await;
    let mut next = async || {
        tokio::time::timeout(Duration::from_secs(5), proto::read_msg::<Ctl>(&mut a_ctl))
            .await
            .expect("no Ctl in time")
            .unwrap()
    };
    assert!(matches!(next().await, Ctl::Peers(p) if p.is_empty()));

    let (b_ep, _b, _b_ctl) = viewer(host.addr()).await;
    assert!(matches!(next().await, Ctl::Peers(p) if p.len() == 1 && p[0].id == b_ep.id()));

    let moved = State {
        pos: 5.0,
        paused: false,
        viewer_pause: true,
    };
    state.send_replace(moved);
    assert!(matches!(next().await, Ctl::State(s) if s == moved));

    room.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn prefetch_piece_served_once() {
    let (dir, data, host, room, mut events_rx, _state, _req) = room("prefetch").await;

    let (a_ep, a, _a_ctl) = viewer(host.addr()).await;
    let (_b_ep, b, (_b_send, mut b_ctl)) = viewer(host.addr()).await;

    let piece = &data[PIECE_SIZE as usize..2 * PIECE_SIZE as usize];
    let got = proto::fetch_piece(&a, 1, Need::Prefetch, PIECE_SIZE)
        .await
        .unwrap();
    assert_eq!(got.as_deref(), Ok(piece));
    let got = proto::fetch_piece(&b, 1, Need::Prefetch, PIECE_SIZE)
        .await
        .unwrap();
    assert_eq!(got, Err(PieceStatus::Elsewhere));
    let got = proto::fetch_piece(&b, 1, Need::Playback, PIECE_SIZE)
        .await
        .unwrap();
    assert_eq!(got.as_deref(), Ok(piece));
    let got = proto::fetch_piece(&b, 3, Need::Playback, PIECE_SIZE)
        .await
        .unwrap();
    assert_eq!(got, Err(PieceStatus::Missing));
    assert_eq!(room.bytes_sent(), 2 * PIECE_SIZE);

    let peers = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ctl::Peers(p) = proto::read_msg(&mut b_ctl).await.unwrap()
                && !p.is_empty()
            {
                return p;
            }
        }
    })
    .await
    .expect("no peer list");
    assert!(peers.iter().any(|p| p.id == a_ep.id()));

    // A tells the host it has everything; the host reports A at 100 %.
    let (_updates_tx, updates) = broadcast::channel(1);
    let a2 = a.clone();
    tokio::spawn(async move { serve::send_haves(&a2, Bitmap::full(3), updates).await });
    let a_id = a_ep.id().fmt_short().to_string();
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(ev) = events_rx.recv().await {
            if let HostEvent::Viewer { id, progress, .. } = ev
                && id == a_id
                && progress == 100
            {
                return;
            }
        }
    })
    .await
    .expect("progress not reported");

    room.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn viewer_request_reaches_host() {
    let (dir, _, host, room, _events, _state, mut requests) = room("request").await;
    let (a_ep, _a, (mut a_send, _a_ctl)) = viewer(host.addr()).await;
    proto::write_msg(&mut a_send, &Request::Pause(true))
        .await
        .unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("no request in time")
        .unwrap();
    assert_eq!(
        got,
        (a_ep.id().fmt_short().to_string(), Request::Pause(true))
    );

    room.close().await;
    let _ = std::fs::remove_dir_all(&dir);
}
