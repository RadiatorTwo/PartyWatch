//! Wire protocol. Every bi stream starts with one `Open` frame from the client.
//! Control stream: host answers `Info`, then sends `Ctl` messages until the end; the
//! viewer may send `Request` messages on it.
//! Piece stream: answer is a `PieceStatus`, then the piece bytes if `Ok`.

use crate::piece::Bitmap;
use anyhow::{Result, bail};
use futures_util::StreamExt;
use iroh::endpoint::{Connection, RecvStream, SendStream, presets};
use iroh::{Endpoint, EndpointAddr, RelayMode, SecretKey};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fmt;
use std::time::Duration;

pub const ALPN: &[u8] = b"partywatch/4";
const MAX_MSG: usize = 64 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub enum Open {
    /// Viewer to host only. `addr` lets the host pass the viewer on to others.
    Control {
        addr: EndpointAddr,
    },
    /// Sender's possession: one `Have::All`, then `Have::One` per new piece.
    Have,
    Piece {
        index: u32,
        need: Need,
    },
    /// Viewer to host: the host writes live chunks, the viewer sends nothing.
    Live,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Need {
    Playback,
    Prefetch,
    PrefetchNoDirectPeer,
}

/// Host to viewer after `Info`.
#[derive(Debug, Serialize, Deserialize)]
pub enum Ctl {
    State(State),
    Peers(Vec<EndpointAddr>),
    Live(LiveStatus),
    /// Chunks the host dropped for this viewer so far.
    Drops(u32),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveStatus {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub hardware: bool,
    pub encoder: String,
    pub viewers: u32,
}

/// Viewer to host on the control stream.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum Request {
    /// Pause (`true`) or resume for everyone. The host ignores it unless it allows it.
    Pause(bool),
}

#[derive(Debug, Serialize, Deserialize)]
pub enum Have {
    All(Bitmap),
    One(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum PieceStatus {
    Ok,
    Missing,
    Elsewhere,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Info {
    pub name: String,
    pub kind: Kind,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum Kind {
    File { size: u64 },
    Live,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct State {
    /// Playback position in seconds.
    pub pos: f64,
    pub paused: bool,
    /// Whether the host lets viewers pause and resume.
    pub viewer_pause: bool,
}

/// Binds an endpoint. With `relay`, the n0 preset publishes our relay URL to n0 DNS,
/// so peers can find us by endpoint id alone.
pub async fn bind(relay: bool, secret: Option<SecretKey>) -> Result<Endpoint> {
    let mut builder = if relay {
        Endpoint::builder(presets::N0)
    } else {
        Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
    };
    if let Some(secret) = secret {
        builder = builder.secret_key(secret);
    }
    Ok(builder.alpns(vec![ALPN.to_vec()]).bind().await?)
}

/// Waits until our own endpoint id resolves through address lookup (n0 DNS), so a
/// room code pointing at us works. `false` if that did not happen within `budget`.
pub async fn wait_published(ep: &Endpoint, budget: Duration) -> bool {
    tokio::time::timeout(budget, async {
        ep.online().await;
        let Ok(lookup) = ep.address_lookup() else {
            return;
        };
        loop {
            let mut results = lookup.resolve(ep.id());
            while let Some(item) = results.next().await {
                if matches!(item, Ok(Ok(_))) {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    })
    .await
    .is_ok()
}

/// The path a connection currently uses, and the UDP bytes it carried so far.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Link {
    pub relay: bool,
    pub rtt: Duration,
    /// Bytes sent and received over the connection since it opened, all paths.
    pub sent: u64,
    pub received: u64,
}

impl fmt::Display for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = if self.relay { "Relay" } else { "direkt" };
        write!(f, "{kind}, {} ms", self.rtt.as_millis())
    }
}

pub fn link(conn: &Connection) -> Option<Link> {
    let paths = conn.paths();
    let path = paths.iter().find(|p| p.is_selected())?;
    let stats = conn.stats();
    Some(Link {
        relay: path.is_relay(),
        rtt: path.rtt(),
        sent: stats.udp_tx.bytes,
        received: stats.udp_rx.bytes,
    })
}

/// Frame: u32 little-endian length, then postcard body.
pub async fn write_msg<T: Serialize>(s: &mut SendStream, msg: &T) -> Result<()> {
    let body = postcard::to_allocvec(msg)?;
    let mut buf = (body.len() as u32).to_le_bytes().to_vec();
    buf.extend_from_slice(&body);
    s.write_all(&buf).await?;
    Ok(())
}

pub async fn read_msg<T: DeserializeOwned>(s: &mut RecvStream) -> Result<T> {
    let mut len = [0; 4];
    s.read_exact(&mut len).await?;
    let n = u32::from_le_bytes(len) as usize;
    if n > MAX_MSG {
        bail!("message too large: {n} bytes");
    }
    let mut body = vec![0; n];
    s.read_exact(&mut body).await?;
    Ok(postcard::from_bytes(&body)?)
}

/// Asks for one piece. Inner `Err` is the sender's refusal.
pub async fn fetch_piece(
    conn: &Connection,
    index: u32,
    need: Need,
    len: u64,
) -> Result<Result<Vec<u8>, PieceStatus>> {
    let (mut send, mut recv) = conn.open_bi().await?;
    write_msg(&mut send, &Open::Piece { index, need }).await?;
    send.finish()?;
    let status: PieceStatus = read_msg(&mut recv).await?;
    if status != PieceStatus::Ok {
        return Ok(Err(status));
    }
    let bytes = recv.read_to_end(len as usize).await?;
    if bytes.len() as u64 != len {
        bail!("piece {index}: got {} bytes, expected {len}", bytes.len());
    }
    Ok(Ok(bytes))
}

pub async fn send_piece(send: &mut SendStream, status: PieceStatus, bytes: &[u8]) -> Result<()> {
    write_msg(send, &status).await?;
    if status == PieceStatus::Ok {
        send.write_all(bytes).await?;
    }
    send.finish()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn link_display() {
        assert_eq!(
            Link {
                relay: false,
                rtt: Duration::from_millis(35),
                sent: 0,
                received: 0,
            }
            .to_string(),
            "direkt, 35 ms"
        );
        assert_eq!(
            Link {
                relay: true,
                rtt: Duration::from_millis(120),
                sent: 0,
                received: 0,
            }
            .to_string(),
            "Relay, 120 ms"
        );
    }

    #[test]
    fn info_kind_roundtrip() {
        for kind in [Kind::File { size: 5 }, Kind::Live] {
            let info = Info {
                name: "x".into(),
                kind,
            };
            let bytes = postcard::to_allocvec(&info).unwrap();
            assert_eq!(postcard::from_bytes::<Info>(&bytes).unwrap(), info);
        }
    }

    #[tokio::test]
    async fn fetch_piece_roundtrip() {
        let server = bind(false, None).await.unwrap();
        let client = bind(false, None).await.unwrap();
        let server_addr = server.addr();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            while let Ok((mut send, mut recv)) = conn.accept_bi().await {
                let Ok(Open::Piece { index, .. }) = read_msg(&mut recv).await else {
                    return;
                };
                let _ = if index == 0 {
                    send_piece(&mut send, PieceStatus::Ok, &[7; 100]).await
                } else {
                    send_piece(&mut send, PieceStatus::Elsewhere, &[]).await
                };
            }
        });
        let conn = client.connect(server_addr, ALPN).await.unwrap();
        let got = fetch_piece(&conn, 0, Need::Prefetch, 100).await.unwrap();
        assert_eq!(got, Ok(vec![7; 100]));
        let l = link(&conn).expect("a selected path");
        assert!(l.received >= 100 && l.sent > 0, "{l:?}");
        let got = fetch_piece(&conn, 1, Need::Prefetch, 100).await.unwrap();
        assert_eq!(got, Err(PieceStatus::Elsewhere));
        assert!(fetch_piece(&conn, 0, Need::Prefetch, 99).await.is_err());
    }
}
