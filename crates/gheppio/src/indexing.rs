//! Accepting batches and turning them into segments (DESIGN.md, section 5).

use std::collections::BTreeMap;
use std::time::Duration;

use rondine::prelude::*;
use rondine::ErrorKind;

use crate::engine::{self, Document, IndexSchema, PackDirectory};
use crate::model::*;
use crate::searching::fetch_all;
use crate::{step, upkeep};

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
/// Segments looked through at the same time for documents that are replaced.
const PARALLEL_SEGMENTS: usize = 4;

/// Stores a batch and gives it the next sequence number. A call with the same id as an earlier one
/// changes nothing and gets the earlier number: accepted again, it could undo newer changes.
pub async fn accept(ctx: &Ctx, index: &str, changes: &Changes, call: Option<&str>) -> Result<u64> {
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
            .batch(Record::partition(&index.to_string()))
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

async fn earlier(ctx: &Ctx, index: &str, call: Option<&str>) -> Result<Option<u64>> {
    let Some(id) = call else { return Ok(None) };
    let row = ctx.table::<Record>().get(&Record::item(index, &format!("{CALL_PREFIX}{id}"))).await?;
    Ok(row.and_then(|r| if let Data::Call(sequence) = r.data { Some(sequence) } else { None }))
}

#[on_change(Record)]
pub async fn record_changed(ctx: Ctx, change: Change<Record>) -> Result<()> {
    if let Change::Upsert(r) = change {
        if matches!(r.data, Data::Batch(_)) {
            ctx.send(IndexBatches { index: r.index.clone() }).await?;
        }
    }
    Ok(())
}

/// Finds batches whose message got lost.
#[schedule(cron = "*/5 * * * *", run = once_globally)]
pub async fn requeue_waiting(ctx: Ctx, _tick: Tick) -> Result<()> {
    let old = ctx.now() - 2.minutes();
    let mut waiting = ctx.table::<Record>().query(Record::by_kind(&"batch".to_string())).sort_key(SortKey::lt(&old)).stream();
    let mut indexes = std::collections::BTreeSet::new();
    while let Some(r) = waiting.try_next().await? {
        if indexes.insert(r.index.clone()) {
            ctx.send(IndexBatches { index: r.index.clone() }).await?;
        }
    }
    Ok(())
}

#[on_message]
pub async fn index_batches(ctx: Ctx, msg: IndexBatches) -> Result<()> {
    run(&ctx, msg).await
}

pub(crate) async fn run(ctx: &Ctx, msg: IndexBatches) -> Result<()> {
    // Each round either moves the index forward or finds that another handler did.
    for _ in 0..5 {
        if !index_once(ctx, &msg.index).await? {
            return Ok(());
        }
    }
    ctx.send(msg).await // more is waiting: continue with fresh time and memory
}

/// Indexes the next waiting batches. `false` if there are none.
async fn index_once(ctx: &Ctx, index: &str) -> Result<bool> {
    let table = ctx.table::<Record>();
    step("index: started").await?;
    let (doc, mut m) = manifest(ctx, index).await?;

    let rows = table
        .query(Record::partition(&index.to_string()))
        .sort_key(SortKey::begins_with(BATCH_PREFIX))
        .limit(MAX_RUN_BATCHES)
        .await?;
    let batches: Vec<Batch> =
        rows.items.iter().filter_map(|r| if let Data::Batch(b) = &r.data { Some(b.clone()) } else { None }).collect();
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

    let counts = trial.is_none_or(|t| ctx.now() - TRY_SPACING >= t.began);
    let mut retired = vec![];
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

        let changes = parse(&files?)?;
        let documents: Vec<&Document> = changes.values().flatten().collect();
        let built = if documents.is_empty() { None } else { Some(engine::build(&m.schema, &documents)?) };
        step("index: segment built").await?;

        let ids: Vec<&str> = changes.keys().map(String::as_str).collect();
        retired = delete(ctx, index, &mut m, &ids).await?;
        step("index: deletes uploaded").await?;
        if let Some(segment) = built {
            m.segments.push(upkeep::upload(ctx, index, segment).await?);
        }
        m.applied = last;
        step("index: segment uploaded").await?;
    }

    if !commit(ctx, index, doc, m.clone(), retired).await? {
        // Someone else was faster. The uploaded files are not deleted here: after an unclear network
        // error, our own write may be the one that won. Clean-up (section 7) decides later. The
        // work itself succeeded, so it doesn't count against the batch.
        table.delete(&trial_key).await?;
        return Ok(true);
    }
    step("index: manifest replaced").await?;
    if upkeep::choose(&m).is_some() {
        ctx.send(MergeSegments { index: index.into() }).await?;
    }
    clean_up(ctx, index, &m, &run).await?;
    Ok(true)
}

