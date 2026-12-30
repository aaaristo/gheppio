//! Making vectors in the background, and comparing with them (DESIGN.md, section 12).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use gheppio_embed::Kind;
use rondine::prelude::*;

use crate::engine::vectors::{self, cut, part_size, read_row, read_texts, tails, write_texts, Hash, Tail, Text, Vector, ROW, TEXT_ENTRY};
use crate::engine::{Deleted, Document, Meaning};
use crate::model::*;
use crate::searching::{fetch_all, Budget, Part};
use crate::{embedder, step, upkeep};

/// Shares of the texts that are worked on at the same time (to measure).
const SHARES: u8 = 4;
/// Most tokens and texts in one run (to measure). Counted because clocks stand still while a Worker computes.
const MAX_RUN_TOKENS: usize = 2_500;
const MAX_RUN_TEXTS: usize = 64;
/// More files than this per segment are put together.
const MAX_PARTS: usize = 8;
/// After this many tries, texts are embedded one at a time.
const TRIES_TOGETHER: u32 = 3;
/// After this many, a text is set aside.
const MAX_TRIES: u32 = 6;
/// Tries that begin sooner after the last one aren't counted, as for batches.
const TRY_SPACING: Duration = Duration::from_secs(30);
/// When to try again if another share is worked on in this process.
const TURN_SPACING: Duration = Duration::from_secs(5);
/// How long a chain of messages has a share for itself after each run.
const HOLD: Duration = Duration::from_secs(300);
/// Bytes of vectors read at once, and how many such pieces at the same time.
const PIECE_ROWS: u64 = (4 << 20) / ROW as u64;
const PARALLEL_PIECES: usize = 3;

fn share(h: &Hash) -> u8 {
    h[0] % SHARES
}

fn rows_at(p: &VectorPart, rows: std::ops::Range<u64>, index: &Index) -> Part {
    (vectors_path(index, p.file), p.at + rows.start * ROW as u64, p.at + rows.end * ROW as u64)
}

/// The end of a part, which says which documents and texts it is for.
fn tails_at(p: &VectorPart, index: &Index) -> Part {
    (vectors_path(index, p.file), p.at + p.count as u64 * ROW as u64, p.at + part_size(p.count))
}

fn whole(p: &VectorPart, index: &Index) -> Part {
    (vectors_path(index, p.file), p.at, p.at + part_size(p.count))
}

/// A file with vectors that is being written.
struct NewVectors {
    file: Ulid,
    bytes: Vec<u8>,
}

impl NewVectors {
    fn new(ctx: &Ctx) -> Self {
        NewVectors { file: ctx.ulid(), bytes: vec![] }
    }

    fn add(&mut self, v: &vectors::Vectors) -> Option<VectorPart> {
        let at = self.bytes.len() as u64;
        let c = v.write(&mut self.bytes);
        (c.all > 0).then_some(VectorPart { file: self.file, at, count: c.all, cut: c.cut, failed: c.failed })
    }

    async fn upload(self, ctx: &Ctx, index: &Index) -> Result<()> {
        if !self.bytes.is_empty() {
            ctx.bucket::<Files>().put(vectors_path(index, self.file), self.bytes).await?;
        }
        Ok(())
    }
}

async fn upload_texts(ctx: &Ctx, index: &Index, count: usize, bytes: Vec<u8>) -> Result<Option<Texts>> {
    if count == 0 {
        return Ok(None);
    }
    let (file, size) = (ctx.ulid(), bytes.len() as u64);
    ctx.bucket::<Files>().put(texts_path(index, file), bytes).await?;
    Ok(Some(Texts { file, size, count: count as u32, waiting: count as u32 }))
}

