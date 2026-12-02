use serde::{Deserialize, Serialize};

pub const PIECE_SIZE: u64 = 1 << 20;

pub fn piece_count(size: u64) -> u32 {
    size.div_ceil(PIECE_SIZE) as u32
}

/// `(offset, len)` of piece `index` in a file of `size` bytes.
pub fn piece_span(size: u64, index: u32) -> (u64, u64) {
    let offset = u64::from(index) * PIECE_SIZE;
    (offset, PIECE_SIZE.min(size - offset))
}

pub fn piece_at(offset: u64) -> u32 {
    (offset / PIECE_SIZE) as u32
}

/// Which pieces of a file are present.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Bitmap {
    len: u32,
    bits: Vec<u8>,
}

impl Bitmap {
    pub fn empty(len: u32) -> Self {
        Self {
            len,
            bits: vec![0; (len as usize).div_ceil(8)],
        }
    }

    pub fn full(len: u32) -> Self {
        let mut b = Self::empty(len);
        (0..len).for_each(|i| b.set(i));
        b
    }

    pub fn has(&self, i: u32) -> bool {
        i < self.len && self.bits[(i / 8) as usize] & (1 << (i % 8)) != 0
    }

    pub fn set(&mut self, i: u32) {
        assert!(i < self.len, "piece index out of range");
        self.bits[(i / 8) as usize] |= 1 << (i % 8);
    }

    pub fn count(&self) -> u32 {
        self.bits.iter().map(|b| b.count_ones()).sum()
    }

    pub fn len(&self) -> u32 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn is_complete(&self) -> bool {
        self.count() == self.len
    }

    /// Floor percentage; 100 only when complete.
    pub fn percent(&self) -> u8 {
        if self.len == 0 {
            return 100;
        }
        (u64::from(self.count()) * 100 / u64::from(self.len)) as u8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn math() {
        assert_eq!(piece_count(0), 0);
        assert_eq!(piece_count(1), 1);
        assert_eq!(piece_count(PIECE_SIZE), 1);
        assert_eq!(piece_count(PIECE_SIZE + 1), 2);
        assert_eq!(piece_span(PIECE_SIZE + 10, 1), (PIECE_SIZE, 10));
        assert_eq!(piece_span(3 * PIECE_SIZE, 2), (2 * PIECE_SIZE, PIECE_SIZE));
        assert_eq!(piece_at(PIECE_SIZE - 1), 0);
        assert_eq!(piece_at(PIECE_SIZE), 1);
    }

    #[test]
    fn bitmap() {
        let mut b = Bitmap::empty(10);
        assert!(!b.has(9));
        b.set(9);
        b.set(9);
        assert!(b.has(9));
        assert_eq!(b.count(), 1);
        assert_eq!(b.percent(), 10);
        assert!(Bitmap::full(10).is_complete());
        assert_eq!(Bitmap::full(10).count(), 10);
        assert_eq!(Bitmap::empty(0).percent(), 100);
        let wire = postcard::to_allocvec(&b).unwrap();
        assert_eq!(postcard::from_bytes::<Bitmap>(&wire).unwrap(), b);
    }
}
