//! Accepting batches and turning them into segments (DESIGN.md, section 5).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use rondine::prelude::*;
use rondine::ErrorKind;

use crate::engine::{self, Deleted, Document, Found, IndexSchema, PackDirectory};
use crate::model::*;
use crate::searching::fetch_all;
use crate::versions::{combine, Edit, Removed};
use crate::{embedder, meaning, step, upkeep};

/// Most bytes of waiting batches that go into one segment (to measure). A single larger batch is
/// taken alone.
const MAX_RUN_BYTES: u64 = 16 << 20;
const MAX_RUN_BATCHES: usize = 100;
/// After this many tries a batch is indexed alone, so that it can't take others down with it.
const TRIES_TOGETHER: u32 = 3;
/// After this many it is set aside.
const MAX_TRIES: u32 = 6;
/// Tries that begin sooner after the last one aren't counted. Several handlers often start on the
/// same batch at once, which says nothing about the batch.
const TRY_SPACING: Duration = Duration::from_secs(30);
/// How long a chain of messages has the index for itself. Longer than a round takes, and short because
/// nobody indexes for that long if the chain is lost.
const HOLD: Duration = Duration::from_secs(120);
/// Segments looked through at the same time for documents that are replaced.
const PARALLEL_SEGMENTS: usize = 4;

/// Stores a batch and gives it the next sequence number. A call with the same id as an earlier one
/// changes nothing and gets the earlier number: accepted again, it could undo newer changes.
pub async fn accept(ctx: &Ctx, index: &Index, changes: &Changes, call: Option<&str>) -> Result<u64> {
    if let Some(sequence) = earlier(ctx, index, call).await? {
        return Ok(sequence);
    }
    let bytes = serde_json::to_vec(changes)?;
    let (file, size) = (ctx.ulid(), bytes.len() as u64);
    ctx.bucket::<Files>().put(batch_path(index, file), bytes).content_type("application/json").await?;
    step("accept: file written").await?;

    let table = ctx.table::<Record>();
    for attempt in 0..10u32 {
        let mut counter = table.get(&Record::item(index, COUNTER)).await?.or_not_found()?;
        let Data::Counter(last) = counter.data else { return Err(Error::internal("the counter is damaged")) };
        let sequence = last + 1;
        counter.data = Data::Counter(sequence);
        let batch = Batch { sequence, file, size, documents: (changes.put.len() + changes.delete.len()) as u32 };
        let mut write = table
            .batch(Record::partition(&index.name))
            .replace(&counter)
            .insert(&Record::new(index, ctx.now(), Data::Batch(batch)));
        if let Some(id) = call {
            write = write.insert(&Record::call(index, ctx.now(), id, sequence));
        }
        match write.commit().await {
            Ok(_) => {
                step("accept: batch noted").await?;
                return Ok(sequence);
            }
            Err(e) if lost_race(&e) => {
                // perhaps to the same call, or to our own write after an unclear network error
                if let Some(sequence) = earlier(ctx, index, call).await? {
                    return Ok(sequence);
                }
                ctx.sleep(Duration::from_millis(20 << attempt.min(5))).await
            }
            Err(e) => return Err(e),
        }
    }
    Err(Error::unavailable("too many batches are being added to this index at once; try again"))
}

async fn earlier(ctx: &Ctx, index: &Index, call: Option<&str>) -> Result<Option<u64>> {
    let Some(id) = call else { return Ok(None) };
    let row = ctx.table::<Record>().get(&Record::item(index, &format!("{CALL_PREFIX}{id}"))).await?;
    Ok(row.and_then(|r| if let Data::Call(sequence) = r.data { Some(sequence) } else { None }))
}

#[on_change(Record)]
pub async fn record_changed(ctx: Ctx, change: Change<Record>) -> Result<()> {
    if let Change::Upsert(r) = change {
        if matches!(r.data, Data::Batch(_)) {
            let index = r.owner().ok_or_else(|| Error::internal("a batch without an index"))?;
            ctx.send(IndexBatches { index, chain: ctx.ulid() }).await?;
        }
        if let Data::Deleted(d) = &r.data {
            ctx.send(RemoveIndex { index: Index { name: r.index.clone(), id: d.id } }).await?;
        }
    }
    Ok(())
}

