use std::collections::HashSet;

use crate::piece::Bitmap;
use crate::proto::Need;

pub const URGENT_WINDOW: u32 = 16;
pub const MAX_PER_SOURCE: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Src {
    Host,
    /// Index into `View::peers`.
    Peer(usize),
}

pub struct PeerView<'a> {
    pub has: &'a Bitmap,
    pub direct: bool,
    pub open: usize,
}

pub struct View<'a> {
    pub mine: &'a Bitmap,
    /// Pieces with an open request anywhere.
    pub in_flight: &'a HashSet<u32>,
    /// Pieces the host answered with `Elsewhere`; retry later.
    pub host_refused: &'a HashSet<u32>,
    /// Piece mpv reads now.
    pub play: u32,
    pub host_open: usize,
    pub peers: &'a [PeerView<'a>],
    pub salt: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Request {
    pub index: u32,
    pub src: Src,
    pub need: Need,
}

/// Direct peer owning `index` with a free slot, least loaded first (ties: lowest index).
fn direct_peer(v: &View, index: u32) -> Option<usize> {
    v.peers
        .iter()
        .enumerate()
        .filter(|(_, p)| p.direct && p.open < MAX_PER_SOURCE && p.has.has(index))
        .min_by_key(|(i, p)| (p.open, *i))
        .map(|(i, _)| i)
}

/// Picks the next piece to request and from whom; call repeatedly until `None`.
pub fn next(v: &View) -> Option<Request> {
    let end = v.play.saturating_add(URGENT_WINDOW).min(v.mine.len());
    // host_refused is intentionally not consulted here: the host always serves Playback.
    let urgent: Vec<u32> = (v.play..end).filter(|&i| !v.mine.has(i)).collect();
    for &index in urgent.iter().filter(|i| !v.in_flight.contains(i)) {
        let src = match direct_peer(v, index) {
            Some(p) => Src::Peer(p),
            None if v.host_open < MAX_PER_SOURCE => Src::Host,
            None => continue,
        };
        return Some(Request {
            index,
            src,
            need: Need::Playback,
        });
    }
    if !urgent.is_empty() {
        return None;
    }

    let owners = |i: u32| v.peers.iter().filter(|p| p.direct && p.has.has(i)).count();
    let mut candidates: Vec<(usize, u64, u32)> = (0..v.mine.len())
        .filter(|&i| !v.mine.has(i) && !v.in_flight.contains(&i))
        .map(|i| {
            let tie = (i as u64 ^ v.salt).wrapping_mul(0x9E37_79B9_7F4A_7C15);
            (owners(i), tie, i)
        })
        .collect();
    candidates.sort_unstable();
    for (owner_count, _, index) in candidates {
        if let Some(p) = direct_peer(v, index) {
            return Some(Request {
                index,
                src: Src::Peer(p),
                need: Need::Prefetch,
            });
        }
        if owner_count == 0 && !v.host_refused.contains(&index) && v.host_open < MAX_PER_SOURCE {
            let relayed = v.peers.iter().any(|p| !p.direct && p.has.has(index));
            return Some(Request {
                index,
                src: Src::Host,
                need: if relayed {
                    Need::PrefetchNoDirectPeer
                } else {
                    Need::Prefetch
                },
            });
        }
    }
    None
}

