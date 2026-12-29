//! Files with vectors and with the texts that wait for them (DESIGN.md, section 12).

use std::collections::BTreeMap;
use std::ops::Range;

use rondine::{Error, Result};
use sha2::{Digest, Sha256};

pub const DIMENSIONS: usize = 384;
/// Scale and document number, then the numbers.
pub const ROW: usize = 8 + DIMENSIONS;
/// What searches don't need: document number, hash of the text, flags.
pub const TAIL: usize = 4 + 16 + 1;
/// An entry of a texts file: document number, hash, where the text starts and ends.
pub const TEXT_ENTRY: usize = 4 + 16 + 8;

/// The model reads less than this of nearly every text.
const MAX_TEXT: usize = 8 << 10;

/// Which text a vector belongs to.
pub type Hash = [u8; 16];

const CUT: u8 = 1;
const FAILED: u8 = 2;

/// A vector with 8-bit numbers.
#[derive(Debug, Clone, PartialEq)]
pub struct Vector {
    scale: f32,
    values: Vec<u8>,
    flags: u8,
}

impl Vector {
    /// `cut`: the text was longer than the model can read.
    pub fn new(v: &[f32], cut: bool) -> Self {
        let max = v.iter().fold(0f32, |m, x| m.max(x.abs())).max(f32::MIN_POSITIVE);
        let mut values: Vec<u8> = v.iter().map(|x| (x * (127.0 / max)).round_ties_even() as i8 as u8).collect();
        values.resize(DIMENSIONS, 0);
        Vector { scale: max / 127.0, values, flags: if cut { CUT } else { 0 } }
    }

    /// For a text that the model can't read. No search finds it.
    pub fn failed() -> Self {
        Vector { scale: 0.0, values: vec![0; DIMENSIONS], flags: FAILED }
    }
}

/// The vector of a query, with more precise numbers.
pub struct Query {
    scale: f32,
    values: Vec<i16>,
}

impl Query {
    pub fn new(v: &[f32]) -> Self {
        // the sum of 384 products of 32767 * 127 fits in an i32
        let max = v.iter().fold(0f32, |m, x| m.max(x.abs())).max(f32::MIN_POSITIVE);
        let mut values: Vec<i16> = v.iter().map(|x| (x * (32767.0 / max)).round_ties_even() as i16).collect();
        values.resize(DIMENSIONS, 0);
        Query { scale: max / 32767.0, values }
    }

    /// Calls `f` with the document number and similarity of every vector in `rows`.
    pub fn compare(&self, rows: &[u8], mut f: impl FnMut(u32, f32)) {
        for row in rows.as_chunks::<ROW>().0 {
            let scale = f32::from_le_bytes([row[0], row[1], row[2], row[3]]);
            if scale > 0.0 {
                let sum = gheppio_embed::dot_bytes(&self.values, &row[8..]);
                f(u32::from_le_bytes([row[4], row[5], row[6], row[7]]), sum as f32 * (scale * self.scale));
            }
        }
    }
}

/// What the end of a part says about one vector.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tail {
    pub doc: u32,
    pub hash: Hash,
    flags: u8,
}

pub fn tails(bytes: &[u8]) -> Vec<Tail> {
    let tail = |b: &[u8; TAIL]| Tail { doc: number(&b[..4]), hash: b[4..20].try_into().expect("16 bytes"), flags: b[20] };
    bytes.as_chunks().0.iter().map(tail).collect()
}

fn number(b: &[u8]) -> u32 {
    u32::from_le_bytes(b.try_into().expect("4 bytes"))
}

/// Vectors of one segment: all rows, then all tails, both by document number.
#[derive(Default)]
pub struct Vectors(BTreeMap<u32, (Hash, Vector)>);

/// How many vectors a part has, how many of a text that was cut, and how many of one that failed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Counts {
    pub all: u32,
    pub cut: u32,
    pub failed: u32,
}

impl Vectors {
    pub fn insert(&mut self, doc: u32, hash: Hash, v: Vector) {
        self.0.insert(doc, (hash, v));
    }

    pub fn len(&self) -> u32 {
        self.0.len() as u32
    }