/// Finds batches whose message got lost.
#[schedule(cron = "*/5 * * * *", run = once_globally)]
pub async fn requeue_waiting(ctx: Ctx, _tick: Tick) -> Result<()> {
    let old = ctx.now() - 2.minutes();
    let mut waiting = ctx.table::<Record>().query(Record::by_kind(&"batch".to_string())).sort_key(SortKey::lt(&old)).stream();
    let mut indexes = BTreeSet::new();
    while let Some(r) = waiting.try_next().await? {
        let Some(index) = r.owner() else { continue };
        if indexes.insert(index.clone()) {
            ctx.send(IndexBatches { index, chain: ctx.ulid() }).await?;
        }
    }
    Ok(())
}

#[on_message]
pub async fn index_batches(ctx: Ctx, msg: IndexBatches) -> Result<()> {
    let index = msg.index.clone();
    unless_deleted(&ctx, &index, run(&ctx, msg).await).await
}

pub(crate) async fn run(ctx: &Ctx, msg: IndexBatches) -> Result<()> {
    // Each round either moves the index forward or finds that another handler did.
    for _ in 0..5 {
        if !hold(ctx, &msg).await? {
            return Ok(()); // the other chain looks once more after it gives up its hold
        }
        if !index_once(ctx, &msg.index).await? {
            step("index: nothing waits").await?;
            let table = ctx.table::<Record>();
            table.delete(&Record::item(&msg.index, INDEXING)).await?;
            step("index: hold given up").await?;
            // A batch may have come after the last look, and its message may have found the hold.
            if !behind(ctx, &msg.index).await? {
                return Ok(());
            }
        }
    }
    ctx.send(msg).await // more is waiting: continue with fresh time and memory
}

/// Takes the index for this chain of messages, or keeps it. `false` if another chain has it. If a chain is
/// lost, the hold ends by itself and `requeue_waiting` starts another.
async fn hold(ctx: &Ctx, msg: &IndexBatches) -> Result<bool> {
    let table = ctx.table::<Record>();
    for _ in 0..5 {
        let now = ctx.now();
        let new = Data::Indexing(Indexing { holder: msg.chain, until: now + HOLD });
        let taken = match table.get(&Record::item(&msg.index, INDEXING)).await? {
            // a late message must leave nothing behind for an index that is gone
            None if is_deleted(ctx, &msg.index).await? => return Ok(false),
            None => table.insert(&Record::new(&msg.index, now, new)).await.map(|_| ()),
            Some(mut doc) => {
                if let Data::Indexing(i) = &doc.data {
                    let mine = i.holder == msg.chain;
                    if !mine && i.until > now {
                        return Ok(false);
                    }
                    if mine && i.until > now + HOLD / 2 {
                        return Ok(true);
                    }
                }
                doc.data = new;
                table.replace(&doc).await.map(|_| ())
            }
        };
        match taken {
            Ok(()) => return Ok(true),
            // perhaps to our own write, after an unclear network error: look again
            Err(e) if lost_race(&e) => {}
            Err(e) => return Err(e),
        }
    }
    Err(Error::unavailable("too many handlers want to index at once"))
}

/// Whether batches were accepted that the index doesn't include. Unlike a query, reading single rows
/// is certain to see the latest writes.
async fn behind(ctx: &Ctx, index: &Index) -> Result<bool> {
    let counter = ctx.table::<Record>().get(&Record::item(index, COUNTER)).await?.or_not_found()?;
    let Data::Counter(last) = counter.data else { return Err(Error::internal("the counter is damaged")) };
    Ok(manifest(ctx, index).await?.1.applied < last)
}

/// The first batches whose rows are still there, in order.
async fn waiting(ctx: &Ctx, index: &Index, limit: usize) -> Result<Vec<Batch>> {
    let table = ctx.table::<Record>();
    let rows = table.query(Record::partition(&index.name)).sort_key(SortKey::begins_with(&index.item(BATCH_PREFIX))).limit(limit).await?;
    Ok(rows.items.iter().filter_map(|r| if let Data::Batch(b) = &r.data { Some(b.clone()) } else { None }).collect())
}

