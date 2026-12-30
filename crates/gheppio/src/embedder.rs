//! The text model: getting its file into the bucket and into memory (DESIGN.md, section 12).

use std::sync::Arc;
#[cfg(not(test))]
use std::sync::Mutex;
use std::time::Duration;

use gheppio_embed::{Kind, Model, Rows};
use rondine::prelude::*;
use rondine::ErrorKind;
use sha2::{Digest, Sha256};

use crate::engine::vectors::DIMENSIONS;
use crate::model::{FetchModel, Files};
use crate::searching::fetch_all;

/// Parts loaded at the same time. More would need more memory next to the model itself.
const PARALLEL_PARTS: usize = 2;
/// For one part. Generous, because some connections are slow.
const FETCH_TIMEOUT: Duration = Duration::from_secs(200);

/// A model file, which is stored in parts.
#[derive(Debug, Clone, Copy)]
pub struct File {
    pub name: &'static str,
    pub url: &'static str,
    pub size: u64,
    /// Bytes to keep in memory: the model and its most frequent words.
    pub loaded: u64,
    pub part: u64,
    /// SHA-256 of each part.
    pub sums: &'static [&'static str],
}

pub const FILE: File = File {
    name: "multilingual-e5-small-1",
    url: "https://github.com/aaaristo/rondine/releases/download/model-multilingual-e5-small-1/multilingual-e5-small-1.rnem",
    size: 125_261_901,
    loaded: 28_247_545 + 16_000 * 388, // 16,000 words
    part: 4 << 20,
    sums: SUMS,
};

impl File {
    pub fn path(&self, part: usize) -> String {
        // no index has a name that starts with a dot
        format!(".models/{}/{part:02}", self.name)
    }
}

/// The model in use. Tests have a smaller one.
pub fn file() -> File {
    #[cfg(test)]
    if let Some(f) = crate::tests::model_file() {
        return f;
    }
    FILE
}

/// Asks for every part of the model. Parts that exist aren't fetched again.
pub async fn request(ctx: &Ctx) -> Result<()> {
    for part in 0..file().sums.len() {
        ctx.send(FetchModel { model: file().name.into(), part }).await?;
    }
    Ok(())
}

#[on_message]
pub async fn fetch_model(ctx: Ctx, msg: FetchModel) -> Result<()> {
    let f = file();
    let Some(sum) = f.sums.get(msg.part).filter(|_| msg.model == f.name) else { return Ok(()) };
    let bucket = ctx.bucket::<Files>();
    if bucket.head(f.path(msg.part)).await?.is_some() {
        return Ok(());
    }
    let start = msg.part as u64 * f.part;
    let end = (start + f.part).min(f.size);
    let range = format!("bytes={start}-{}", end - 1);
    let res = ctx.fetch(Method::GET, f.url).header("range", &range).timeout(FETCH_TIMEOUT).await?.error_for_status()?;
    let found = Sha256::digest(&res.body).iter().map(|b| format!("{b:02x}")).collect::<String>();
    if found != *sum {
        return Err(Error::unavailable(format!("part {} of the text model arrived damaged", msg.part)));
    }
    bucket.put(f.path(msg.part), res.body).await?;
    Ok(())
}

/// What this process has in memory.
#[derive(Default)]
struct Memory {
    model: Option<Arc<Model>>,
    loading: Option<Loading>,
    /// Segments being built. They need the memory more.
    building: usize,
    /// Which chain of messages makes vectors here, and until when nobody else may.
    embedding: Option<(Ulid, Timestamp)>,
}

struct Loading {
    buffer: Vec<u8>,
    /// Which parts are in the buffer.
    have: Vec<bool>,
}

#[cfg(not(test))]
static MEMORY: Mutex<Memory> = Mutex::new(Memory { model: None, loading: None, building: 0, embedding: None });
#[cfg(test)]
thread_local! {
    // one per test
    static MEMORY: std::cell::RefCell<Memory> = std::cell::RefCell::default();
}

fn memory<T>(f: impl FnOnce(&mut Memory) -> T) -> T {
    #[cfg(not(test))]
    return f(&mut MEMORY.lock().unwrap_or_else(|e| e.into_inner()));
    #[cfg(test)]
    MEMORY.with_borrow_mut(f)
}

/// Keeps the model out of memory while a segment is built or merged: both don't fit into a Worker.
pub struct Building(());

