//! Host-side bookkeeping of which viewer has (or is being sent) which piece,
//! so a prefetched piece leaves the host about once. Inputs come from
//! untrusted viewers: bad indices and bitmaps are ignored, never a panic.

use std::collections::{HashMap, HashSet};

use iroh::EndpointId;

use crate::piece::Bitmap;
use crate::proto::Need;

struct Viewer {
    has: Bitmap,
    sending: HashSet<u32>,
}

pub struct Ledger {
    pieces: u32,
    viewers: HashMap<EndpointId, Viewer>,
}

impl Ledger {
    pub fn new(pieces: u32) -> Self {
        Self {
            pieces,
            viewers: HashMap::new(),
        }
    }

    pub fn join(&mut self, viewer: EndpointId) {
        self.viewers.entry(viewer).or_insert_with(|| Viewer {
            has: Bitmap::empty(self.pieces),
            sending: HashSet::new(),
        });
    }

    pub fn leave(&mut self, viewer: EndpointId) {
        self.viewers.remove(&viewer);
    }

    /// Replace the viewer's bitmap; ignored if its length does not match.
    pub fn have_all(&mut self, viewer: EndpointId, map: Bitmap) {
        if map.len() != self.pieces {
            return;
        }
        if let Some(v) = self.viewers.get_mut(&viewer) {
            v.sending.retain(|&i| !map.has(i));
            v.has = map;
        }
    }

    pub fn have(&mut self, viewer: EndpointId, i: u32) {
        if i >= self.pieces {
            return;
        }
        if let Some(v) = self.viewers.get_mut(&viewer) {
            v.has.set(i);
            v.sending.remove(&i);
        }
    }

    /// Decide whether the host serves piece `i`; marks it in flight if so.
    pub fn claim(&mut self, viewer: EndpointId, i: u32, need: Need) -> bool {
        if i >= self.pieces || !self.viewers.contains_key(&viewer) {
            return false;
        }
        if need == Need::Prefetch
            && self
                .viewers
                .iter()
                .any(|(id, v)| *id != viewer && (v.has.has(i) || v.sending.contains(&i)))
        {
            return false;
        }
        if let Some(v) = self.viewers.get_mut(&viewer) {
            v.sending.insert(i);
        }
        true
    }

    pub fn failed(&mut self, viewer: EndpointId, i: u32) {
        if let Some(v) = self.viewers.get_mut(&viewer) {
            v.sending.remove(&i);
        }
    }

    pub fn percent(&self, viewer: EndpointId) -> u8 {
        self.viewers.get(&viewer).map_or(0, |v| v.has.percent())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::SecretKey;

    fn id() -> EndpointId {
        SecretKey::generate().public()
    }

    fn pair() -> (Ledger, EndpointId, EndpointId) {
        let (a, b) = (id(), id());
        let mut l = Ledger::new(10);
        l.join(a);
        l.join(b);
        (l, a, b)
    }

    #[test]
    fn prefetch_goes_out_once() {
        let (mut l, a, b) = pair();
        assert!(l.claim(a, 5, Need::Prefetch));
        assert!(!l.claim(b, 5, Need::Prefetch));
        assert!(l.claim(b, 5, Need::Playback));
        assert!(l.claim(b, 5, Need::PrefetchNoDirectPeer));
    }

    #[test]
    fn failed_send_frees_piece() {
        let (mut l, a, b) = pair();
        assert!(l.claim(a, 5, Need::Prefetch));
        l.failed(a, 5);
        assert!(l.claim(b, 5, Need::Prefetch));
    }

    #[test]
    fn have_keeps_piece_taken() {
        let (mut l, a, b) = pair();
        assert!(l.claim(a, 5, Need::Prefetch));
        l.have(a, 5);
        assert!(!l.claim(b, 5, Need::Prefetch));
    }

    #[test]
    fn leaving_viewer_frees_its_pieces() {
        let (mut l, a, b) = pair();
        let mut map = Bitmap::empty(10);
        map.set(5);
        l.have_all(a, map);
        assert!(!l.claim(b, 5, Need::Prefetch));
        l.leave(a);
        assert!(l.claim(b, 5, Need::Prefetch));
    }

    #[test]
    fn percent_per_viewer() {
        let a = id();
        let mut l = Ledger::new(4);
        l.join(a);
        l.have(a, 0);
        assert_eq!(l.percent(a), 25);
    }

    #[test]
    fn untrusted_input_is_ignored() {
        let (mut l, a, _) = pair();
        let stranger = id();
        assert!(!l.claim(a, 10, Need::Prefetch));
        assert!(!l.claim(stranger, 1, Need::Playback));
        l.have(a, 99);
        l.failed(a, 99);
        l.have(stranger, 1);
        l.have_all(a, Bitmap::full(3));
        assert_eq!(l.percent(a), 0);
        assert_eq!(l.percent(stranger), 0);
    }
}
