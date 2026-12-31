//! Tantivy without threads, blocking reads or files. Everything here is ordinary computation, so
//! that it behaves the same on every target, including WebAssembly.

mod deleted;
mod document;
mod pack;
mod query;
mod schema;
mod search;
mod text;
pub mod vectors;

pub use deleted::{deleted_since, Deleted};
pub use document::Document;
pub use pack::PackDirectory;
pub use schema::{FieldType, IndexSchema, Meaning};
pub use search::{find, Counts, Found, Hit, Match, Placed, Search, SearchRequest, MAX_LIMIT};
pub use text::TEXT_RULES;

use rondine::{Error, Result};
use tantivy::directory::RamDirectory;
use tantivy::indexer::merge_filtered_segments;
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
        .settings(settings())
        .single_segment_index_writer(ram.clone(), BUILD_BUDGET)
        .map_err(internal)?;
    for d in documents {
        writer.add_document(d.to_tantivy(&compiled)?).map_err(internal)?;
    }
    let index = writer.finalize().map_err(internal)?;
    let (bytes, footer) = pack::pack(index, ram)?;
    Ok(Segment { bytes, footer, documents: documents.len() as u32 })
}

fn settings() -> IndexSettings {
    // the default compresses stored fields on a thread of its own
    IndexSettings { docstore_compress_dedicated_thread: false, ..Default::default() }
}

/// A whole segment file with the length of its footer and its deleted documents.
pub type Input = (Vec<u8>, usize, Deleted);

