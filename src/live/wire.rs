//! Chunk framing on the live stream: `u8 flags (bit0 = key) | u64-LE pts | u32-LE len | data`.

use anyhow::{Result, bail};
use bytes::Bytes;
use iroh::endpoint::{RecvStream, SendStream};

/// Largest chunk a reader accepts.
const MAX_CHUNK: usize = 8 * 1024 * 1024;

/// All transport stream packets of one access unit.
#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    /// Presentation time in 90 kHz ticks.
    pub pts: u64,
    pub key: bool,
    pub data: Bytes,
}

pub async fn write_chunk(s: &mut SendStream, c: &Chunk) -> Result<()> {
    if c.data.len() > MAX_CHUNK {
        bail!("chunk too large: {} bytes", c.data.len());
    }
    let mut buf = Vec::with_capacity(13 + c.data.len());
    buf.push(u8::from(c.key));
    buf.extend_from_slice(&c.pts.to_le_bytes());
    buf.extend_from_slice(&(c.data.len() as u32).to_le_bytes());
    buf.extend_from_slice(&c.data);
    s.write_all(&buf).await?;
    Ok(())
}

/// `None` when the stream ended cleanly between chunks.
pub async fn read_chunk(s: &mut RecvStream) -> Result<Option<Chunk>> {
    let mut header = [0; 13];
    if s.read(&mut header[..1]).await?.is_none() {
        return Ok(None);
    }
    s.read_exact(&mut header[1..]).await?;
    let pts = u64::from_le_bytes(header[1..9].try_into()?);
    let len = u32::from_le_bytes(header[9..].try_into()?) as usize;
    if len > MAX_CHUNK {
        bail!("chunk too large: {len} bytes");
    }
    let mut data = vec![0; len];
    s.read_exact(&mut data).await?;
    Ok(Some(Chunk {
        pts,
        key: header[0] & 1 != 0,
        data: data.into(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto;

    #[tokio::test]
    async fn chunk_roundtrip() {
        let server = proto::bind(false, None).await.unwrap();
        let client = proto::bind(false, None).await.unwrap();
        let server_addr = server.addr();
        let a = Chunk {
            pts: 123_456,
            key: true,
            data: vec![0x47; 376].into(),
        };
        let b = Chunk {
            pts: 789,
            key: false,
            data: Vec::new().into(),
        };
        let (wa, wb) = (a.clone(), b.clone());
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (mut send, _recv) = conn.accept_bi().await.unwrap();
            write_chunk(&mut send, &wa).await.unwrap();
            write_chunk(&mut send, &wb).await.unwrap();
            send.finish().unwrap();
            conn.closed().await;
        });
        let conn = client.connect(server_addr, proto::ALPN).await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        send.write_all(b"x").await.unwrap();
        assert_eq!(read_chunk(&mut recv).await.unwrap(), Some(a));
        assert_eq!(read_chunk(&mut recv).await.unwrap(), Some(b));
        assert_eq!(read_chunk(&mut recv).await.unwrap(), None);
    }

    #[tokio::test]
    async fn oversized_chunk_is_rejected() {
        let server = proto::bind(false, None).await.unwrap();
        let client = proto::bind(false, None).await.unwrap();
        let server_addr = server.addr();
        tokio::spawn(async move {
            let conn = server.accept().await.unwrap().await.unwrap();
            let (mut send, _recv) = conn.accept_bi().await.unwrap();
            let mut header = vec![1u8];
            header.extend_from_slice(&0u64.to_le_bytes());
            header.extend_from_slice(&(MAX_CHUNK as u32 + 1).to_le_bytes());
            send.write_all(&header).await.unwrap();
            send.finish().unwrap();
            conn.closed().await;
        });
        let conn = client.connect(server_addr, proto::ALPN).await.unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        send.write_all(b"x").await.unwrap();
        assert!(read_chunk(&mut recv).await.is_err());
    }
}