/// Gives a new segment its vectors, for texts that didn't change, and its texts, for the others.
/// `older` says where the replaced documents are. Returns the shares that have work now.
pub async fn attach_new(
    ctx: &Ctx,
    index: &Index,
    meaning: &Meaning,
    documents: &[&Document],
    older: &BTreeMap<String, (SegmentEntry, u32)>,
    entry: &mut SegmentEntry,
) -> Result<BTreeSet<u8>> {
    let mut texts: BTreeMap<u32, (Hash, String)> = BTreeMap::new();
    for (doc, d) in documents.iter().enumerate() {
        if let Some((hash, text)) = cut(&d.text(&meaning.fields)) {
            texts.insert(doc as u32, (hash, text.to_string()));
        }
    }

    // where the replaced documents have vectors
    let mut parts: BTreeMap<(Ulid, u64), &VectorPart> = BTreeMap::new();
    let mut wanted: BTreeMap<(Ulid, u64, u32), Vec<u32>> = BTreeMap::new();
    for doc in texts.keys() {
        let Some((s, old)) = older.get(&documents[*doc as usize].id) else { continue };
        for p in &s.vectors {
            parts.insert((p.file, p.at), p);
            wanted.entry((p.file, p.at, *old)).or_default().push(*doc);
        }
    }
    let ends = fetch_all(ctx, parts.values().map(|p| tails_at(p, index)).collect()).await?;
    let (mut found, mut rows): (Vec<(u32, Tail)>, _) = (vec![], vec![]);
    for (p, end) in parts.values().zip(&ends) {
        for (row, t) in tails(end).into_iter().enumerate() {
            for doc in wanted.get(&(p.file, p.at, t.doc)).into_iter().flatten() {
                if texts[doc].0 == t.hash {
                    found.push((*doc, t));
                    rows.push(rows_at(p, row as u64..row as u64 + 1, index));
                }
            }
        }
    }
    let mut same = vectors::Vectors::default();
    for ((doc, t), row) in found.into_iter().zip(fetch_all(ctx, rows).await?) {
        let row = row.as_ref().try_into().map_err(|_| Error::internal("a vector has the wrong size"))?;
        same.insert(doc, t.hash, read_row(row, t));
        texts.remove(&doc);
    }

    let mut new = NewVectors::new(ctx);
    entry.vectors.extend(new.add(&same));
    new.upload(ctx, index).await?;
    let file = write_texts(texts.iter().map(|(doc, (hash, text))| (*doc, *hash, text.as_bytes())));
    entry.texts = upload_texts(ctx, index, texts.len(), file).await?;
    Ok(texts.values().map(|(h, _)| share(h)).collect())
}

/// Bytes that `merge` reads for a segment.
pub fn size(s: &SegmentEntry) -> u64 {
    s.vectors.iter().map(|v| part_size(v.count)).sum::<u64>() + s.texts.as_ref().map_or(0, |t| t.size)
}

/// The vectors and waiting texts of a merged segment. `then` is what was deleted when its inputs were
/// merged, which gives the documents their new numbers.
pub async fn merge(ctx: &Ctx, index: &Index, inputs: &[SegmentEntry], then: &[Deleted]) -> Result<(Option<Texts>, Vec<VectorPart>)> {
    let mut first = 0;
    let mut all = vectors::Vectors::default();
    let mut texts: BTreeMap<u32, (Hash, Bytes)> = BTreeMap::new();
    for (s, then) in inputs.iter().zip(then) {
        let numbers = then.numbers_after(first);
        first += s.documents - then.count();
        let new = |doc: u32| numbers.get(doc as usize).copied().flatten();
        let parts = fetch_all(ctx, s.vectors.iter().map(|p| whole(p, index)).collect()).await?;
        for (p, bytes) in s.vectors.iter().zip(parts) {
            all.extend(&bytes, p.count, new)?;
        }
        if let Some(t) = &s.texts {
            let file = fetch_all(ctx, vec![(texts_path(index, t.file), 0, t.size)]).await?.remove(0);
            for text in read_texts(&file[..t.count as usize * TEXT_ENTRY]) {
                if let Some(doc) = new(text.doc) {
                    texts.insert(doc, (text.hash, file.slice(text.at.start as usize..text.at.end as usize)));
                }
            }
        }
    }
    texts.retain(|doc, _| !all.contains(*doc));
    let mut new = NewVectors::new(ctx);
    let part = new.add(&all);
    new.upload(ctx, index).await?;
    let file = write_texts(texts.iter().map(|(doc, (hash, text))| (*doc, *hash, text.as_ref())));
    Ok((upload_texts(ctx, index, texts.len(), file).await?, part.into_iter().collect()))
}