/// Merges segments, leaving out deleted documents. At least one must be left.
pub fn merge(inputs: Vec<Input>) -> Result<Segment> {
    let (mut segments, mut alive, mut documents) = (vec![], vec![], 0);
    for (bytes, footer, deleted) in inputs {
        let index = Index::open(PackDirectory::whole(bytes, footer)?).map_err(internal)?;
        segments.extend(index.searchable_segments().map_err(internal)?);
        let set = deleted.alive();
        documents += set.num_alive_docs() as u32;
        alive.push((deleted.count() > 0).then_some(set));
    }
    let ram = RamDirectory::create();
    let index = merge_filtered_segments(&segments, settings(), alive, ram.clone()).map_err(internal)?;
    drop(segments);
    let (bytes, footer) = pack::pack(index, ram)?;
    Ok(Segment { bytes, footer, documents })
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
                let request = SearchRequest { query: query.into(), filter: filter.clone(), limit: Some(20), ..Default::default() };
                let mut search = Search::new(&schema, &request).unwrap();
                for p in &packed {
                    search.add(PackDirectory::from_footer(p.bytes.len(), &p.bytes[p.bytes.len() - p.footer..]).unwrap(), Deleted::none(p.documents));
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
                assert!(rounds <= 5, "{query}: {rounds} rounds");

                let plan = query::Plan::new(&compiled, query, &filter, false).unwrap();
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
                let found: Vec<_> = found.into_iter().map(|h| (h.hit.id, h.hit.score)).collect();
                assert_eq!(found, expected, "{query}");
                hits += found.len();
            }
        }
        assert!(hits > 200 && fetches > 100, "the test does too little: {hits} hits, {fetches} fetches");
    }

    /// Merging must give what indexing only the remaining documents gives, even for equal scores.
    #[test]
    fn a_merge_equals_a_fresh_segment() {
        let schema = schema();
        let mut documents = documents(1_200);
        // `id`s in another order than the documents, and many equal texts
        for (i, d) in documents.iter_mut().enumerate() {
            d.id = format!("d{:04}", i * 7 % 1_200);
            d.version = (i % 2 == 0).then_some(u64::MAX - i as u64);
            if i % 3 == 0 {
                d.fields = documents_with("w1 w2");
            }
        }
        let mut left = vec![];
        let mut inputs = vec![];
        for (n, chunk) in documents.chunks(400).enumerate() {
            let s = build(&schema, &chunk.iter().collect::<Vec<_>>()).unwrap();
            let mut deleted = Deleted::none(400);
            for (i, d) in chunk.iter().enumerate() {
                match n < 2 && i % 5 == n {
                    true => {
                        let dir = PackDirectory::whole(s.bytes.clone(), s.footer).unwrap();
                        let found = find(&schema, &dir, &["a none", d.id.as_str()], true).unwrap().unwrap();
                        assert_eq!(found, [Found { id: 1, doc: i as u32, version: d.version }]);
                        deleted.insert(found[0].doc);
                    }
                    false => left.push(d),
                }
            }
            inputs.push((s.bytes, s.footer, deleted));
        }
        let merged = merge(inputs).unwrap();
        let fresh = build(&schema, &left).unwrap();
        assert_eq!(merged.documents as usize, left.len());

        let search = |s: &Segment, query: &str, limit| {
            let request = SearchRequest { query: query.into(), limit: Some(limit), ..Default::default() };
            let mut search = Search::new(&schema, &request).unwrap();
            search.add(PackDirectory::whole(s.bytes.clone(), s.footer).unwrap(), Deleted::none(s.documents));
            search.run().unwrap().unwrap().into_iter().map(|p| p.hit).collect::<Vec<_>>()
        };
        for query in ["", "w1", "w1 w2", "\"w1 w2\"", "w0 w5", "w1 w199*", "owner:o1", "-w1"] {
            for limit in [1, 10, 100] {
                let (a, b) = (search(&merged, query, limit), search(&fresh, query, limit));
                assert_eq!(a, b, "{query}");
                assert_eq!(a.len(), limit, "{query}");
            }
        }
        let first: Vec<_> = search(&merged, "", 3).into_iter().map(|h| h.id).collect();
        let mut all: Vec<_> = left.iter().map(|d| d.id.clone()).collect();
        all.sort();
        assert_eq!(first, all[..3]);
    }

    /// Few `id`s are looked up one by one, many in one pass. Both must find the same, whatever is missing.
    #[test]
    fn ids_are_found_in_any_number() {
        let schema = schema();
        let mut documents = documents(2_000);
        for (i, d) in documents.iter_mut().enumerate() {
            d.id = format!("k{:05}", i * 7 % 2_000 * 3 + 300); // every third number, in another order
            d.version = (i % 2 == 0).then_some(i as u64);
        }
        let s = build(&schema, &documents.iter().collect::<Vec<_>>()).unwrap();
        let stored: BTreeMap<&str, (u32, Option<u64>)> =
            documents.iter().enumerate().map(|(i, d)| (d.id.as_str(), (i as u32, d.version))).collect();
        let (mut few, mut many, mut nothing) = (0, 0, 0);
        for step in [1, 2, 3, 7, 50, 900, 1_200, 1_500, 1_999, 2_100] {
            // from before the first to after the last, only in the middle, and outside
            for range in [0..6_800, 300..301, 300..6_300, 297..6_300, 2_000..2_900, 0..299, 6_298..7_000] {
                for versions in [false, true] {
                    let ids: Vec<String> = range.clone().step_by(step).map(|n| format!("k{n:05}")).collect();
                    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
                    let dir = PackDirectory::from_footer(s.bytes.len(), &s.bytes[s.bytes.len() - s.footer..]).unwrap();
                    let mut rounds = 0;
                    let found = loop {
                        if let Some(found) = find(&schema, &dir, &ids, versions).unwrap() {
                            break found;
                        }
                        let missing = dir.take_missing();
                        assert!(!missing.is_empty(), "stuck");
                        missing.into_iter().for_each(|r| dir.supply(r.start, &s.bytes[r]));
                        rounds += 1;
                    };
                    assert!(rounds <= 4, "{rounds} rounds");
                    let expected: Vec<_> = (ids.iter().enumerate())
                        .filter_map(|(id, text)| stored.get(text).map(|(doc, v)| Found { id, doc: *doc, version: v.filter(|_| versions) }))
                        .collect();
                    assert_eq!(found, expected, "{range:?} step {step}");
                    *(if ids.len() * search::LOOKUP_COST > 2_000 { &mut many } else { &mut few }) += found.len();
                    nothing += usize::from(found.is_empty());
                }
            }
        }
        assert!(few > 20 && many > 5_000 && nothing > 10, "the test does too little: {few} {many} {nothing}");
        assert_eq!(find(&schema, &PackDirectory::whole(s.bytes, s.footer).unwrap(), &[], true).unwrap().unwrap(), []);
    }

    fn documents_with(body: &str) -> serde_json::Map<String, serde_json::Value> {
        serde_json::from_value(json!({ "body": body })).unwrap()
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
