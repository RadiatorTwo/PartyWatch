//! Wire protocol. Every bi stream starts with one `Open` frame from the client.
//! Control stream: host answers `Info`, then sends `State` until the end.
//! Read stream: host answers with raw file bytes, then finishes.

use anyhow::{Result, bail};
use iroh::endpoint::{RecvStream, SendStream, presets};
use iroh::{Endpoint, RelayMode};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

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

pub async fn bind(relay: bool) -> Result<Endpoint> {
    let builder = if relay {
        Endpoint::builder(presets::N0)
    } else {
        Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Disabled)
    };
    Ok(builder.alpns(vec![ALPN.to_vec()]).bind().await?)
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
