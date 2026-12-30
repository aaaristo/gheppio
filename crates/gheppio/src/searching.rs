//! Runs a search: manifest, footers, then rounds of missing blocks.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use gheppio_embed::Kind;
use rondine::prelude::*;

use crate::engine::vectors::Query;
use crate::engine::{Deleted, Hit, Match, PackDirectory, Search, SearchRequest, MAX_LIMIT};
use crate::model::{deletes_path, find, segment_path, Files, Index, Manifest};
use crate::meaning::{self, Among};
use crate::embedder;

/// Requests in flight per search. Targets that allow fewer queue the rest.
const PARALLEL: usize = 32;
/// Most bytes one search may fetch (to measure).
const MAX_FETCH: u64 = 64 << 20;

/// What a search may still read.
pub struct Budget(AtomicU64);

impl Budget {
    fn new() -> Self {
        Budget(AtomicU64::new(MAX_FETCH))
    }

    pub fn spend(&self, bytes: u64) -> Result<()> {
        let left = self.0.load(Relaxed).checked_sub(bytes);
        let too_much = || Error::limit_exceeded(format!("this search needs more than {} MB of the index", MAX_FETCH >> 20));
        self.0.store(left.ok_or_else(too_much)?, Relaxed);
        Ok(())
    }
}

/// Searches one version of the index.
pub async fn search(ctx: &Ctx, index: &Index, m: &Manifest, request: &SearchRequest) -> Result<Vec<Hit>> {
    let budget = Budget::new();
    let mut by_words = Search::new(&m.schema, request)?;
    if request.by == Match::Words {
        add_segments(&mut by_words, &open(ctx, index, m, &budget).await?);
        return run(ctx, index, m, &mut by_words, &budget).await;
    }
    if m.schema.meaning.is_none() {
        return Err(Error::invalid(format!("index `{index}` was created without `meaning`, so it can only match `words`")));
    }

    let both = request.by == Match::Both;
    let limit = request.limit.unwrap_or(10);
    // the two lists are longer than the answer, because a document may be low in one and high in the other
    let list = SearchRequest { limit: if both { Some(MAX_LIMIT) } else { request.limit }, ..request.clone() };
    let mut by_meaning = Search::new(&m.schema, &SearchRequest { by: Match::Meaning, ..list.clone() })?;
    let text = by_meaning.meaning().to_string();
    if text.trim().is_empty() {
        if !both {
            return Err(Error::invalid("a search by meaning needs some text in `query`"));
        }
        add_segments(&mut by_words, &open(ctx, index, m, &budget).await?);
        return run(ctx, index, m, &mut by_words, &budget).await;
    }
    let words = async {
        let segments = open(ctx, index, m, &budget).await?;
        let mut hits = vec![];
        if both {
            let mut by_words = Search::new(&m.schema, &list)?;
            add_segments(&mut by_words, &segments);
            hits = run(ctx, index, m, &mut by_words, &budget).await?;
        }
        Ok((segments, hits))
    };
    let (query, (segments, words)) = futures::try_join!(embedder::embed(ctx, &text, Kind::Query), words)?;

    add_segments(&mut by_meaning, &segments);
    let hidden = loop {
        if let Some(hidden) = by_meaning.hidden()? {
            break hidden;
        }
        fetch_missing(ctx, index, m, &by_meaning, &budget).await?;
    };
    let ranks = loop {
        let mut ranks = vec![];
        for i in 0..m.segments.len() {
            ranks.push(by_meaning.ranks(i)?);
        }
        if ranks.iter().all(|r| r.is_some()) {
            break ranks.into_iter().flatten().collect::<Vec<_>>();
        }
        fetch_missing(ctx, index, m, &by_meaning, &budget).await?;
    };
    let among: Vec<_> = hidden.into_iter().zip(ranks).map(|(hidden, ranks)| Among { hidden, ranks }).collect();
    let query = Query::new(&query.vector);
    let best = meaning::nearest(ctx, index, m, &query, &among, list.limit.unwrap_or(10), &budget).await?;
    by_meaning.choose(best);
    let hits = run(ctx, index, m, &mut by_meaning, &budget).await?;
    Ok(if both { fuse(words, hits, limit) } else { hits })
}

