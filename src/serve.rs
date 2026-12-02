//! Answering piece requests and exchanging `Have` streams, shared by host and viewers.

use crate::piece::Bitmap;
use crate::proto::{self, Have, Need, Open, PieceStatus};
use anyhow::Result;
use iroh::EndpointId;
use iroh::endpoint::{Connection, ReadExactError, RecvStream, SendStream};
use std::sync::Arc;
use tokio::sync::{Semaphore, broadcast};
use tokio::task::JoinSet;

/// Where answered pieces come from.
pub trait Store: Send + Sync + 'static {
    fn piece_count(&self) -> u32;
    /// Decide before reading. `None` = serve the piece; `Some` = answer with that status.
    fn admit(&self, from: EndpointId, index: u32, need: Need) -> Option<PieceStatus>;
    fn read(&self, index: u32) -> Result<Vec<u8>>;
    /// Called after every admitted send attempt.
    fn sent(&self, from: EndpointId, index: u32, ok: bool);
}

pub struct Server {
    store: Arc<dyn Store>,
    prefetch: Arc<Semaphore>,
}

impl Server {
    pub fn new(store: Arc<dyn Store>, prefetch_slots: usize) -> Self {
        Self {
            store,
            prefetch: Arc::new(Semaphore::new(prefetch_slots)),
        }
    }

    /// Answers one `Open::Piece` stream; `Need::Playback` skips the semaphore.
    pub async fn answer(
        &self,
        from: EndpointId,
        mut send: SendStream,
        index: u32,
        need: Need,
    ) -> Result<()> {
        if index >= self.store.piece_count() {
            return proto::send_piece(&mut send, PieceStatus::Missing, &[]).await;
        }
        if let Some(status) = self.store.admit(from, index, need) {
            return proto::send_piece(&mut send, status, &[]).await;
        }
        let res = async {
            let _permit = match need {
                Need::Playback => None,
                _ => Some(self.prefetch.acquire().await?),
            };
            let store = self.store.clone();
            let bytes = tokio::task::spawn_blocking(move || store.read(index)).await??;
            proto::send_piece(&mut send, PieceStatus::Ok, &bytes).await
        }
        .await;
        self.store.sent(from, index, res.is_ok());
        res
    }
}

/// Sends `Have::All(initial)` then `Have::One` for every index from `updates` until it closes.
pub async fn send_haves(
    conn: &Connection,
    initial: Bitmap,
    mut updates: broadcast::Receiver<u32>,
) -> Result<()> {
    let (mut send, _recv) = conn.open_bi().await?;
    proto::write_msg(&mut send, &Open::Have).await?;
    proto::write_msg(&mut send, &Have::All(initial)).await?;
    loop {
        match updates.recv().await {
            Ok(i) => proto::write_msg(&mut send, &Have::One(i)).await?,
            // Missed updates only make the peer's view stale, not wrong.
            Err(broadcast::error::RecvError::Lagged(_)) => {}
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
    send.finish()?;
    Ok(())
}

/// Reads one `Have` stream, calling `on` per message. `Ok` when the sender finished it.
pub async fn read_haves(recv: &mut RecvStream, mut on: impl FnMut(Have)) -> Result<()> {
    loop {
        match proto::read_msg::<Have>(recv).await {
            Ok(have) => on(have),
            Err(e) if e.downcast_ref() == Some(&ReadExactError::FinishedEarly(0)) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
}

/// Accepts bi streams on `conn` until it closes and returns why. Each stream runs in its
/// own task: `Open::Piece` goes to `server`, `Open::Have` messages to `on_have`, any other
/// `Open` with its streams to `on_other`. All stream tasks end when this future ends.
pub async fn dispatch<H, O, F>(
    conn: &Connection,
    server: Arc<Server>,
    on_have: H,
    on_other: O,
) -> anyhow::Error
where
    H: FnMut(Have) + Clone + Send + 'static,
    O: Fn(Open, SendStream, RecvStream) -> F + Clone + Send + 'static,
    F: Future<Output = Result<()>> + Send + 'static,
{
    let from = conn.remote_id();
    let mut streams = JoinSet::new();
    loop {
        let (send, mut recv) = match conn.accept_bi().await {
            Ok(s) => s,
            Err(e) => return e.into(),
        };
        let (server, on_have, on_other) = (server.clone(), on_have.clone(), on_other.clone());
        streams.spawn(async move {
            let res = match proto::read_msg::<Open>(&mut recv).await {
                Ok(Open::Piece { index, need }) => server.answer(from, send, index, need).await,
                Ok(Open::Have) => read_haves(&mut recv, on_have).await,
                Ok(open) => on_other(open, send, recv).await,
                Err(e) => Err(e),
            };
            if let Err(e) = res {
                tracing::debug!("stream ended: {e:#}");
            }
        });
        // Reap finished stream tasks so the set does not grow for the whole session.
        while streams.try_join_next().is_some() {}
    }
}