/// Indexes the next waiting batches. `false` if there are none.
async fn index_once(ctx: &Ctx, index: &Index) -> Result<bool> {
    let table = ctx.table::<Record>();
    step("index: started").await?;
    let (doc, mut m) = manifest(ctx, index).await?;

    let batches = waiting(ctx, index, MAX_RUN_BATCHES).await?;
    let (finished, waiting): (Vec<_>, Vec<_>) = batches.into_iter().partition(|b| b.sequence <= m.applied);
    // left behind when a handler stopped after replacing the manifest
    clean_up(ctx, index, &m, &finished).await?;
    let Some(first) = waiting.first().cloned() else { return Ok(!finished.is_empty()) };
    if first.sequence != m.applied + 1 {
        // Numbers have no gaps, so this read was incomplete. Skipping would lose a batch.
        return Err(Error::unavailable(format!("index `{index}`: batch {} is not visible yet", m.applied + 1)));
    }

    let trial_key = Record::item(index, TRIAL);
    let trial = match table.get(&trial_key).await?.map(|d| d.into_inner().data) {
        Some(Data::Trial(t)) if t.sequence == first.sequence => Some(t),
        _ => None,
    };
    let tries = trial.map_or(0, |t| t.tries);
    let mut run = vec![];
    let mut size = 0;
    for (b, expected) in waiting.into_iter().zip(first.sequence..) {
        size += b.size;
        let full = !run.is_empty() && (size > MAX_RUN_BYTES || tries >= TRIES_TOGETHER);
        if full || b.sequence != expected {
            break;
        }
        run.push(b);
    }
    let last = run.last().map_or(first.sequence, |b| b.sequence);

    let mut shares = BTreeSet::new();
    let counts = trial.is_none_or(|t| ctx.now() - TRY_SPACING >= t.began);
    if tries >= MAX_TRIES && counts {
        // Its documents stay in the bucket, and the API reports it.
        m.set_aside.push(first.clone());
        m.applied = first.sequence;
    } else {
        // Fetched first: a bucket that is unavailable says nothing about the batch.
        let files = fetch(ctx, index, &run).await;
        if files.as_ref().is_err_and(|e| e.kind() != ErrorKind::NotFound) {
            return files.map(|_| true);
        }
        if counts {
            let trial = Trial { sequence: first.sequence, tries: tries + 1, began: ctx.now() };
            table.put(&Record::new(index, ctx.now(), Data::Trial(trial))).await?;
        }
        step("index: try noted").await?;

        let memory = embedder::building();
        let mut changes = combine(parse(&files?)?);
        let older = find_older(ctx, index, &m, &changes).await?;
        let mut removed = removed(ctx, index, &m).await?;
        let before = removed.clone();
        let mut stored: BTreeMap<String, u64> = BTreeMap::new();
        for (id, version) in older.iter().flat_map(|o| &o.documents).filter_map(|(id, f)| Some((id, f.version?))) {
            stored.insert(id.clone(), version);
        }
        changes.retain(|id, c| !c.is_outdated(stored.get(id).copied().or_else(|| removed.version(id))));

        let documents: Vec<&Document> = changes.values().filter_map(|c| c.document.as_ref()).collect();
        let built = if documents.is_empty() { None } else { Some(engine::build(&m.schema, &documents)?) };
        step("index: segment built").await?;

        let mut replaced = BTreeMap::new();
        if m.schema.meaning.is_some() {
            for o in &older {
                replaced.extend(o.documents.iter().map(|(id, f)| (id.clone(), (m.segments[o.segment].clone(), f.doc))));
            }
        }
        delete(ctx, index, &mut m, older, &changes).await?;
        removed.update(&changes, ctx.now());
        if removed != before {
            m.removed = None;
            if !removed.is_empty() {
                let file = ctx.ulid();
                ctx.bucket::<Files>().put(removed_path(index, file), serde_json::to_vec(&removed)?).await?;
                m.removed = Some(file);
            }
        }
        step("index: deletes uploaded").await?;
        if let Some(segment) = built {
            let mut entry = upkeep::upload(ctx, index, segment).await?;
            if let Some(meaning) = &m.schema.meaning {
                shares = meaning::attach_new(ctx, index, meaning, &documents, &replaced, &mut entry).await?;
            }
            m.segments.push(entry);
        }
        drop(memory);
        m.applied = last;
        step("index: segment uploaded").await?;
    }

    if !commit(ctx, index, doc, m.clone()).await? {
        // Someone else was faster. The uploaded files are not deleted here: after an unclear network
        // error, our own write may be the one that won. Clean-up (section 7) decides later. The
        // work itself succeeded, so it doesn't count against the batch.
        table.delete(&trial_key).await?;
        return Ok(true);
    }
    step("index: manifest replaced").await?;
    if upkeep::choose(&m).is_some() {
        ctx.send(MergeSegments { index: index.clone() }).await?;
    }
    meaning::queue(ctx, index, shares).await?;
    clean_up(ctx, index, &m, &run).await?;
    Ok(true)
}

/// Documents of one segment that a run changes.
struct Older {
    /// Place of the segment in the manifest.
    segment: usize,
    deleted: Deleted,
    documents: Vec<(String, Found)>,
}