pub fn building() -> Building {
    memory(|m| {
        m.building += 1;
        (m.model, m.loading) = (None, None);
    });
    Building(())
}

impl Drop for Building {
    fn drop(&mut self) {
        memory(|m| m.building -= 1);
    }
}

/// Lets one run at a time make vectors in this process. A cloud can deliver several messages in one run, which
/// then share its computing time: 30 seconds in a Worker, too little for more than one.
pub struct Turn(Ulid);

/// `None` if another chain has the turn. It ends by itself after `most`, because a run that is killed gives nothing back.
pub fn turn(chain: Ulid, now: Timestamp, most: Duration) -> Option<Turn> {
    memory(|m| {
        if m.embedding.is_some_and(|(holder, until)| holder != chain && until > now) {
            return None;
        }
        m.embedding = Some((chain, now + most));
        Some(Turn(chain))
    })
}

impl Drop for Turn {
    fn drop(&mut self) {
        memory(|m| {
            if m.embedding.is_some_and(|(holder, _)| holder == self.0) {
                m.embedding = None;
            }
        })
    }
}

pub fn is_building() -> bool {
    memory(|m| m.building > 0)
}

/// The model, from memory or the bucket. `Unavailable` if it isn't in the bucket yet.
///
/// Several requests may load it at once. A request in a Worker must not wait for what another one
/// started, so each fetches the parts that are still missing, into the same buffer.
async fn model(ctx: &Ctx) -> Result<Arc<Model>> {
    let f = file();
    let parts = f.loaded.div_ceil(f.part) as usize;
    let end = |p: usize| ((p as u64 + 1) * f.part).min(f.loaded);
    loop {
        let missing: Vec<usize> = match memory(|m| {
            if let Some(model) = &m.model {
                return Err(model.clone());
            }
            let l = m.loading.get_or_insert_with(|| Loading { buffer: vec![0; f.loaded as usize], have: vec![false; parts] });
            Ok((0..parts).filter(|p| !l.have[*p]).take(PARALLEL_PARTS).collect())
        }) {
            Ok(missing) => missing,
            Err(model) => return Ok(model),
        };
        let wanted = missing.iter().map(|p| (f.path(*p), 0, end(*p) - *p as u64 * f.part)).collect();
        let bytes = fetch_all(ctx, wanted).await.map_err(not_there)?;
        crate::step("model: parts read").await?;
        memory(|m| {
            // gone if a segment is being built or another request was faster
            let Some(l) = &mut m.loading else { return Ok(()) };
            for (p, bytes) in missing.into_iter().zip(bytes) {
                l.buffer[p * f.part as usize..end(p) as usize].copy_from_slice(&bytes);
                l.have[p] = true;
            }
            if l.have.iter().all(|h| *h) {
                let buffer = m.loading.take().map(|l| l.buffer).unwrap_or_default();
                m.model = Some(Arc::new(Model::new(buffer).map_err(|e| Error::internal(e.to_string()))?));
            }
            Ok::<_, Error>(())
        })?;
    }
}

fn not_there(e: Error) -> Error {
    match e.kind() {
        ErrorKind::NotFound => Error::unavailable("the text model is still being fetched; try again in a minute"),
        _ => e,
    }
}

/// Loads the model, so that `embed` fails only because of the text.
pub async fn load(ctx: &Ctx) -> Result<()> {
    #[cfg(test)]
    if crate::tests::model_file().is_none() {
        return crate::tests::fake_model_is_there();
    }
    model(ctx).await.map(|_| ())
}

pub struct Embedded {
    pub vector: Vec<f32>,
    pub tokens: usize,
    /// The text was longer than the model can read.
    pub cut: bool,
}

pub async fn embed(ctx: &Ctx, text: &str, kind: Kind) -> Result<Embedded> {
    #[cfg(test)]
    if crate::tests::model_file().is_none() {
        return crate::tests::fake_embed(text);
    }
    let model = model(ctx).await?;
    let tokens = model.tokens(text, kind);
    let rows = rows(ctx, &model, &tokens).await?;
    let mut vector = model.embed(&tokens, &rows).map_err(|e| Error::internal(e.to_string()))?;
    vector.resize(DIMENSIONS, 0.0); // the small model of the tests has fewer
    Ok(Embedded { vector, tokens: tokens.ids.len(), cut: tokens.truncated })
}