/// Asks for vectors for these shares of the texts.
pub async fn queue(ctx: &Ctx, index: &Index, shares: impl IntoIterator<Item = u8>) -> Result<()> {
    for share in shares {
        ctx.send(EmbedTexts { index: index.clone(), share, chain: ctx.ulid() }).await?;
    }
    Ok(())
}

/// In case messages got lost: asks again for the model and for all vectors that are missing.
pub async fn queue_all(ctx: &Ctx, index: &Index) -> Result<()> {
    let (_, m) = manifest(ctx, index).await?;
    if m.segments.iter().any(|s| s.texts.is_some()) {
        embedder::request(ctx).await?;
        queue(ctx, index, 0..SHARES).await?;
    }
    Ok(())
}

#[on_message]
pub async fn embed_texts(ctx: Ctx, msg: EmbedTexts) -> Result<()> {
    let index = msg.index.clone();
    unless_deleted(&ctx, &index, run(&ctx, msg).await).await
}

/// One run: a few texts of one share. Then the next message of the chain goes on.
pub(crate) async fn run(ctx: &Ctx, msg: EmbedTexts) -> Result<()> {
    let index = &msg.index;
    let (_, m) = manifest(ctx, index).await?;
    if m.schema.meaning.is_none() || msg.share >= SHARES {
        return Ok(());
    }
    let table = ctx.table::<Record>();
    let key = Record::item(index, &format!("{EMBEDDING_PREFIX}{}", msg.share));
    let before = match table.get(&key).await?.map(|d| d.into_inner().data) {
        Some(Data::Embedding(e)) => Some(e),
        _ => None,
    };
    if before.as_ref().is_some_and(|e| e.holder != msg.chain && e.until > ctx.now()) {
        return Ok(()); // the other chain looks once more before it gives up its hold
    }
    if embedder::is_building() {
        return ctx.send_delayed(msg, Duration::from_secs(10)).await;
    }
    let Some(_turn) = embedder::turn(msg.chain, ctx.now(), HOLD) else {
        return ctx.send_delayed(msg, TURN_SPACING).await; // perhaps to another process, which works at the same time
    };
    step("embed: started").await?;

    let work = find_work(ctx, index, &m, msg.share).await?;
    let Some(first) = work.texts.first().map(|t| t.0) else {
        attach(ctx, index, &work.visited, &BTreeMap::new()).await?;
        table.delete(&key).await?;
        step("embed: hold given up").await?;
        // Texts may have come after the first look, and their message may have found the hold.
        let (_, m) = manifest(ctx, index).await?;
        if !find_work(ctx, index, &m, msg.share).await?.texts.is_empty() {
            ctx.send(msg).await?;
        }
        return Ok(());
    };

    // Neither a missing model nor an unavailable bucket says anything about the texts.
    embedder::load(ctx).await?;
    let first_name = first.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let trial = before.filter(|e| e.first == first_name);
    let tries = trial.as_ref().map_or(0, |e| e.tries);
    let counts = trial.as_ref().is_none_or(|e| ctx.now() - TRY_SPACING >= e.began);
    let mut made = BTreeMap::new();
    if tries >= MAX_TRIES && counts {
        made.insert(first, Vector::failed());
    } else {
        let some = work.texts.iter().take(if tries < TRIES_TOGETHER { MAX_RUN_TEXTS } else { 1 });
        let texts = fetch_all(ctx, some.clone().map(|t| t.1.clone()).collect()).await?;
        let now = ctx.now();
        let began = trial.filter(|_| !counts).map_or(now, |e| e.began);
        let e = Embedding { holder: msg.chain, until: now + HOLD, first: first_name, tries: tries + counts as u32, began };
        table.put(&Record::embedding(index, now, msg.share, e)).await?;
        step("embed: try noted").await?;

        let mut tokens = 0;
        for ((hash, _), text) in some.zip(texts) {
            if embedder::is_building() {
                break;
            }
            match embedder::embed(ctx, &String::from_utf8_lossy(&text), Kind::Passage).await {
                Ok(e) => {
                    tokens += e.tokens;
                    made.insert(*hash, Vector::new(&e.vector, e.cut));
                }
                // keep what was made; next time the bad text is the first
                Err(_) if !made.is_empty() => break,
                Err(e) => return Err(e),
            }
            if tokens >= MAX_RUN_TOKENS {
                break;
            }
            // lets a search in the same Worker go on
            ctx.sleep(Duration::from_millis(1)).await;
        }
        if made.is_empty() {
            return ctx.send_delayed(msg, Duration::from_secs(10)).await;
        }
    }
    step("embed: vectors made").await?;
    attach(ctx, index, &work.visited, &made).await?;
    ctx.send(msg).await
}

