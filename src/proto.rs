//! Wire protocol. Every bi stream starts with one `Open` frame from the client.
//! Control stream: host answers `Info`, then sends `State` until the end.
//! Read stream: host answers with raw file bytes, then finishes.

use anyhow::{Result, bail};
use futures_util::StreamExt;
use iroh::endpoint::{Connection, RecvStream, SendStream, presets};
use iroh::{Endpoint, RelayMode, SecretKey};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fmt;
use std::time::Duration;

pub const ALPN: &[u8] = b"partywatch/1";
const MAX_MSG: usize = 64 * 1024;

#[derive(Debug, Serialize, Deserialize)]
pub enum Open {
    Control,
    Read { offset: u64, len: u64 },
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Info {
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct State {
    /// Playback position in seconds.
    pub pos: f64,
    pub paused: bool,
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

/// The path a connection currently uses.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Link {
    pub relay: bool,
    pub rtt: Duration,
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
    Some(Link {
        relay: path.is_relay(),
        rtt: path.rtt(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn link_display() {
        assert_eq!(
            Link {
                relay: false,
                rtt: Duration::from_millis(35)
            }
            .to_string(),
            "direkt, 35 ms"
        );
        assert_eq!(
            Link {
                relay: true,
                rtt: Duration::from_millis(120)
            }
            .to_string(),
            "Relay, 120 ms"
        );
    }
}