/// Combines two lists by rank only, because their scores can't be compared.
fn fuse(words: Vec<Hit>, meaning: Vec<Hit>, limit: usize) -> Vec<Hit> {
    let mut all: BTreeMap<String, Hit> = BTreeMap::new();
    for list in [words, meaning] {
        for (rank, hit) in (1u8..).zip(list) {
            let score = 1.0 / (60.0 + f32::from(rank));
            all.entry(hit.id.clone()).and_modify(|h| h.score += score).or_insert(Hit { score, ..hit });
        }
    }
    let mut out: Vec<_> = all.into_values().collect(); // by `id`, which the stable sort keeps
    out.sort_by(|a, b| b.score.total_cmp(&a.score));
    out.truncate(limit);
    out
}

fn add_segments(search: &mut Search, segments: &[(PackDirectory, Deleted)]) {
    segments.iter().for_each(|(dir, deleted)| search.add(dir.clone(), deleted.clone()));
}

/// Reads what every search needs of each segment.
async fn open(ctx: &Ctx, index: &Index, m: &Manifest, budget: &Budget) -> Result<Vec<(PackDirectory, Deleted)>> {
    budget.spend(m.segments.iter().map(|s| s.footer).sum())?;
    // the footer of each segment, then the deleted documents of those that have some
    let mut parts: Vec<Part> =
        m.segments.iter().map(|s| (segment_path(index, s.id), s.size - s.footer, s.size)).collect();
    for s in &m.segments {
        parts.extend(s.deletes.iter().map(|d| (deletes_path(index, d.file), d.at, d.at + Deleted::file_size(s.documents))));
    }
    let mut footers = fetch_all(ctx, parts).await?;
    let mut deletes = footers.split_off(m.segments.len()).into_iter();
    let mut out = vec![];
    for (s, footer) in m.segments.iter().zip(footers) {
        let deleted = match s.deletes.as_ref().and_then(|_| deletes.next()) {
            Some(bytes) => Deleted::from_bytes(s.documents, &bytes)?,
            None => Deleted::none(s.documents),
        };
        out.push((PackDirectory::from_footer(s.size as usize, &footer)?, deleted));
    }
    Ok(out)
}

async fn run(ctx: &Ctx, index: &Index, m: &Manifest, search: &mut Search, budget: &Budget) -> Result<Vec<Hit>> {
    loop {
        if let Some(hits) = search.run()? {
            return Ok(hits);
        }
        fetch_missing(ctx, index, m, search, budget).await?;
    }
}

async fn fetch_missing(ctx: &Ctx, index: &Index, m: &Manifest, search: &Search, budget: &Budget) -> Result<()> {
    let missing = search.take_missing();
    if missing.is_empty() {
        return Err(Error::internal("a search stopped without saying what it needs"));
    }
    budget.spend(missing.iter().map(|(_, r)| r.len() as u64).sum())?;
    let blocks = missing.iter().map(|(i, r)| (segment_path(index, m.segments[*i].id), r.start as u64, r.end as u64)).collect();
    for ((i, r), bytes) in missing.iter().zip(fetch_all(ctx, blocks).await?) {
        search.supply(*i, r.start, &bytes);
    }
    Ok(())
}

/// Part of a file: its path, start and end.
pub(crate) type Part = (String, u64, u64);

/// Fetches parts of files, in the order asked for.
pub(crate) async fn fetch_all(ctx: &Ctx, parts: Vec<Part>) -> Result<Vec<Bytes>> {
    let requests = parts.into_iter().map(|(path, start, end)| {
        let bucket = ctx.bucket::<Files>();
        async move {
            let part = bucket.get_range(path.clone(), start..end).await?;
            match part.bytes.len() as u64 == end - start {
                true => Ok(part.bytes),
                false => Err(Error::internal(format!("`{path}` is shorter than the manifest says"))),
            }
        }
    });
    futures::stream::iter(requests).buffered(PARALLEL).try_collect().await
}

/// The current version of the index, once it includes batch `at_least`.
pub async fn version(ctx: &Ctx, name: &str, at_least: Option<u64>) -> ApiResult<(Index, Manifest)> {
    let wanted = at_least.unwrap_or(0);
    for wait in [100, 200, 400, 800, 1500, 2000, 0] {
        let (index, m) = find(ctx, name).await?;
        if m.applied >= wanted {
            return Ok((index, m));
        }
        ctx.sleep(std::time::Duration::from_millis(wait)).await;
    }
    Err(ApiError::conflict(format!("batch {wanted} isn't indexed yet; try again shortly")))
}