/// Marks older versions of these documents as deleted, in new files that `m` then refers to.
/// Returns the files it no longer refers to.
async fn delete(ctx: &Ctx, index: &str, m: &mut Manifest, ids: &[&str]) -> Result<Vec<String>> {
    // not all at once, because each needs the segment's dictionary in memory
    let mut changed = vec![];
    for (group, entries) in m.segments.chunks(PARALLEL_SEGMENTS).enumerate() {
        let found = entries.iter().map(|s| delete_in(ctx, index, &m.schema, s, ids));
        let found = futures::future::try_join_all(found).await?;
        changed.extend(found.into_iter().enumerate().filter_map(|(i, d)| Some((group * PARALLEL_SEGMENTS + i, d?))));
    }
    let mut retired = vec![];
    for (i, deletes) in changed {
        let s = &mut m.segments[i];
        retired.extend(s.deletes.take().map(|old| deletes_path(index, old.file)));
        s.deletes = Some(deletes);
    }
    retired.extend(upkeep::drop_empty(index, m));
    Ok(retired)
}

async fn delete_in(ctx: &Ctx, index: &str, schema: &IndexSchema, s: &SegmentEntry, ids: &[&str]) -> Result<Option<Deletes>> {
    let path = segment_path(index, s.id);
    let part = |start: u64, end: u64| (path.clone(), start, end);
    let footer = fetch_all(ctx, vec![part(s.size - s.footer, s.size)]).await?;
    let dir = PackDirectory::from_footer(s.size as usize, &footer[0])?;
    let found = loop {
        if let Some(found) = engine::find(schema, &dir, ids.iter().copied())? {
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
    let mut deleted = upkeep::deleted(ctx, index, s).await?;
    let before = deleted.count();
    found.into_iter().for_each(|d| deleted.insert(d));
    match deleted.count() > before {
        true => upkeep::upload_deletes(ctx, index, &deleted).await.map(Some),
        false => Ok(None),
    }
}

async fn fetch(ctx: &Ctx, index: &str, run: &[Batch]) -> Result<Vec<Bytes>> {
    let mut out = vec![];
    for b in run {
        out.push(ctx.bucket::<Files>().get(batch_path(index, b.file)).await?.bytes);
    }
    Ok(out)
}

/// What happens to each document of a run: its new content, or `None` to delete it. The latest
/// change wins.
fn parse(files: &[Bytes]) -> Result<BTreeMap<String, Option<Document>>> {
    let mut out = BTreeMap::new();
    for f in files {
        let c = serde_json::from_slice::<Changes>(f)?;
        out.extend(c.put.into_iter().map(|d| (d.id.clone(), Some(d))));
        out.extend(c.delete.into_iter().map(|id| (id, None)));
    }
    Ok(out)
}

/// Removes batches that the manifest covers: the file first, so that a crash in between leaves the
/// row to find it by. Files of batches that were set aside are kept.
async fn clean_up(ctx: &Ctx, index: &str, m: &Manifest, finished: &[Batch]) -> Result<()> {
    for b in finished.iter().filter(|b| b.sequence <= m.applied) {
        if !m.set_aside.iter().any(|s| s.sequence == b.sequence) {
            ctx.bucket::<Files>().delete(batch_path(index, b.file)).await?;
        }
        step("clean up: file deleted").await?;
        let row = Record::new(index, ctx.now(), Data::Batch(b.clone()));
        ctx.table::<Record>().delete(&Record::item(index, &row.item)).await?;
    }
    Ok(())
}
