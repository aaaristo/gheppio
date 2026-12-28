//! Step 0 of DESIGN.md: can Tantivy build, search and merge segments without threads, blocking
//! reads or much memory? The same code runs natively (tests) and in WebAssembly (`wasm.rs`).

pub mod corpus;
pub mod pack;
pub mod search;
#[cfg(target_arch = "wasm32")]
mod wasm;

use tantivy::directory::RamDirectory;
use tantivy::indexer::merge_filtered_segments;
use tantivy::schema::*;
use tantivy::{Index, IndexSettings, TantivyDocument};

pub type Res<T> = tantivy::Result<T>;

/// Smallest memory budget Tantivy's normal writer accepts; ours only sizes the term hash table.
const BUILD_BUDGET: usize = 15_000_000;

pub fn schema() -> Schema {
    let text = |stored: bool| {
        let o = TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer("en_stem")
                .set_index_option(IndexRecordOption::WithFreqsAndPositions),
        );
        if stored { o.set_stored() } else { o }
    };
    let mut b = Schema::builder();
    b.add_text_field("id", STRING | STORED);
    b.add_text_field("title", text(true));
    b.add_text_field("body", text(false));
    b.add_text_field("owner", STRING);
    b.build()
}

pub fn settings() -> IndexSettings {
    // the default compresses stored fields on a thread of its own, which WebAssembly doesn't have
    IndexSettings { docstore_compress_dedicated_thread: false, ..Default::default() }
}

/// Builds one segment holding documents `from..to`, on the calling thread.
pub fn build(from: u32, to: u32) -> Res<(Index, RamDirectory)> {
    let s = schema();
    let f = |n: &str| s.get_field(n).unwrap();
    let (id, title, body, owner) = (f("id"), f("title"), f("body"), f("owner"));
    let ram = RamDirectory::create();
    let mut w = Index::builder()
        .schema(s.clone())
        .settings(settings())
        .single_segment_index_writer::<TantivyDocument>(ram.clone(), BUILD_BUDGET)?;
    let corpus = corpus::Corpus::new();
    for n in from..to {
        let d = corpus.doc(n);
        let mut t = TantivyDocument::default();
        t.add_text(id, &d.id);
        t.add_text(title, &d.title);
        t.add_text(body, &d.body);
        t.add_text(owner, &d.owner);
        w.add_document(t)?;
    }
    Ok((w.finalize()?, ram))
}

/// Merges packed segments that are completely in memory.
pub fn merge(packs: Vec<Vec<u8>>) -> Res<(Index, RamDirectory)> {
    let mut segments = vec![];
    for p in packs {
        let index = Index::open(pack::PackDirectory::in_memory(p)?)?;
        segments.extend(index.searchable_segments()?);
    }
    let out = RamDirectory::create();
    let none = segments.iter().map(|_| None).collect();
    let index = merge_filtered_segments(&segments, settings(), none, out.clone())?;
    Ok((index, out))
}
