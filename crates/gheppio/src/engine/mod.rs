//! Tantivy without threads, blocking reads or files. Everything here is ordinary computation, so
//! that it behaves the same on every target, including WebAssembly.

mod document;
mod pack;
mod query;
mod schema;
mod search;
mod text;

pub use document::Document;
pub use pack::{PackDirectory, BLOCK};
pub use schema::{FieldType, IndexSchema};
pub use search::{Hit, Search, SearchRequest};
pub use text::TEXT_RULES;

use rondine::{Error, Result};
use tantivy::directory::RamDirectory;
use tantivy::{Index, IndexSettings};

/// Memory for the term table while building; the smallest that Tantivy's own writer accepts.
const BUILD_BUDGET: usize = 15_000_000;

pub(crate) fn internal(e: tantivy::TantivyError) -> Error {
    Error::internal(format!("tantivy: {e}"))
}

/// A finished segment file.
pub struct Segment {
    pub bytes: Vec<u8>,
    /// Length of the footer at its end.
    pub footer: usize,
    pub documents: u32,
}

/// Builds one segment. The documents must have different ids.
pub fn build(schema: &IndexSchema, documents: &[&Document]) -> Result<Segment> {
    let compiled = schema.compile()?;
    let ram = RamDirectory::create();
    let mut writer = Index::builder()
        .schema(compiled.tantivy.clone())
        .tokenizers(compiled.tokenizers.clone())
        // the default compresses stored fields on a thread of its own
        .settings(IndexSettings { docstore_compress_dedicated_thread: false, ..Default::default() })
        .single_segment_index_writer(ram.clone(), BUILD_BUDGET)
        .map_err(internal)?;
    // In `id` order, because Tantivy orders equal scores by position in the segment.
    let mut sorted = documents.to_vec();
    sorted.sort_by(|a, b| a.id.cmp(&b.id));
    for d in &sorted {
        writer.add_document(d.to_tantivy(&compiled)?).map_err(internal)?;
    }
    let index = writer.finalize().map_err(internal)?;
    let (bytes, footer) = pack::pack(&index, &ram)?;
    Ok(Segment { bytes, footer, documents: sorted.len() as u32 })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;
    use tantivy::collector::TopDocs;
    use tantivy::schema::Value;
    use tantivy::TantivyDocument;

    use super::*;

    fn schema() -> IndexSchema {
        serde_json::from_value(json!({ "fields": {
            "title": { "type": "text", "boost": 2 }, "body": { "type": "text" }, "owner": { "type": "keyword" }
        } }))
        .unwrap()
    }

    fn documents(n: usize) -> Vec<Document> {
        let mut seed = 1u64;
        let mut word = |common: bool| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let r = (seed >> 33) as f64 / (1u64 << 31) as f64;
            format!("w{}", (r.powi(if common { 6 } else { 3 }) * 20_000.0) as u32)
        };
        (0..n)
            .map(|i| {
                let title: Vec<_> = (0..4).map(|_| word(true)).collect();
                let body: Vec<_> = (0..60).map(|j| word(j % 2 == 0)).collect();
                serde_json::from_value(json!({
                    "id": format!("d{i:06}"), "title": title.join(" "), "body": body.join(" "), "owner": format!("o{}", i % 7)
                }))
                .unwrap()
            })
            .collect()
    }

    /// Segments of many blocks, read through the block cache, against Tantivy on its own.
    #[test]
    fn fetching_only_what_is_missing_changes_nothing() {
        let (schema, documents) = (schema(), documents(9_000));
        let packed: Vec<_> = documents.chunks(3_000).map(|c| build(&schema, &c.iter().collect::<Vec<_>>()).unwrap()).collect();

        let compiled = schema.compile().unwrap();
        let mut writer = Index::builder()
            .schema(compiled.tantivy.clone())
            .tokenizers(compiled.tokenizers.clone())
            .single_segment_index_writer(RamDirectory::create(), BUILD_BUDGET)
            .unwrap();
        for d in &documents {
            writer.add_document(d.to_tantivy(&compiled).unwrap()).unwrap();
        }
        let plain = writer.finalize().unwrap().reader().unwrap().searcher();

        let (mut hits, mut fetches) = (0, 0);
        for query in ["w0", "w1 w300 w4000", "\"w0 w1\"", "\"w0 w0\" w17", "w1 -w0", "w1 -\"w0 w1\"", "w199*", "title:w2 body:w9000", "", "-w0", "nothing"] {
            for filter in [None, Some("o3")] {
                let filter: BTreeMap<_, _> = filter.map(|o| ("owner".to_string(), o.to_string())).into_iter().collect();
                let request = SearchRequest { query: query.into(), filter: filter.clone(), limit: Some(20), at_least: None };
                let mut search = Search::new(&schema, &request).unwrap();
                for p in &packed {
                    search.add(PackDirectory::from_footer(p.bytes.len(), &p.bytes[p.bytes.len() - p.footer..]).unwrap());
                }
                let mut rounds = 0;
                let found = loop {
                    if let Some(hits) = search.run().unwrap() {
                        break hits;
                    }
                    let missing = search.take_missing();
                    assert!(!missing.is_empty(), "{query}: stuck");
                    for (i, r) in missing {
                        fetches += 1;
                        search.supply(i, r.start, &packed[i].bytes[r]);
                    }
                    rounds += 1;
                };
                assert!(rounds <= 4, "{query}: {rounds} rounds");

                let plan = query::Plan::new(&compiled, query, &filter).unwrap();
                let mut words = query::Expansions::new();
                for p in plan.prefixes() {
                    let all = documents.iter().flat_map(|d| {
                        let name = if p.field == compiled.fields["title"].0 { "title" } else { "body" };
                        d.fields[name].as_str().unwrap().split(' ')
                    });
                    words.insert(p.clone(), all.filter(|w| w.starts_with(&p.start)).map(str::to_string).collect());
                }
                let expected: Vec<_> = plain
                    .search(&*plan.query(&words), &TopDocs::with_limit(20).order_by_score())
                    .unwrap()
                    .into_iter()
                    .map(|(score, a)| {
                        let d: TantivyDocument = plain.doc(a).unwrap();
                        (d.get_first(compiled.id).unwrap().as_str().unwrap().to_string(), score)
                    })
                    .collect();
                let found: Vec<_> = found.into_iter().map(|h| (h.id, h.score)).collect();
                assert_eq!(found, expected, "{query}");
                hits += found.len();
            }
        }
        assert!(hits > 200 && fetches > 100, "the test does too little: {hits} hits, {fetches} fetches");
    }

    #[test]
    fn damaged_files_are_errors() {
        let docs = documents(50);
        let s = build(&schema(), &docs.iter().collect::<Vec<_>>()).unwrap();
        let footer = &s.bytes[s.bytes.len() - s.footer..];
        assert!(PackDirectory::from_footer(s.bytes.len(), footer).is_ok());
        for bad in [&footer[1..], &footer[..footer.len() - 1], &footer[..3], &[]] {
            assert!(PackDirectory::from_footer(s.bytes.len(), bad).is_err());
        }
        assert!(PackDirectory::from_footer(10, footer).is_err());
    }
}
