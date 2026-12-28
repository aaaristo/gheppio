//! Accepting batches and turning them into segments (DESIGN.md, section 5).

use std::collections::BTreeMap;
use std::time::Duration;

use rondine::prelude::*;
use rondine::ErrorKind;

use crate::engine::{self, Document};
use crate::model::*;
use crate::step;

/// Most bytes of waiting batches that go into one segment (to measure). A single larger batch is
/// taken alone.
const MAX_RUN_BYTES: u64 = 16 << 20;
const MAX_RUN_BATCHES: usize = 100;
/// After this many tries a batch is indexed alone, so that it can't take others down with it.
const TRIES_TOGETHER: u32 = 3;
/// After this many it is set aside.
const MAX_TRIES: u32 = 6;

/// Whether a conditional write failed because someone else was faster.
pub fn lost_race(e: &Error) -> bool {
    matches!(e.kind(), ErrorKind::Conflict | ErrorKind::PreconditionFailed)
}

/// Stores a batch and gives it the next sequence number.
pub async fn accept(ctx: &Ctx, index: &str, documents: &[Document]) -> Result<u64> {
    let bytes = serde_json::to_vec(documents)?;
    let (file, size) = (ctx.ulid(), bytes.len() as u64);
    ctx.bucket::<Files>().put(batch_path(index, file), bytes).content_type("application/json").await?;
    step("accept: file written")?;

    let table = ctx.table::<Record>();
    for attempt in 0..10u32 {
        let mut counter = table.get(&Record::item(index, COUNTER)).await?.or_not_found()?;
        let Data::Counter(last) = counter.data else { return Err(Error::internal("the counter is damaged")) };
        let sequence = last + 1;
        counter.data = Data::Counter(sequence);
        let batch = Batch { sequence, file, size, documents: documents.len() as u32 };
        let done = table
            .batch(Record::partition(&index.to_string()))
            .replace(&counter)
            .insert(&Record::new(index, ctx.now(), Data::Batch(batch)))
            .commit()
            .await;
        match done {
            Ok(_) => return Ok(sequence),
            Err(e) if lost_race(&e) => ctx.sleep(Duration::from_millis(20 << attempt.min(5))).await,
            Err(e) => return Err(e),
        }
    }
    Err(Error::unavailable("too many batches are being added to this index at once; try again"))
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
    step("index: started")?;
    let (mut doc, mut m) = manifest(ctx, index).await?;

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
    let tries = match table.get(&trial_key).await?.map(|d| d.into_inner().data) {
        Some(Data::Trial(t)) if t.sequence == first.sequence => t.tries,
        _ => 0,
    };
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

    if tries >= MAX_TRIES {
        // Its documents stay in the bucket, and the API reports it.
        m.set_aside.push(first.clone());
        m.applied = first.sequence;
    } else {
        // Fetched first: a bucket that is unavailable says nothing about the batch.
        let files = fetch(ctx, index, &run).await;
        if files.as_ref().is_err_and(|e| e.kind() != ErrorKind::NotFound) {
            return files.map(|_| true);
        }
        table.put(&Record::new(index, ctx.now(), Data::Trial(Trial { sequence: first.sequence, tries: tries + 1 }))).await?;
        step("index: try noted")?;

        let documents = parse(&files?)?;
        let segment = engine::build(&m.schema, &documents.values().collect::<Vec<_>>())?;
        step("index: segment built")?;
        let id = ctx.ulid();
        m.segments.push(SegmentEntry {
            id,
            size: segment.bytes.len() as u64,
            footer: segment.footer as u64,
            documents: segment.documents,
        });
        m.applied = last;
        ctx.bucket::<Files>().put(segment_path(index, id), segment.bytes).await?;
        step("index: segment uploaded")?;
    }

    doc.data = Data::Manifest(m.clone());
    match table.replace(&doc).await {
        // Someone else was faster. The uploaded file is not deleted here: after an unclear network
        // error, our own write may be the one that won. Clean-up (section 7) decides later.
        Err(e) if lost_race(&e) => return Ok(true),
        r => _ = r?,
    }
    step("index: manifest replaced")?;
    clean_up(ctx, index, &m, &run).await?;
    Ok(true)
}

async fn fetch(ctx: &Ctx, index: &str, run: &[Batch]) -> Result<Vec<Bytes>> {
    let mut out = vec![];
    for b in run {
        out.push(ctx.bucket::<Files>().get(batch_path(index, b.file)).await?.bytes);
    }
    Ok(out)
}

/// The documents of a run. When an `id` occurs twice, the later one wins.
fn parse(files: &[Bytes]) -> Result<BTreeMap<String, Document>> {
    let mut out = BTreeMap::new();
    for f in files {
        for d in serde_json::from_slice::<Vec<Document>>(f)? {
            out.insert(d.id.clone(), d);
        }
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
        step("clean up: file deleted")?;
        let row = Record::new(index, ctx.now(), Data::Batch(b.clone()));
        ctx.table::<Record>().delete(&Record::item(index, &row.item)).await?;
    }
    Ok(())
}