struct Work {
    /// Segments that were looked at.
    visited: Vec<Ulid>,
    /// Different texts, and where they are.
    texts: Vec<(Hash, Part)>,
}

/// The next texts of a share that have no vector.
async fn find_work(ctx: &Ctx, index: &Index, m: &Manifest, of: u8) -> Result<Work> {
    let mut work = Work { visited: vec![], texts: vec![] };
    let mut seen = BTreeSet::new();
    for s in &m.segments {
        let Some(t) = &s.texts else { continue };
        work.visited.push(s.id);
        for text in waiting(ctx, index, s).await?.0 {
            if share(&text.hash) == of && seen.insert(text.hash) {
                work.texts.push((text.hash, (texts_path(index, t.file), text.at.start, text.at.end)));
            }
        }
        if work.texts.len() >= MAX_RUN_TEXTS {
            break;
        }
    }
    Ok(work)
}

/// The texts of a segment whose documents still exist and have no vector, and the deleted documents.
async fn waiting(ctx: &Ctx, index: &Index, s: &SegmentEntry) -> Result<(Vec<Text>, Deleted)> {
    let deleted = upkeep::deleted(ctx, index, s).await?;
    let Some(t) = &s.texts else { return Ok((vec![], deleted)) };
    let mut parts = vec![(texts_path(index, t.file), 0, t.count as u64 * TEXT_ENTRY as u64)];
    parts.extend(s.vectors.iter().map(|p| tails_at(p, index)));
    let mut read = fetch_all(ctx, parts).await?.into_iter();
    let mut texts = read_texts(&read.next().unwrap_or_default());
    let have: BTreeSet<u32> = read.flat_map(|end| tails(&end)).map(|t| t.doc).collect();
    texts.retain(|t| !have.contains(&t.doc) && !deleted.contains(t.doc));
    Ok((texts, deleted))
}

/// Adds vectors to the segments whose texts they are for. A merge may have moved the texts to another
/// segment, so they are recognised by their hash.
async fn attach(ctx: &Ctx, index: &Index, visited: &[Ulid], made: &BTreeMap<Hash, Vector>) -> Result<()> {
    for _ in 0..10 {
        let (doc, mut m) = manifest(ctx, index).await?;
        let moved = visited.iter().any(|id| !m.segments.iter().any(|s| s.id == *id));
        let mut file = NewVectors::new(ctx);
        let mut changed = false;
        for s in m.segments.iter_mut().filter(|s| moved || visited.contains(&s.id)) {
            let Some(recorded) = s.texts.as_ref().map(|t| t.waiting) else { continue };
            let (texts, deleted) = waiting(ctx, index, s).await?;
            let mut new = vectors::Vectors::default();
            for t in &texts {
                if let Some(v) = made.get(&t.hash) {
                    new.insert(t.doc, t.hash, v.clone());
                }
            }
            let left = texts.len() as u32 - new.len();
            if new.is_empty() && left == recorded {
                continue;
            }
            changed = true;
            if s.vectors.len() >= MAX_PARTS {
                let parts = fetch_all(ctx, s.vectors.iter().map(|p| whole(p, index)).collect()).await?;
                for (p, bytes) in std::mem::take(&mut s.vectors).iter().zip(parts) {
                    new.extend(&bytes, p.count, |d| (!deleted.contains(d)).then_some(d))?;
                }
            }
            s.vectors.extend(file.add(&new));
            match &mut s.texts {
                Some(t) if left > 0 => t.waiting = left,
                t => *t = None,
            }
        }
        if !changed {
            return Ok(());
        }
        file.upload(ctx, index).await?;
        step("embed: vectors uploaded").await?;
        if commit(ctx, index, doc, m).await? {
            return step("embed: manifest replaced").await;
        }
    }
    Err(Error::unavailable("the index changed too often to add vectors"))
}

