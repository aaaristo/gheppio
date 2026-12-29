//! Tantivy (from step 0) and the embedding model in one WebAssembly module.
pub use tantivy_wasm_experiment as text;
use wasm_bindgen::prelude::*;

#[cfg(feature = "model")]
mod model {
    use super::*;
    use gheppio_embed::{Kind, Model, Rows, Tokens};
    fn js(e: impl std::fmt::Display) -> JsError { JsError::new(&e.to_string()) }

    /// Bytes to read for this many words in memory.
    #[wasm_bindgen]
    pub fn model_len(header: &[u8], words: u32) -> Result<f64, JsError> { Model::len_with(header, words).map(|n| n as f64).map_err(js) }

    /// One buffer, filled in parts.
    #[wasm_bindgen]
    pub struct Loading(Vec<u8>);
    #[wasm_bindgen]
    impl Loading {
        #[wasm_bindgen(constructor)]
        pub fn new(len: usize) -> Loading { Loading(vec![0; len]) }
        pub fn part(&mut self, at: usize, bytes: &[u8]) { self.0[at..at + bytes.len()].copy_from_slice(bytes) }
        pub fn finish(self) -> Result<Embedder, JsError> { Ok(Embedder { model: Model::new(self.0).map_err(js)?, text: None, rows: Rows::new() }) }
    }

    #[wasm_bindgen]
    pub struct Embedder { model: Model, text: Option<Tokens>, rows: Rows }
    #[wasm_bindgen]
    impl Embedder {
        /// JSON: `[[id, start, end]]` of the words to supply.
        pub fn start(&mut self, text: &str, query: bool) -> String {
            let t = self.model.tokens(text, if query { Kind::Query } else { Kind::Passage });
            let m: Vec<_> = self.model.missing(&t).into_iter().map(|(id, r)| (id, r.start, r.end)).collect();
            (self.text, self.rows) = (Some(t), Rows::new());
            serde_json::json!(m).to_string()
        }
        pub fn tokens(&self) -> usize { self.text.as_ref().map_or(0, |t| t.ids.len()) }
        pub fn supply(&mut self, id: u32, bytes: &[u8]) { self.rows.insert(id, bytes.to_vec()); }
        pub fn run(&self) -> Result<Vec<f32>, JsError> { self.model.embed(self.text.as_ref().ok_or_else(|| js("no text"))?, &self.rows).map_err(js) }
    }
}

/// 8-bit vectors, to time comparing with all of them.
#[wasm_bindgen]
pub struct Vectors(Vec<i8>);
#[wasm_bindgen]
impl Vectors {
    #[wasm_bindgen(constructor)]
    pub fn new(count: usize) -> Vectors {
        let mut s = 1u64;
        Vectors((0..count * 384).map(|_| { s = s.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (s >> 56) as i8 / 4 }).collect())
    }
    /// The best score, to keep the compiler from leaving the work out.
    #[target_feature(enable = "simd128")]
    pub fn best(&self, query: &[i8]) -> i32 {
        use core::arch::wasm32::*;
        let mut best = i32::MIN;
        for v in self.0.as_chunks::<384>().0 {
            let mut sum = i32x4_splat(0);
            for (a, b) in v.as_chunks::<16>().0.iter().zip(query.as_chunks::<16>().0) {
                // SAFETY: 16 bytes each, and loading needs no alignment
                let (a, b) = unsafe { (v128_load(a.as_ptr().cast()), v128_load(b.as_ptr().cast())) };
                sum = i32x4_add(sum, i32x4_dot_i16x8(i16x8_extend_low_i8x16(a), i16x8_extend_low_i8x16(b)));
                sum = i32x4_add(sum, i32x4_dot_i16x8(i16x8_extend_high_i8x16(a), i16x8_extend_high_i8x16(b)));
            }
            best = best.max(i32x4_extract_lane::<0>(sum) + i32x4_extract_lane::<1>(sum) + i32x4_extract_lane::<2>(sum) + i32x4_extract_lane::<3>(sum));
        }
        best
    }
}
