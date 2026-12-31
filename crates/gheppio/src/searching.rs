//! Runs a search: manifest, footers, then rounds of missing blocks. A large index is searched in groups at the same
//! time (DESIGN.md, section 17).

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use gheppio_embed::Kind;
use rondine::fan_out::Piece;
use rondine::prelude::*;

use crate::engine::vectors::Query;
use crate::engine::{Counts, Deleted, Hit, Match, PackDirectory, Placed, Search, SearchRequest, MAX_LIMIT};
use crate::model::{deletes_path, find, segment_path, Files, Index, Manifest};
use crate::meaning::{self, Among};
use crate::{embedder, groups, step};

/// Requests in flight per search. Targets that allow fewer queue the rest.
const PARALLEL: usize = 32;
/// Most bytes one search, or one group of it, may fetch (to measure).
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
    let mut request = request.clone();
    let limit = request.limit.unwrap_or(10);
    let mut text = String::new();
    let mut plan = Search::new(&m.schema, &request)?;
    if request.by != Match::Words {
        if m.schema.meaning.is_none() {
            return Err(Error::invalid(format!("index `{index}` was created without `meaning`, so it can only match `words`")));
        }
        text = plan.meaning().to_string();
        if text.trim().is_empty() {
            if request.by == Match::Meaning {
                return Err(Error::invalid("a search by meaning needs some text in `query`"));
            }
            request.by = Match::Words;
        }
    }
    let both = request.by == Match::Both;
    if both {
        // the two lists are longer than the answer, because a document may be low in one and high in the other
        request.limit = Some(MAX_LIMIT);
    }
    let vector = async {
        match request.by {
            Match::Words => Ok(None),
            _ => embedder::embed(ctx, &text, Kind::Query).await.map(|e| Some(e.vector)),
        }
    };

    let groups = groups::split(m);
    let lists = if groups.len() <= 1 {
        search_segments(ctx, index, m, &request, None, vector).await?
    } else {
        // Two rounds: scores depend on how often the words occur in the whole index.
        let counts = async {
            if !plan.needs_counts() {
                return Ok(None);
            }
            let of = |m: &Manifest| CountGroup { index: index.clone(), segments: m.clone(), request: request.clone() };
            for c in in_groups(ctx, count_group, groups.iter().map(of).collect()).await? {
                plan.add_counts(c)?;
            }
            Ok(Some(plan.totals()))
        };
        let (vector, totals) = futures::try_join!(vector, counts)?;
        step("search: counted").await?;
        let vector = vector.map(|v| v.into_iter().map(f32::to_bits).collect::<Vec<_>>());
        let of = |segments| SearchGroup { index: index.clone(), segments, request: request.clone(), totals: totals.clone(), vector: vector.clone() };
        let mut all = Lists::default();
        for found in in_groups(ctx, search_group, groups.into_iter().map(of).collect()).await? {
            all.words.extend(found.words);
            all.meaning.extend(found.meaning);
        }
        for list in [&mut all.words, &mut all.meaning] {
            list.sort_by(|a, b| b.score().total_cmp(&a.score()).then_with(|| a.id.cmp(&b.id)));
            list.truncate(request.limit.unwrap_or(10));
        }
        all
    };
    let best = match request.by {
        Match::Words => lists.words,
        Match::Meaning => lists.meaning,
        Match::Both => fuse(lists, limit),
    };
    complete(ctx, index, m, best).await
}

/// A hit on its way between functions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candidate {
    /// The bits of the score, which must arrive unchanged.
    score: u32,
    id: String,
    /// `None` if they didn't fit into the answer.
    fields: Option<serde_json::Map<String, serde_json::Value>>,
    segment: Ulid,
    doc: u32,
}

impl Candidate {
    fn score(&self) -> f32 {
        f32::from_bits(self.score)
    }
}