/// Which documents of a segment a search leaves out, and the place of each in `id` order.
pub struct Among {
    pub hidden: Deleted,
    pub ranks: Vec<u32>,
}

/// The nearest documents of each segment, best first. Equal scores are ordered by `id`.
pub async fn nearest(
    ctx: &Ctx,
    index: &Index,
    m: &Manifest,
    query: &vectors::Query,
    among: &[Among],
    limit: usize,
    budget: &Budget,
) -> Result<Vec<Vec<(f32, u32)>>> {
    let mut pieces: Vec<(usize, Part)> = vec![];
    // where few documents are left, only their vectors are read
    let mut few: Vec<(usize, &VectorPart)> = vec![];
    for (i, (s, a)) in m.segments.iter().zip(among).enumerate() {
        let left = (s.documents - a.hidden.count()) as u64;
        for p in &s.vectors {
            if left > 0 && left * 20 < s.documents as u64 {
                few.push((i, p));
            } else if left > 0 {
                let rows = p.count as u64;
                let starts = (0..rows).step_by(PIECE_ROWS as usize);
                pieces.extend(starts.map(|r| (i, rows_at(p, r..(r + PIECE_ROWS).min(rows), index))));
            }
        }
    }
    budget.spend(few.iter().map(|(_, p)| part_size(p.count) - p.count as u64 * ROW as u64).sum())?;
    let ends = fetch_all(ctx, few.iter().map(|(_, p)| tails_at(p, index)).collect()).await?;
    for ((i, p), end) in few.into_iter().zip(ends) {
        let rows = tails(&end).into_iter().enumerate().filter(|(_, t)| !among[i].hidden.contains(t.doc)).map(|(r, _)| r as u64);
        let mut ranges: Vec<std::ops::Range<u64>> = vec![];
        for r in rows {
            match ranges.last_mut() {
                // reading a few more is cheaper than another request
                Some(last) if r < last.end + 40 && r - last.start < PIECE_ROWS => last.end = r + 1,
                _ => ranges.push(r..r + 1),
            }
        }
        pieces.extend(ranges.into_iter().map(|r| (i, rows_at(p, r, index))));
    }
    budget.spend(pieces.iter().map(|(_, p)| p.2 - p.1).sum())?;

    let mut best: Vec<Vec<(f32, u32)>> = vec![vec![]; m.segments.len()];
    let mut read = futures::stream::iter(pieces.into_iter().map(|(i, part)| async move {
        Ok::<_, Error>((i, fetch_all(ctx, vec![part]).await?))
    }))
    .buffered(PARALLEL_PIECES);
    while let Some((i, bytes)) = read.try_next().await? {
        let (best, Among { hidden, ranks }) = (&mut best[i], &among[i]);
        query.compare(&bytes[0], |doc, score| {
            if hidden.contains(doc) || (best.len() == limit && best[limit - 1].0 > score) {
                return;
            }
            let rank = ranks[doc as usize];
            let at = best.partition_point(|b| b.0 > score || (b.0 == score && ranks[b.1 as usize] < rank));
            best.insert(at, (score, doc));
            best.truncate(limit);
        });
    }
    Ok(best)
}
