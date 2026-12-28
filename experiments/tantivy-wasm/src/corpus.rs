//! Made-up documents, the same for the same number on every target. Word frequencies follow
//! Zipf's law, as in real text.

pub struct Doc { pub id: String, pub title: String, pub body: String, pub owner: String }

const VOCABULARY: usize = 60_000;
pub struct Corpus { cumulative: Vec<u64> }

fn next(s: &mut u64) -> u64 {
    // splitmix64
    *s = s.wrapping_add(0x9E3779B97F4A7C15);
    let mut z = *s;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
    z ^ (z >> 31)
}

/// The word of a rank: rank 0 is the most frequent.
pub fn word(rank: usize) -> String {
    const C: &[u8] = b"bcdfgklmnprtvz";
    const V: &[u8] = b"aeiou";
    let mut n = rank;
    let mut w = String::new();
    loop {
        w.push(C[n % 14] as char);
        n /= 14;
        w.push(V[n % 5] as char);
        n /= 5;
        if n == 0 { break; }
    }
    w.push('k'); // no ending that the stemmer would strip
    w
}

impl Corpus {
    pub fn new() -> Self {
        let mut sum = 0;
        // integers only, so that every target draws the same words
        let cumulative = (1..=VOCABULARY as u64).map(|r| { sum += 1_000_000_000 / r; sum }).collect();
        Corpus { cumulative }
    }
    fn words(&self, s: &mut u64, n: usize) -> String {
        let total = *self.cumulative.last().unwrap();
        let mut out = String::new();
        for i in 0..n {
            if i > 0 { out.push(' '); }
            let x = next(s) % total;
            out.push_str(&word(self.cumulative.partition_point(|c| *c <= x)));
        }
        out
    }
    pub fn doc(&self, n: u32) -> Doc {
        let mut s = (n as u64 + 1).wrapping_mul(0xD1B54A32D192ED03);
        let title = self.words(&mut s, 6);
        let len = 60 + (next(&mut s) % 240) as usize;
        Doc { id: format!("n{n}"), title, body: self.words(&mut s, len), owner: format!("owner{}", n % 10) }
    }
}