/// The best documents by words and by meaning, as far as the request asks for them.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Lists {
    words: Vec<Candidate>,
    meaning: Vec<Candidate>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CountGroup {
    index: Index,
    /// The index with only the segments of this group.
    segments: Manifest,
    request: SearchRequest,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchGroup {
    index: Index,
    segments: Manifest,
    request: SearchRequest,
    /// Of all groups.
    totals: Option<Counts>,
    /// The bits of the query's vector.
    vector: Option<Vec<u32>>,
}

/// Bytes of stored fields in the answer of a group. All answers are in memory together.
const MAX_FIELDS: usize = 256 << 10;

/// First round: how often the words of a search occur in one group. The time leaves room for a second try.
#[piece(timeout = 12)]
pub async fn count_group(ctx: Ctx, g: CountGroup) -> Result<Counts> {
    let budget = Budget::new();
    let mut search = Search::new(&g.segments.schema, &g.request)?;
    add_segments(&mut search, &open(&ctx, &g.index, &g.segments, &budget).await?);
    let counts = loop {
        if let Some(counts) = search.count_all()? {
            break counts;
        }
        fetch_missing(&ctx, &g.index, &g.segments, &search, &budget).await?;
    };
    if serde_json::to_vec(&counts)?.len() > rondine::limits::MAX_PIECE_BYTES {
        return Err(Error::limit_exceeded("the `*` in this search stand for too many words; use longer starts"));
    }
    Ok(counts)
}

/// Second round: the best documents of one group.
#[piece(timeout = 12)]
pub async fn search_group(ctx: Ctx, g: SearchGroup) -> Result<Lists> {
    let vector = g.vector.map(|v| v.into_iter().map(f32::from_bits).collect());
    let mut lists = search_segments(&ctx, &g.index, &g.segments, &g.request, g.totals, async { Ok(vector) }).await?;
    // the best ones keep their fields
    let mut left = MAX_FIELDS;
    for i in 0..lists.words.len().max(lists.meaning.len()) {
        for c in [lists.words.get_mut(i), lists.meaning.get_mut(i)].into_iter().flatten() {
            let size = serde_json::to_vec(&c.fields)?.len();
            match left.checked_sub(size) {
                Some(l) => left = l,
                None => c.fields = None,
            }
        }
    }
    Ok(lists)
}

/// Runs a piece for every group. One that fails is tried once more; without all answers there is no result.
async fn in_groups<P: Piece + Copy>(ctx: &Ctx, piece: P, inputs: Vec<P::Input>) -> Result<Vec<P::Output>>
where
    P::Input: Clone,
{
    let at_once = groups::fan_out(ctx)?;
    let mut answers = ctx.fan_out(piece, inputs.clone()).concurrency(at_once).await;
    let failed = |a: &Result<P::Output>| a.as_ref().is_err_and(|e| e.kind().is_temporary());
    let again: Vec<_> = inputs.into_iter().zip(&answers).filter(|(_, a)| failed(a)).map(|(i, _)| i).collect();
    if !again.is_empty() {
        warn!(ctx, "groups are searched again", groups = again.len());
        let mut second = ctx.fan_out(piece, again).concurrency(at_once).await.into_iter();
        for a in answers.iter_mut().filter(|a| failed(a)) {
            if let Some(b) = second.next() {
                *a = b;
            }
        }
    }
    let result: Result<Vec<_>> = answers.into_iter().collect();
    result.map_err(|e| match e.kind().is_temporary() {
        true => Error::unavailable(format!("part of the index can't be searched at the moment; try again ({e})")),
        false => e,
    })
}

/// The best documents of some segments, with the counts of all of them if there are more.
async fn search_segments(
    ctx: &Ctx,
    index: &Index,
    m: &Manifest,
    request: &SearchRequest,
    totals: Option<Counts>,
    vector: impl Future<Output = Result<Option<Vec<f32>>>>,
) -> Result<Lists> {
    let budget = Budget::new();
    let words = async {
        let segments = open(ctx, index, m, &budget).await?;
        let mut found = vec![];
        if request.by != Match::Meaning {
            let mut by_words = Search::new(&m.schema, &SearchRequest { by: Match::Words, ..request.clone() })?;
            if let Some(t) = totals {
                by_words.set_totals(t)?;
            }
            add_segments(&mut by_words, &segments);
            found = run(ctx, index, m, &mut by_words, &budget).await?;
        }
        Ok((segments, found))
    };
    let (vector, (segments, words)) = futures::try_join!(vector, words)?;
    let Some(vector) = vector else { return Ok(Lists { words, meaning: vec![] }) };

    let mut by_meaning = Search::new(&m.schema, &SearchRequest { by: Match::Meaning, ..request.clone() })?;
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
    let best = meaning::nearest(ctx, index, m, &Query::new(&vector), &among, request.limit.unwrap_or(10), &budget).await?;
    by_meaning.choose(best);
    let meaning = run(ctx, index, m, &mut by_meaning, &budget).await?;
    Ok(Lists { words, meaning })
}

/// Combines two lists by rank only, because their scores can't be compared.
fn fuse(lists: Lists, limit: usize) -> Vec<Candidate> {
    let mut all: BTreeMap<String, (f32, Candidate)> = BTreeMap::new();
    for list in [lists.words, lists.meaning] {
        for (rank, c) in (1u8..).zip(list) {
            let score = 1.0 / (60.0 + f32::from(rank));
            match all.get_mut(&c.id) {
                Some((sum, first)) => {
                    *sum += score;
                    first.fields = first.fields.take().or(c.fields);
                }
                None => _ = all.insert(c.id.clone(), (score, c)),
            }
        }
    }
    let mut out: Vec<_> = all.into_values().map(|(score, c)| Candidate { score: score.to_bits(), ..c }).collect(); // by `id`, which the stable sort keeps
    out.sort_by(|a, b| b.score().total_cmp(&a.score()));
    out.truncate(limit);
    out
}

/// Reads the stored fields that didn't fit into the answers of the groups.
async fn complete(ctx: &Ctx, index: &Index, m: &Manifest, found: Vec<Candidate>) -> Result<Vec<Hit>> {
    let without: Vec<_> = found.iter().filter(|c| c.fields.is_none()).collect();
    let mut read = vec![];
    if !without.is_empty() {
        let segments = m.segments.iter().filter(|s| without.iter().any(|c| c.segment == s.id)).cloned().collect();
        let m = groups::with(m, segments);
        let place = |c: &&Candidate| Some((c.score(), m.segments.iter().position(|s| s.id == c.segment)?, c.doc));
        let documents: Vec<_> = without.iter().filter_map(place).collect();
        let budget = Budget::new();
        let mut search = Search::new(&m.schema, &SearchRequest::default())?;
        add_segments(&mut search, &open(ctx, index, &m, &budget).await?);
        read = loop {
            if let Some(hits) = search.load(&documents)? {
                break hits;
            }
            fetch_missing(ctx, index, &m, &search, &budget).await?;
        };
    }
    let mut read = read.into_iter().map(|p| p.hit.fields);
    let hit = |c: Candidate| {
        let fields = c.fields.or_else(|| read.next()).ok_or_else(|| Error::internal("a hit is in no segment"))?;
        Ok(Hit { score: f32::from_bits(c.score), id: c.id, fields })
    };
    found.into_iter().map(hit).collect()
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

async fn run(ctx: &Ctx, index: &Index, m: &Manifest, search: &mut Search, budget: &Budget) -> Result<Vec<Candidate>> {
    loop {
        if let Some(hits) = search.run()? {
            let of = |p: Placed| {
                let segment = m.segments[p.segment].id;
                Candidate { score: p.hit.score.to_bits(), id: p.hit.id, fields: Some(p.hit.fields), segment, doc: p.doc }
            };
            return Ok(hits.into_iter().map(of).collect());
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
