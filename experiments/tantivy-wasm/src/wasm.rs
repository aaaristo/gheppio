//! What JavaScript can call. All input and output happens on the JavaScript side.
use crate::{pack::*, search::Search};
use tantivy::{directory::RamDirectory, Index};
use wasm_bindgen::prelude::*;

fn js(e: impl std::fmt::Display) -> JsError { JsError::new(&e.to_string()) }

#[wasm_bindgen]
pub struct Built(Index, RamDirectory);
#[wasm_bindgen]
impl Built {
    pub fn pack(&self) -> Result<Vec<u8>, JsError> { pack(&self.0, &self.1).map_err(js) }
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
    pub fn add(&mut self, pack: Vec<u8>) { self.0.push(pack) }
    pub fn run(self) -> Result<Built, JsError> { crate::merge(self.0).map(|(a, b)| Built(a, b)).map_err(js) }
}

#[wasm_bindgen]
pub struct Searching { query: String, dirs: Vec<PackDirectory>, search: Option<Search> }
#[wasm_bindgen]
impl Searching {
    #[wasm_bindgen(constructor)]
    pub fn new(query: String) -> Searching { Searching { query, dirs: vec![], search: None } }
    /// `tail`: the end of the pack, at least the whole footer.
    pub fn add(&mut self, pack_len: usize, tail: &[u8]) -> Result<(), JsError> {
        let n = footer_len(tail);
        if n > tail.len() { return Err(js("footer longer than the bytes given")); }
        self.dirs.push(PackDirectory::from_footer(pack_len, &tail[tail.len() - n..]).map_err(js)?);
        Ok(())
    }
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
