//! What JavaScript can call. All input and output happens on the JavaScript side.
use crate::{pack::*, search::Search};
use tantivy::directory::{OwnedBytes, RamDirectory};
use tantivy::Index;
use wasm_bindgen::prelude::*;

fn js(e: impl std::fmt::Display) -> JsError { JsError::new(&e.to_string()) }

#[wasm_bindgen]
pub struct Built(Index, RamDirectory);
#[wasm_bindgen]
impl Built {
    pub fn pack(self) -> Result<Packed, JsError> { pack(&self.0, &self.1).map(Packed).map_err(js) }
}

/// A finished file, handed over in small chunks.
#[wasm_bindgen]
pub struct Packed(Vec<OwnedBytes>);
#[wasm_bindgen]
impl Packed {
    pub fn size(&self) -> usize { self.0.iter().map(|p| p.len()).sum() }
    pub fn footer(&self) -> usize { self.0.last().map_or(0, |p| p.len()) }
    /// The next chunk; empty at the end. Finished pieces are released.
    pub fn next(&mut self) -> Vec<u8> {
        while self.0.first().is_some_and(|p| p.is_empty()) { self.0.remove(0); }
        let Some(p) = self.0.first_mut() else { return vec![] };
        let n = p.len().min(1 << 20);
        let out = p[..n].to_vec();
        p.advance(n);
        out
    }
}

#[wasm_bindgen]
pub fn build(from: u32, to: u32) -> Result<Built, JsError> { crate::build(from, to).map(|(a, b)| Built(a, b)).map_err(js) }

#[wasm_bindgen]
#[derive(Default)]
pub struct Merge(Vec<Vec<u8>>);
#[wasm_bindgen]
impl Merge {
    #[wasm_bindgen(constructor)]
    pub fn new() -> Merge { Merge::default() }
    /// Starts an input of `len` bytes; `chunk` fills it.
    pub fn start(&mut self, len: usize) { self.0.push(Vec::with_capacity(len)) }
    pub fn chunk(&mut self, bytes: &[u8]) { if let Some(l) = self.0.last_mut() { l.extend_from_slice(bytes) } }
    pub fn run(self) -> Result<Built, JsError> { crate::merge(self.0).map(|(a, b)| Built(a, b)).map_err(js) }
}

/// An open segment with its cached blocks, kept between searches.
#[wasm_bindgen]
pub struct Segment(PackDirectory);
#[wasm_bindgen]
impl Segment {
    #[wasm_bindgen(constructor)]
    pub fn new(pack_len: usize, footer: &[u8]) -> Result<Segment, JsError> {
        if footer_len(footer) != footer.len() { return Err(js("not exactly the footer")); }
        PackDirectory::from_footer(pack_len, footer).map(Segment).map_err(js)
    }
    pub fn cached(&self) -> usize { self.0.cached() }
}

#[wasm_bindgen]
pub struct Searching { query: String, dirs: Vec<PackDirectory>, search: Option<Search> }
#[wasm_bindgen]
impl Searching {
    #[wasm_bindgen(constructor)]
    pub fn new(query: String) -> Searching { Searching { query, dirs: vec![], search: None } }
    pub fn add(&mut self, s: &Segment) { self.dirs.push(s.0.clone()) }
    /// JSON: `{"hits": [[score, id]]}` or `{"missing": [[segment, start, end]]}`.
    pub fn run(&mut self) -> Result<String, JsError> {
        let dirs = &mut self.dirs;
        let s = self.search.get_or_insert_with(|| Search::new(&self.query, 10, std::mem::take(dirs)));
        Ok(match s.run().map_err(js)? {
            Some(hits) => serde_json::json!({ "hits": hits }),
            None => {
                let m: Vec<_> = s.take_missing().into_iter().map(|(i, r)| (i, r.start, r.end)).collect();
                if m.is_empty() { return Err(js("stuck")); }
                serde_json::json!({ "missing": m })
            }
        }.to_string())
    }
    pub fn supply(&self, segment: usize, start: usize, bytes: &[u8]) {
        if let Some(s) = &self.search { s.supply(segment, start, bytes) }
    }
}