/// `next` skips urgent pieces already open as a prefetch, which may wait at a slow peer
/// or behind the host's prefetch slots. Such a piece (asked of peer `asked`, `None` = the
/// host) is asked for once more as playback: from another direct peer with a free slot,
/// else from the host, which serves playback without slot limit.
pub fn escalate(v: &View, index: u32, asked: Option<usize>) -> Option<Request> {
    let end = v.play.saturating_add(URGENT_WINDOW).min(v.mine.len());
    if !(v.play..end).contains(&index) || v.mine.has(index) {
        return None;
    }
    let peer = v
        .peers
        .iter()
        .enumerate()
        .filter(|&(i, p)| {
            Some(i) != asked && p.direct && p.open < MAX_PER_SOURCE && p.has.has(index)
        })
        .min_by_key(|(i, p)| (p.open, *i))
        .map(|(i, _)| i);
    Some(Request {
        index,
        src: peer.map_or(Src::Host, Src::Peer),
        need: Need::Playback,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bm(len: u32, set: impl IntoIterator<Item = u32>) -> Bitmap {
        let mut b = Bitmap::empty(len);
        for i in set {
            b.set(i);
        }
        b
    }

    fn run(
        mine: &Bitmap,
        in_flight: &[u32],
        refused: &[u32],
        host_open: usize,
        peers: &[PeerView],
    ) -> Option<Request> {
        next(&View {
            mine,
            in_flight: &in_flight.iter().copied().collect(),
            host_refused: &refused.iter().copied().collect(),
            play: 0,
            host_open,
            peers,
            salt: 7,
        })
    }

    fn peer(has: &Bitmap, direct: bool, open: usize) -> PeerView<'_> {
        PeerView { has, direct, open }
    }

    #[test]
    fn urgent_goes_to_direct_peer() {
        let all = Bitmap::full(40);
        let r = run(&Bitmap::empty(40), &[], &[], 0, &[peer(&all, true, 0)]);
        assert_eq!(
            r,
            Some(Request {
                index: 0,
                src: Src::Peer(0),
                need: Need::Playback
            })
        );
    }

    #[test]
    fn urgent_goes_to_host_when_no_direct_peer() {
        let all = Bitmap::full(40);
        let r = run(&Bitmap::empty(40), &[], &[], 0, &[peer(&all, false, 0)]);
        assert_eq!(
            r,
            Some(Request {
                index: 0,
                src: Src::Host,
                need: Need::Playback
            })
        );
    }

    #[test]
    fn urgent_blocks_prefetch() {
        let mine = bm(40, (0..40).filter(|&i| i != 3));
        let all = Bitmap::full(40);
        assert_eq!(run(&mine, &[3], &[], 0, &[peer(&all, true, 0)]), None);
    }

    #[test]
    fn prefetch_rarest_first() {
        let mine = bm(40, 0..16);
        let a = bm(40, [20, 21]);
        let b = bm(40, [20]);
        let r = run(&mine, &[], &[], 4, &[peer(&a, true, 0), peer(&b, true, 0)]);
        assert_eq!(
            r,
            Some(Request {
                index: 21,
                src: Src::Peer(0),
                need: Need::Prefetch
            })
        );
    }

    #[test]
    fn prefetch_from_host_no_direct_peer() {
        let relayed = bm(40, [30]);
        let mine = bm(40, (0..40).filter(|&i| i != 30));
        let r = run(&mine, &[], &[], 0, &[peer(&relayed, false, 0)]);
        assert_eq!(
            r,
            Some(Request {
                index: 30,
                src: Src::Host,
                need: Need::PrefetchNoDirectPeer
            })
        );

        let mine = bm(40, (0..40).filter(|&i| i != 31));
        let r = run(&mine, &[], &[], 0, &[peer(&relayed, false, 0)]);
        assert_eq!(
            r,
            Some(Request {
                index: 31,
                src: Src::Host,
                need: Need::Prefetch
            })
        );
    }

    #[test]
    fn refused_piece_skipped() {
        let mine = bm(40, (0..40).filter(|&i| i != 20));
        assert_eq!(run(&mine, &[], &[20], 0, &[]), None);
    }

    #[test]
    fn respects_slots() {
        let all = Bitmap::full(40);
        let r = run(&Bitmap::empty(40), &[], &[], 4, &[peer(&all, true, 4)]);
        assert_eq!(r, None);
    }

    #[test]
    fn urgent_skips_piece_without_source() {
        // Piece 1 has no source (host full, no peer owns it); piece 2 is available from a peer.
        let mine = bm(40, (3..40).chain([0]));
        let only2 = bm(40, [2]);
        let r = run(&mine, &[], &[], 4, &[peer(&only2, true, 0)]);
        assert_eq!(r.map(|r| r.index), Some(2));
    }

    #[test]
    fn unsourced_urgent_piece_blocks_prefetch() {
        // Piece 1 is urgent without a source; piece 20 has a source but must wait.
        let mine = bm(40, (0..40).filter(|&i| i != 1 && i != 20));
        let only20 = bm(40, [20]);
        let r = run(&mine, &[], &[], 4, &[peer(&only20, true, 0)]);
        assert_eq!(r, None);
    }

    fn view<'a>(
        mine: &'a Bitmap,
        play: u32,
        host_open: usize,
        peers: &'a [PeerView<'a>],
    ) -> View<'a> {
        static EMPTY: std::sync::LazyLock<HashSet<u32>> = std::sync::LazyLock::new(HashSet::new);
        View {
            mine,
            in_flight: &EMPTY,
            host_refused: &EMPTY,
            play,
            host_open,
            peers,
            salt: 7,
        }
    }

    #[test]
    fn urgent_prefetch_escalates_to_other_direct_peer() {
        let (mine, all) = (Bitmap::empty(40), Bitmap::full(40));
        let peers = [peer(&all, true, 1), peer(&all, true, 0)];
        let r = escalate(&view(&mine, 10, 4, &peers), 12, Some(0));
        assert_eq!(
            r,
            Some(Request {
                index: 12,
                src: Src::Peer(1),
                need: Need::Playback
            })
        );
    }

    #[test]
    fn urgent_prefetch_escalates_to_host_even_when_host_is_busy() {
        let (mine, all) = (Bitmap::empty(40), Bitmap::full(40));
        let peers = [peer(&all, true, 1), peer(&all, true, MAX_PER_SOURCE)];
        let r = escalate(&view(&mine, 10, MAX_PER_SOURCE, &peers), 12, Some(0));
        assert_eq!(
            r,
            Some(Request {
                index: 12,
                src: Src::Host,
                need: Need::Playback
            })
        );
        // A prefetch already waiting at the host goes to the host again, as playback.
        let r = escalate(&view(&mine, 10, MAX_PER_SOURCE, &[]), 12, None);
        assert_eq!(r.map(|r| r.src), Some(Src::Host));
    }

    #[test]
    fn prefetch_outside_urgent_window_is_not_escalated() {
        let mine = Bitmap::empty(40);
        assert_eq!(escalate(&view(&mine, 10, 0, &[]), 9, None), None);
        assert_eq!(escalate(&view(&mine, 10, 0, &[]), 26, None), None);
        assert_eq!(escalate(&view(&mine, u32::MAX, 0, &[]), 12, None), None);
        let have = bm(40, [12]);
        assert_eq!(escalate(&view(&have, 10, 0, &[]), 12, None), None);
    }

    #[test]
    fn foreign_bitmap_length_does_not_panic() {
        let short = Bitmap::full(3);
        let r = run(&Bitmap::empty(40), &[], &[], 0, &[peer(&short, true, 0)]);
        assert_eq!(r.map(|r| r.index), Some(0));
    }
}