/// Reads the words that aren't in memory.
async fn rows(ctx: &Ctx, model: &Model, tokens: &gheppio_embed::Tokens) -> Result<Rows> {
    let f = file();
    let (mut ids, mut wanted) = (vec![], vec![]);
    for (id, r) in model.missing(tokens) {
        // a word may begin in one part and end in the next
        for p in r.start / f.part..=(r.end - 1) / f.part {
            let from = p * f.part;
            ids.push(id);
            wanted.push((f.path(p as usize), r.start.max(from) - from, r.end.min(from + f.part) - from));
        }
    }
    let mut out = Rows::new();
    for (id, bytes) in ids.into_iter().zip(fetch_all(ctx, wanted).await.map_err(not_there)?) {
        out.entry(id).or_default().extend_from_slice(&bytes);
    }
    Ok(out)
}

const SUMS: &[&str] = &[
    "5ba45a3aa4ec92f577348c1983e1a3036a41affd859265f76e57c9dddcccfa1f",
    "2d622d903c7d80ccc19ae35938d5dcc71076d6326623c23a6a9932afeced4e20",
    "973240a0be6eea3cb0c3f3ab5c089821bfeea90bd4a38b21374f43aa8efd4b03",
    "a4e88e0e9b2f35ea9cd4b235fb697acb248874da8cceb5be6fe06df8e665ca05",
    "80eda91907665a773a5cd357ad1d1dab04e7aabc5fc32b641369ef8c869f3baa",
    "747a14add76a0a89411e56d30a54d066da0ab1d576b6b6c4c9b9d39cb0b52bd8",
    "09c271b1d10509b6754b56171af403bb55c75e48d3bcdd56ce614cd80b905ab2",
    "eca6edfc67d3ff1fbe25dfd3e2b00a2afc0c878070c14656d15321c8ee0836d8",
    "4e34edbebd37107e29278a162b2047345d53aaa58217d36efe9154bad714c826",
    "3316bcfb2ccbdac719582417fa3fbda5770548e44fe1403989fe29b44a49adeb",
    "387de0e403595fc0dacf1937a6ad7670449db99463e83571c6ef526937f00681",
    "a9e75e5f7b597a71888b42814b1f2845248cd6359b51d9b1fb0972379504fc3f",
    "e825b634f10cdca14fd9285cbcb15ff429189c0eddeca255058ba4e305850b95",
    "9ba7769f8bbace2e47a27cf3995b4b8b9b8ffe0dc68f39479f365fc3849bf135",
    "8184b7247abe34e68d1f377b9db5898732cd6dacfe6b85393b8e49d882893e9a",
    "3e77163e1fd82b14f52e0b6aa128445620a42735a009d90509cb438aec2eeb61",
    "f26ec90fb4765ce97de61f13848d87e669c87ce47a48bd31f5a6e773ad49d3cb",
    "658738ee90d7a7739da6828f1d17dfa28a6507aeabd2da15124e4dc872b028f2",
    "0c49aef10c8aacd1e5a2fefcd4d211660bf9b69fd257c005998ac331345a27b2",
    "465609d9c72ef18d10ba173c76eaa9df6f91e3a901c7d3e340e534ce9581c41b",
    "949c0fe942103e564c3e0e6abe4c35ca919311db6234573b3038daf2a4feab59",
    "217da716e73f29305c173b01c719fef42dd0048636c2b3c20d0fbcd37d90fde1",
    "db0f8a700c0f0a1c18fae6a2dd4bbaa646a63b38bd9d5270a23d5d976ae19e6c",
    "38a7160bc3b69183549fe10294b4f7feb9150fdb462a7648b789e3261cde722b",
    "0a55b872bb2ae0bce63fbbd41b68bc75b122bde63acfce554d19b24feb4de08e",
    "b9ef17e2478437d29754609f843975bee46f394f8568552a2a195da9e2a81b10",
    "80bb1e60933898f0dff2fb7c21aaed716f9c04296508da237be6d6d653735dd0",
    "fb15b580906492438cc8d31a57944ebdf834ae9b7a52b0a8beb058d37c3f987f",
    "9137d3881358fd7cc145ca006a2c6ab75339d09b9c30446e0377f15339feeab3",
    "03996bdc77480da0d2822ebe4c5c47581de17582e4e74cea172ff0f2e2011b50",
];
