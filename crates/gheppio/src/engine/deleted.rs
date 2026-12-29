//! Which documents of a segment are no longer valid, by their number in the segment.

use rondine::{Error, Result};
use tantivy::directory::OwnedBytes;
use tantivy::fastfield::AliveBitSet;

/// One bit per document. The file is the bits as little-endian `u64`s.
#[derive(Debug, Clone, PartialEq)]
pub struct Deleted {
    bits: Vec<u64>,
    documents: u32,
}

impl Deleted {
    pub fn none(documents: u32) -> Self {
        Deleted { bits: vec![0; documents.div_ceil(64) as usize], documents }
    }

    pub fn all(documents: u32) -> Self {
        let mut out = Self::none(documents);
        (0..documents).for_each(|d| out.insert(d));
        out
    }

    /// Size of the file for a segment with this many documents.
    pub fn file_size(documents: u32) -> u64 {
        documents.div_ceil(64) as u64 * 8
    }

    pub fn from_bytes(documents: u32, bytes: &[u8]) -> Result<Self> {
        if bytes.len() as u64 != Self::file_size(documents) {
            return Err(Error::internal("a deletes file has the wrong size"));
        }
        let bits = bytes.as_chunks().0.iter().map(|c| u64::from_le_bytes(*c)).collect();
        Ok(Deleted { bits, documents })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        self.bits.iter().flat_map(|b| b.to_le_bytes()).collect()
    }

    pub fn contains(&self, doc: u32) -> bool {
        self.bits[doc as usize / 64] >> (doc % 64) & 1 == 1
    }

    pub fn insert(&mut self, doc: u32) {
        self.bits[doc as usize / 64] |= 1 << (doc % 64);
    }

    pub fn remove(&mut self, doc: u32) {
        self.bits[doc as usize / 64] &= !(1 << (doc % 64));
    }

    /// The numbers that the remaining documents get in a merge, starting from `first`.
    pub fn numbers_after(&self, first: u32) -> Vec<Option<u32>> {
        let mut next = first;
        let number = |doc| {
            (!self.contains(doc)).then(|| {
                next += 1;
                next - 1
            })
        };
        (0..self.documents).map(number).collect()
    }

    pub fn count(&self) -> u32 {
        self.bits.iter().map(|b| b.count_ones()).sum()
    }

    pub(super) fn alive(&self) -> AliveBitSet {
        let mut out = self.documents.to_le_bytes().to_vec();
        for (i, b) in self.bits.iter().enumerate() {
            let used = match self.documents as usize - i * 64 {
                n @ 0..64 => (1u64 << n) - 1,
                _ => u64::MAX,
            };
            out.extend((!b & used).to_le_bytes());
        }
        AliveBitSet::open(OwnedBytes::new(out))
    }
}

/// After a merge: which documents of the result were deleted while it ran. Takes, for each input
/// in order, what was deleted when the merge started and what is now.
pub fn deleted_since(inputs: &[(Deleted, Deleted)]) -> Deleted {
    // a merge keeps the order of the documents and leaves out the deleted ones
    let kept = inputs.iter().map(|(then, _)| then.documents - then.count()).sum();
    let mut out = Deleted::none(kept);
    let mut next = 0;
    for (then, now) in inputs {
        for doc in (0..then.documents).filter(|d| !then.contains(*d)) {
            if now.contains(doc) {
                out.insert(next);
            }
            next += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(n: u32, l: &[u32]) -> Deleted {
        let mut d = Deleted::none(n);
        l.iter().for_each(|i| d.insert(*i));
        d
    }

    #[test]
    fn files_and_bitsets() {
        for n in [1, 63, 64, 65, 200] {
            let d = set(n, &[0, n / 2, n - 1]);
            assert_eq!(Deleted::from_bytes(n, &d.to_bytes()).unwrap(), d);
            assert_eq!(d.to_bytes().len() as u64, Deleted::file_size(n));
            let alive: Vec<u32> = d.alive().iter_alive().collect();
            assert_eq!(alive, (0..n).filter(|i| ![0, n / 2, n - 1].contains(i)).collect::<Vec<_>>());
            assert_eq!(d.alive().num_alive_docs() as u32, n - d.count());
        }
        assert!(Deleted::from_bytes(65, &[0; 8]).is_err());
    }

    #[test]
    fn deletes_during_a_merge_move_along() {
        // a0 a1 a2 a3 | b0 b1 b2, merged without a1 and b0: a0 a2 a3 b1 b2
        let inputs = [(set(4, &[1]), set(4, &[1, 2])), (set(3, &[0]), set(3, &[0, 2]))];
        assert_eq!(deleted_since(&inputs), set(5, &[1, 4]));
    }
}
