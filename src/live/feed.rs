//! Host-side fan-out of live chunks and the per-viewer backlog.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::broadcast;

use super::wire::Chunk;

const BROADCAST_CAPACITY: usize = 1024;
/// Longest stored GOP (10 s in 90 kHz ticks), in case an encoder ignores keyframe requests.
const GOP_CAP_PTS: u64 = 900_000;

struct FeedInner {
    gop: Vec<Chunk>,
    tx: Option<broadcast::Sender<Chunk>>,
}

/// Fan-out of live chunks. Keeps the current GOP so late joiners start at a keyframe.
#[derive(Clone)]
pub struct Feed {
    inner: Arc<Mutex<FeedInner>>,
}

impl Feed {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Self {
            inner: Arc::new(Mutex::new(FeedInner {
                gop: Vec::new(),
                tx: Some(tx),
            })),
        }
    }

    pub fn publish(&self, c: Chunk) {
        let mut g = self.inner.lock().unwrap();
        if c.key {
            g.gop.clear();
            g.gop.push(c.clone());
        } else if g
            .gop
            .first()
            .is_some_and(|f| c.pts.saturating_sub(f.pts) <= GOP_CAP_PTS)
        {
            g.gop.push(c.clone());
        } else {
            // No GOP to extend, or it would span more than the cap: late joiners
            // wait for the next keyframe instead.
            g.gop.clear();
        }
        if let Some(tx) = &g.tx {
            let _ = tx.send(c);
        }
    }

    /// GOP snapshot and receiver are taken under one lock: nothing missed, nothing doubled.
    pub fn subscribe(&self) -> (Vec<Chunk>, broadcast::Receiver<Chunk>) {
        let g = self.inner.lock().unwrap();
        match &g.tx {
            Some(tx) => (g.gop.clone(), tx.subscribe()),
            None => {
                // Already closed: hand out a receiver that reports Closed.
                let (tx, rx) = broadcast::channel(1);
                drop(tx);
                (Vec::new(), rx)
            }
        }
    }

    /// Drops the sender; receivers see `Closed` after draining.
    pub fn close(&self) {
        let mut g = self.inner.lock().unwrap();
        g.tx = None;
        g.gop.clear();
    }
}

impl Default for Feed {
    fn default() -> Self {
        Self::new()
    }
}

/// Bounded per-viewer queue; drops to the next keyframe when it grows past `limit`.
pub struct Backlog {
    q: VecDeque<Chunk>,
    limit: Duration,
    waiting_key: bool,
    drops: u32,
}

impl Backlog {
    pub fn new(limit: Duration) -> Self {
        Self {
            q: VecDeque::new(),
            limit,
            waiting_key: true,
            drops: 0,
        }
    }

    pub fn push(&mut self, c: Chunk) {
        if self.waiting_key && !c.key {
            return;
        }
        self.waiting_key = false;
        self.q.push_back(c);
        if self.span() > self.limit {
            let last = self.q.pop_back().expect("just pushed");
            self.q.clear();
            self.drops += 1;
            if last.key {
                self.q.push_back(last);
            } else {
                self.waiting_key = true;
            }
        }
    }

    /// The receiver lagged behind the broadcast: drop everything, wait for a keyframe.
    pub fn lagged(&mut self) {
        self.q.clear();
        self.drops += 1;
        self.waiting_key = true;
    }

    pub fn pop(&mut self) -> Option<Chunk> {
        self.q.pop_front()
    }

    pub fn span(&self) -> Duration {
        match (self.q.front(), self.q.back()) {
            (Some(f), Some(l)) => {
                Duration::from_micros(l.pts.saturating_sub(f.pts) * 1_000_000 / 90_000)
            }
            _ => Duration::ZERO,
        }
    }