/// Finds the current versions of the documents that `changes` mentions.
async fn find_older(ctx: &Ctx, index: &Index, m: &Manifest, changes: &BTreeMap<String, Edit>) -> Result<Vec<Older>> {
    let ids: Vec<&str> = changes.keys().map(String::as_str).collect();
    let versions = changes.values().any(|c| c.version.is_some() && !c.forced);
    // not all at once, because each needs the segment's dictionary in memory
    let mut out = vec![];
    for (group, entries) in m.segments.chunks(PARALLEL_SEGMENTS).enumerate() {
        let found = entries.iter().map(|s| find_in(ctx, index, &m.schema, s, &ids, versions));
        for (i, found) in futures::future::try_join_all(found).await?.into_iter().enumerate() {
            if let Some((deleted, found)) = found {
                let documents = found.into_iter().map(|f| (ids[f.id].to_string(), f)).collect();
                out.push(Older { segment: group * PARALLEL_SEGMENTS + i, deleted, documents });
            }
        }
    }
    Ok(out)
}

/// The documents of one segment with these `id`s that are still valid, if there are any.
async fn find_in(
    ctx: &Ctx,
    index: &Index,
    schema: &IndexSchema,
    s: &SegmentEntry,
    ids: &[&str],
    versions: bool,
) -> Result<Option<(Deleted, Vec<Found>)>> {
    let path = segment_path(index, s.id);
    let part = |start: u64, end: u64| (path.clone(), start, end);
    let footer = fetch_all(ctx, vec![part(s.size - s.footer, s.size)]).await?;
    let dir = PackDirectory::from_footer(s.size as usize, &footer[0])?;
    let mut found = loop {
        if let Some(found) = engine::find(schema, &dir, ids, versions)? {
            break found;
        }
        let missing = dir.take_missing();
        let parts = missing.iter().map(|r| part(r.start as u64, r.end as u64)).collect();
        for (r, bytes) in missing.iter().zip(fetch_all(ctx, parts).await?) {
            dir.supply(r.start, &bytes);
        }
    };
    if found.is_empty() {
        return Ok(None);
    }
    let deleted = upkeep::deleted(ctx, index, s).await?;
    found.retain(|f| !deleted.contains(f.doc));
    Ok((!found.is_empty()).then_some((deleted, found)))
}

/// Marks the older versions of changed documents as deleted, in a new file that `m` then refers to.
async fn delete(ctx: &Ctx, index: &Index, m: &mut Manifest, mut older: Vec<Older>, changes: &BTreeMap<String, Edit>) -> Result<()> {
    older.retain_mut(|o| {
        let before = o.deleted.count();
        o.documents.iter().filter(|(id, _)| changes.contains_key(id)).for_each(|(_, f)| o.deleted.insert(f.doc));
        o.deleted.count() > before
    });
    let deleted: Vec<_> = older.iter().map(|o| &o.deleted).collect();
    for (o, deletes) in older.iter().zip(upkeep::upload_deletes(ctx, index, &deleted).await?) {
        m.segments[o.segment].deletes = Some(deletes);
    }
    upkeep::drop_empty(m);
    Ok(())
}

async fn removed(ctx: &Ctx, index: &Index, m: &Manifest) -> Result<Removed> {
    match m.removed {
        None => Ok(Removed::default()),
        Some(file) => Ok(serde_json::from_slice(&ctx.bucket::<Files>().get(removed_path(index, file)).await?.bytes)?),
    }
}

async fn fetch(ctx: &Ctx, index: &Index, run: &[Batch]) -> Result<Vec<Bytes>> {
    let mut out = vec![];
    for b in run {
        out.push(ctx.bucket::<Files>().get(batch_path(index, b.file)).await?.bytes);
    }
    Ok(out)
}

fn parse(files: &[Bytes]) -> Result<Vec<Changes>> {
    files.iter().map(|f| Ok(serde_json::from_slice(f)?)).collect()
}

/// Removes batches that the manifest covers: the file first, so that a crash in between leaves the
/// row to find it by. Files of batches that were set aside are kept.
async fn clean_up(ctx: &Ctx, index: &Index, m: &Manifest, finished: &[Batch]) -> Result<()> {
    for b in finished.iter().filter(|b| b.sequence <= m.applied) {
        if !m.set_aside.iter().any(|s| s.sequence == b.sequence) {
            ctx.bucket::<Files>().delete(batch_path(index, b.file)).await?;
        }
        step("clean up: file deleted").await?;
        let row = Record::new(index, ctx.now(), Data::Batch(b.clone()));
        ctx.table::<Record>().delete(&Record::shared(&index.name, &row.item)).await?;
    }
    Ok(())
}