    pub fn contains(&self, doc: u32) -> bool {
        self.0.contains_key(&doc)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Adds a part of `count` vectors, with new document numbers. Those without one are left out.
    pub fn extend(&mut self, bytes: &[u8], count: u32, new: impl Fn(u32) -> Option<u32>) -> Result<()> {
        if bytes.len() as u64 != part_size(count) {
            return Err(Error::internal("a vectors file has the wrong size"));
        }
        let (rows, ends) = bytes.split_at(count as usize * ROW);
        for (row, t) in rows.as_chunks::<ROW>().0.iter().zip(tails(ends)) {
            if let Some(doc) = new(t.doc) {
                self.insert(doc, t.hash, read_row(row, t));
            }
        }
        Ok(())
    }

    pub fn write(&self, out: &mut Vec<u8>) -> Counts {
        for (doc, (_, v)) in &self.0 {
            out.extend(v.scale.to_le_bytes());
            out.extend(doc.to_le_bytes());
            out.extend(&v.values);
        }
        for (doc, (hash, v)) in &self.0 {
            out.extend(doc.to_le_bytes());
            out.extend(hash);
            out.push(v.flags);
        }
        let with = |f: u8| self.0.values().filter(|(_, v)| v.flags & f != 0).count() as u32;
        Counts { all: self.0.len() as u32, cut: with(CUT), failed: with(FAILED) }
    }
}

/// One vector of a part, and what its tail says.
pub fn read_row(row: &[u8; ROW], t: Tail) -> Vector {
    Vector { scale: f32::from_le_bytes([row[0], row[1], row[2], row[3]]), values: row[8..].to_vec(), flags: t.flags }
}

pub fn part_size(count: u32) -> u64 {
    count as u64 * (ROW + TAIL) as u64
}

/// The text for the model, and its hash. `None` if there is nothing to read.
pub fn cut(text: &str) -> Option<(Hash, &str)> {
    let mut end = text.len().min(MAX_TEXT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let text = text[..end].trim();
    (!text.is_empty()).then(|| (Sha256::digest(text)[..16].try_into().expect("16 bytes"), text))
}

/// A text in a texts file.
#[derive(Debug, Clone, PartialEq)]
pub struct Text {
    pub doc: u32,
    pub hash: Hash,
    /// Where it is in the file.
    pub at: Range<u64>,
}

/// Makes a texts file: a list of all texts, then the texts.
pub fn write_texts<'a>(texts: impl Iterator<Item = (u32, Hash, &'a [u8])> + Clone) -> Vec<u8> {
    let mut at = (texts.clone().count() * TEXT_ENTRY) as u32;
    let mut out = vec![];
    for (doc, hash, text) in texts.clone() {
        out.extend(doc.to_le_bytes());
        out.extend(hash);
        out.extend(at.to_le_bytes());
        at += text.len() as u32;
        out.extend(at.to_le_bytes());
    }
    texts.for_each(|(_, _, text)| out.extend_from_slice(text));
    out
}

/// Reads the list at the start of a texts file.
pub fn read_texts(list: &[u8]) -> Vec<Text> {
    let entry = |b: &[u8; TEXT_ENTRY]| Text {
        doc: number(&b[..4]),
        hash: b[4..20].try_into().expect("16 bytes"),
        at: number(&b[20..24]) as u64..number(&b[24..]) as u64,
    };
    list.as_chunks().0.iter().map(entry).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_keep_what_they_get() {
        let vector = |n: usize| Vector::new(&(0..DIMENSIONS).map(|i| ((i * n) as f32).sin()).collect::<Vec<_>>(), n == 3);
        let mut v = Vectors::default();
        for doc in [7, 2, 9] {
            v.insert(doc, [doc as u8; 16], vector(doc as usize));
        }
        v.insert(3, [3; 16], vector(3));
        v.insert(4, [4; 16], Vector::failed());
        let mut bytes = vec![];
        assert_eq!(v.write(&mut bytes), Counts { all: 5, cut: 1, failed: 1 });
        assert_eq!(bytes.len() as u64, part_size(5));
        let mut moved = Vectors::default();
        moved.extend(&bytes, 5, |doc| (doc != 7).then_some(doc + 10)).unwrap();
        assert_eq!(moved.0.keys().copied().collect::<Vec<_>>(), [12, 13, 14, 19]);
        assert_eq!(moved.0[&19], v.0[&9]);
        assert!(moved.extend(&bytes[1..], 5, Some).is_err());

        // each is nearest to itself, and the failed one isn't there
        for doc in [2usize, 3, 7, 9] {
            let q = Query::new(&(0..DIMENSIONS).map(|i| ((i * doc) as f32).sin()).collect::<Vec<_>>());
            let mut all = vec![];
            q.compare(&bytes[..5 * ROW], |d, score| all.push((score, d)));
            assert_eq!(all.len(), 4);
            assert_eq!(all.iter().max_by(|a, b| a.0.total_cmp(&b.0)).unwrap().1, doc as u32);
        }
    }

    #[test]
    fn similarity_is_nearly_exact() {
        let v = |seed: f32| -> Vec<f32> {
            let v: Vec<f32> = (0..DIMENSIONS).map(|i| (i as f32 * seed).sin() + 0.3).collect();
            let length = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            v.iter().map(|x| x / length).collect()
        };
        for (a, b) in [(1.0, 1.0), (1.0, 2.0), (0.7, 0.71)] {
            let (a, b) = (v(a), v(b));
            let exact: f32 = a.iter().zip(&b).map(|(a, b)| a * b).sum();
            let (mut all, mut bytes) = (Vectors::default(), vec![]);
            all.insert(0, [0; 16], Vector::new(&b, false));
            all.write(&mut bytes);
            Query::new(&a).compare(&bytes[..ROW], |_, score| assert!((score - exact).abs() < 0.002, "{score} {exact}"));
        }
    }

    #[test]
    fn texts() {
        assert_eq!(cut(" \n"), None);
        assert_eq!(cut(" a b ").unwrap().1, "a b");
        assert_ne!(cut("a").unwrap().0, cut("b").unwrap().0);
        let long = "è".repeat(MAX_TEXT);
        assert_eq!(cut(&format!("a{long}")).unwrap().1.len(), MAX_TEXT - 1);
        let file = write_texts([(3, [1; 16], &b"one"[..]), (5, [2; 16], b"three")].into_iter());
        let list = read_texts(&file[..2 * TEXT_ENTRY]);
        assert_eq!((list[1].doc, list[1].hash), (5, [2; 16]));
        assert_eq!(file[list[1].at.start as usize..list[1].at.end as usize], *b"three");
        assert_eq!(list[1].at.end as usize, file.len());
    }
}