    pub fn drops(&self) -> u32 {
        self.drops
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;

    fn ch(pts: u64, key: bool) -> Chunk {
        Chunk {
            pts,
            key,
            data: Bytes::from_static(b"x"),
        }
    }

    #[test]
    fn feed_keeps_only_current_gop() {
        let f = Feed::new();
        f.publish(ch(0, true));
        for i in 1..=3 {
            f.publish(ch(i, false));
        }
        f.publish(ch(10, true));
        f.publish(ch(11, false));
        f.publish(ch(12, false));
        let (snap, _rx) = f.subscribe();
        assert_eq!(snap.len(), 3);
        assert_eq!(snap[0].pts, 10);
        assert!(snap[0].key);
        for i in 0..10_000u64 {
            f.publish(ch(100 + i, i % 60 == 0));
        }
        assert!(f.subscribe().0.len() <= 60);
    }

    #[test]
    fn gop_is_capped_without_keys() {
        let f = Feed::new();
        f.publish(ch(0, true));
        // 10 s of non-key chunks at 30 fps: exactly at the cap, still kept.
        let mut pts = 3000;
        while pts <= GOP_CAP_PTS {
            f.publish(ch(pts, false));
            pts += 3000;
        }
        assert_eq!(f.subscribe().0.len(), 301);
        // One more would exceed 10 s: the stored GOP is dropped.
        f.publish(ch(pts, false));
        assert!(f.subscribe().0.is_empty());
        // A long run without keys never grows past the cap again.
        for _ in 0..10_000 {
            pts += 3000;
            f.publish(ch(pts, false));
        }
        assert!(f.subscribe().0.is_empty());
        // The next key starts a fresh GOP.
        f.publish(ch(pts + 3000, true));
        let snap = f.subscribe().0;
        assert_eq!(snap.len(), 1);
        assert!(snap[0].key);
    }

    #[test]
    fn subscribe_misses_nothing() {
        let f = Feed::new();
        f.publish(ch(0, true));
        f.publish(ch(1, false));
        let (snap, mut rx) = f.subscribe();
        f.publish(ch(2, false));
        f.publish(ch(3, false));
        let mut all: Vec<u64> = snap.iter().map(|c| c.pts).collect();
        assert_eq!(all.len(), 2);
        while let Ok(c) = rx.try_recv() {
            all.push(c.pts);
        }
        assert_eq!(all, vec![0, 1, 2, 3]);
    }

    #[test]
    fn close_ends_receivers() {
        let f = Feed::new();
        let (_s, mut rx) = f.subscribe();
        f.close();
        assert!(matches!(
            rx.try_recv(),
            Err(broadcast::error::TryRecvError::Closed)
        ));
    }

    #[test]
    fn backlog_waits_for_first_key() {
        let mut b = Backlog::new(Duration::from_secs(3));
        b.push(ch(0, false));
        b.push(ch(1, true));
        b.push(ch(2, false));
        assert_eq!(b.pop().unwrap().pts, 1);
        assert_eq!(b.pop().unwrap().pts, 2);
        assert!(b.pop().is_none());
    }

    #[test]
    fn overflow_drops_until_next_keyframe() {
        let mut b = Backlog::new(Duration::from_secs(3));
        b.push(ch(0, true));
        let mut pts = 3000;
        while pts <= 270_000 {
            b.push(ch(pts, false));
            pts += 3000;
        }
        assert_eq!(b.drops(), 0); // exactly 3.0 s is still within the limit
        b.push(ch(279_000, false)); // 3.1 s
        assert_eq!(b.drops(), 1);
        assert!(b.pop().is_none());
        b.push(ch(300_000, false));
        assert!(b.pop().is_none());
        b.push(ch(303_000, true));
        assert_eq!(b.pop().unwrap().pts, 303_000);
    }

    #[test]
    fn lagged_counts_a_drop() {
        let mut b = Backlog::new(Duration::from_secs(3));
        b.push(ch(0, true));
        b.lagged();
        assert_eq!(b.drops(), 1);
        assert!(b.pop().is_none());
        b.push(ch(1, false));
        assert!(b.pop().is_none());
    }
}
