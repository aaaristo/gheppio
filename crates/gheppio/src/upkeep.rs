//! Merging segments and deleting files that are no longer needed (DESIGN.md, section 7).

use std::collections::{BTreeMap, BTreeSet};

use rondine::prelude::*;

use crate::engine::{self, deleted_since, Deleted};
use crate::model::*;
use crate::searching::fetch_all;
use crate::{embedder, meaning, step};

/// Largest segment that merging makes, and most bytes it reads (to measure).
const MAX_SEGMENT: u64 = 16 << 20;
/// Segments up to this size are all "small"; each further level is four times as large.
const SMALL: u64 = 256 << 10;
/// How many segments of a level start a merge, and most that one merge takes.
const START: usize = 4;
const MOST: usize = 16;

/// Bytes of a segment that belong to documents still valid, roughly.
fn live(s: &SegmentEntry) -> u64 {
    s.size * (s.documents - s.deleted()) as u64 / s.documents.max(1) as u64
}

/// The segments to merge next, if any. Merging only similar sizes keeps the number of times a
/// document is copied small.
pub fn choose(m: &Manifest) -> Option<Vec<Ulid>> {
    let mut levels: BTreeMap<u32, Vec<&SegmentEntry>> = BTreeMap::new();
    for s in &m.segments {
        levels.entry((live(s) / SMALL).max(1).ilog(4)).or_default().push(s);
    }
    for mut level in levels.into_values().filter(|l| l.len() >= START) {
        level.sort_by_key(|s| s.size);
        let (mut total, mut vectors) = (0, 0);
        let fits = level.iter().take(MOST).take_while(|s| {
            total += s.size;
            vectors += meaning::size(s);
            total <= MAX_SEGMENT && vectors <= MAX_SEGMENT
        });
        let chosen: Vec<_> = fits.map(|s| s.id).collect();
        if chosen.len() >= 2 {
            return Some(chosen);
        }
    }
    // one with many deleted documents is rewritten without them
    m.segments.iter().find(|s| s.deleted() as u64 * 3 > s.documents as u64).map(|s| vec![s.id])
}

#[on_message]
pub async fn merge_segments(ctx: Ctx, msg: MergeSegments) -> Result<()> {
    unless_deleted(&ctx, &msg.index, merge(&ctx, &msg.index).await).await
}

pub(crate) async fn merge(ctx: &Ctx, index: &Index) -> Result<()> {
    let (_, m) = manifest(ctx, index).await?;
    let Some(chosen) = choose(&m) else { return Ok(()) };
    let entries: Vec<_> = m.segments.iter().filter(|s| chosen.contains(&s.id)).cloned().collect();
    let memory = embedder::building();
    let (mut inputs, mut then) = (vec![], vec![]);
    for s in &entries {
        let deleted = deleted(ctx, index, s).await?;
        let file = ctx.bucket::<Files>().get(segment_path(index, s.id)).await;
        match file {
            Ok(f) => inputs.push((f.bytes.into(), s.footer as usize, deleted.clone())),
            // another merge replaced it over an hour ago
            Err(e) if e.kind() == rondine::ErrorKind::NotFound => return Err(Error::unavailable(e.to_string())),
            Err(e) => return Err(e),
        }
        then.push(deleted);
    }
    let merged = engine::merge(inputs)?;
    step("merge: segment built").await?;
    let new = upload(ctx, index, merged).await?;
    step("merge: segment uploaded").await?;
    drop(memory);

    let mut of: Vec<SegmentEntry> = vec![];
    let mut found = (None, vec![]);
    for _ in 0..10 {
        let (doc, mut m) = manifest(ctx, index).await?;
        let current: Vec<_> = m.segments.iter().filter(|s| chosen.contains(&s.id)).cloned().collect();
        if current.len() != entries.len() {
            return Ok(()); // another merge was faster; clean-up removes our file
        }
        // Vectors that were made meanwhile move along, too.
        let same = |a: &SegmentEntry, b: &SegmentEntry| (&a.texts, &a.vectors) == (&b.texts, &b.vectors);
        if m.schema.meaning.is_some() && (of.len() != current.len() || !of.iter().zip(&current).all(|(a, b)| same(a, b))) {
            found = meaning::merge(ctx, index, &current, &then).await?;
            of = current.clone();
            step("merge: vectors uploaded").await?;
        }
        // Batches indexed meanwhile may have deleted some of the documents.
        let mut entry = new.clone();
        (entry.texts, entry.vectors) = found.clone();
        if current != entries {
            let mut both = vec![];
            for (s, then) in current.iter().zip(&then) {
                both.push((then.clone(), deleted(ctx, index, s).await?));
            }
            entry.deletes = upload_deletes(ctx, index, &[&deleted_since(&both)]).await?.pop();
            step("merge: deletes uploaded").await?;
        }
        m.segments.retain(|s| !chosen.contains(&s.id));
        m.segments.push(entry);
        drop_empty(&mut m);
        let more = choose(&m).is_some();
        if commit(ctx, index, doc, m).await? {
            step("merge: manifest replaced").await?;
            if more {
                ctx.send(MergeSegments { index: index.clone() }).await?;
            }
            return Ok(());
        }
    }
    Err(Error::unavailable("the index changed too often to finish a merge"))
}

/// Unlists segments without valid documents.
pub(crate) fn drop_empty(m: &mut Manifest) {
    m.segments.retain(|s| s.deleted() < s.documents);
}

pub(crate) async fn deleted(ctx: &Ctx, index: &Index, s: &SegmentEntry) -> Result<Deleted> {
    match &s.deletes {
        None => Ok(Deleted::none(s.documents)),
        Some(d) => {
            let part = (deletes_path(index, d.file), d.at, d.at + Deleted::file_size(s.documents));
            Deleted::from_bytes(s.documents, &fetch_all(ctx, vec![part]).await?[0])
        }
    }
}

pub(crate) async fn upload(ctx: &Ctx, index: &Index, s: engine::Segment) -> Result<SegmentEntry> {
    let id = ctx.ulid();
    let entry =
        SegmentEntry { id, size: s.bytes.len() as u64, footer: s.footer as u64, documents: s.documents, deletes: None, texts: None, vectors: vec![], group: 0 };
    ctx.bucket::<Files>().put(segment_path(index, id), s.bytes).await?;
    Ok(entry)
}

/// Stores the deleted documents of several segments in one file.
pub(crate) async fn upload_deletes(ctx: &Ctx, index: &Index, segments: &[&Deleted]) -> Result<Vec<Deletes>> {
    let file = ctx.ulid();
    let mut bytes = vec![];
    let mut out = vec![];
    for d in segments {
        out.push(Deletes { file, at: bytes.len() as u64, count: d.count() });
        bytes.extend(d.to_bytes());
    }
    if !bytes.is_empty() {
        ctx.bucket::<Files>().put(deletes_path(index, file), bytes).await?;
    }
    Ok(out)
}

/// Hourly, for every index.
#[schedule(cron = "17 * * * *", run = once_globally)]
pub async fn clean_all(ctx: Ctx, _tick: Tick) -> Result<()> {
    let mut all = ctx.table::<Record>().query(Record::by_kind(&MANIFEST.to_string())).stream();
    while let Some(r) = all.try_next().await? {
        let Data::Manifest(m) = &r.data else { continue };
        ctx.send(CleanUp { index: Index { name: r.index.clone(), id: m.id } }).await?;
    }
    // what a run uploaded while its index was being deleted, and in case the first message got lost
    let mut deleted = ctx.table::<Record>().query(Record::by_kind(&DELETED.to_string())).stream();
    while let Some(r) = deleted.try_next().await? {
        if let Some(index) = r.owner() {
            ctx.send(RemoveIndex { index }).await?;
        }
    }
    Ok(())
}

#[on_message]
pub async fn clean_index(ctx: Ctx, msg: CleanUp) -> Result<()> {
    let done = async {
        clean(&ctx, &msg.index).await?;
        meaning::queue_all(&ctx, &msg.index).await?;
        // in case the message that asks for a merge got lost
        ctx.send(MergeSegments { index: msg.index.clone() }).await
    };
    unless_deleted(&ctx, &msg.index, done.await).await
}

/// Files, and rows, of a deleted index that one run removes, and how many at the same time.
const REMOVED_AT_ONCE: usize = if cfg!(test) { 3 } else { 500 };
const PARALLEL_REMOVALS: usize = 16;

#[on_message]
pub async fn remove_index(ctx: Ctx, msg: RemoveIndex) -> Result<()> {
    remove(&ctx, msg).await
}

/// Removes some of what is stored of a deleted index, and asks for another run if there is more.
pub(crate) async fn remove(ctx: &Ctx, msg: RemoveIndex) -> Result<()> {
    let index = &msg.index;
    let (table, bucket) = (ctx.table::<Record>(), ctx.bucket::<Files>());
    let deleted_key = Record::shared(&index.name, &format!("{DELETED_PREFIX}{}", index.id));
    let Some(deleted) = table.get(&deleted_key).await? else { return Ok(()) };

    let page = bucket.list(&format!("{}/", index.folder()), None).await?;
    let files: Vec<_> = page.items.into_iter().map(|b| b.key).take(REMOVED_AT_ONCE).collect();
    let more_files = !files.is_empty();
    let mut removals = futures::stream::iter(files.into_iter().map(|path| bucket.delete(path))).buffer_unordered(PARALLEL_REMOVALS);
    while removals.try_next().await?.is_some() {
        step("remove: file deleted").await?;
    }
    if more_files {
        return ctx.send(msg).await; // until none is left
    }

    let rows = table.query(Record::partition(&index.name)).sort_key(SortKey::begins_with(&index.item(""))).limit(REMOVED_AT_ONCE).await?;
    let more_rows = !rows.items.is_empty();
    let keys: Vec<_> = rows.items.iter().map(|r| Record::shared(&index.name, &r.item)).collect();
    let table = &table;
    let mut removals =
        std::pin::pin!(futures::stream::iter(keys).map(|key| async move { table.delete(&key).await }).buffer_unordered(PARALLEL_REMOVALS));
    while removals.try_next().await?.is_some() {
        step("remove: row deleted").await?;
    }
    if more_rows {
        return ctx.send(msg).await;
    }

    // Work that ran during the deletion may still store something. None takes an hour.
    if deleted.created_at < ctx.now() - 1.hours() {
        if let Data::Deleted(DeletedIndex { call: Some(call), .. }) = &deleted.data {
            table.delete(&Record::shared(&index.name, &format!("{DELETED_BY_PREFIX}{call}"))).await?;
            step("remove: call forgotten").await?;
        }
        table.delete(&deleted_key).await?;
    }
    Ok(())
}

pub(crate) async fn clean(ctx: &Ctx, index: &Index) -> Result<()> {
    let (table, bucket) = (ctx.table::<Record>(), ctx.bucket::<Files>());
    let partition = || Record::partition(&index.name);
    let old = ctx.now() - 1.hours();

    // Listed before reading what is in use, so that a file that comes into use meanwhile is kept.
    let mut candidates = vec![];
    let mut cursor = None;
    loop {
        let page = bucket.list(&format!("{}/", index.folder()), cursor).await?;
        candidates.extend(page.items.into_iter().map(|b| b.key).filter(|key| {
            let id = key.rsplit('/').next().and_then(|id| id.parse::<Ulid>().ok());
            id.is_some_and(|id| (id.timestamp_ms() as i64) < old.as_millis())
        }));
        cursor = page.cursor;
        if cursor.is_none() {
            break;
        }
    }

    // Files move from rows to the manifest (a batch that is set aside) and from the manifest to
    // rows (a retired segment). Reading the manifest before and after the rows sees both.
    let mut used = BTreeSet::new();
    let (_, before) = manifest(ctx, index).await?;
    let (mut expired, mut calls) = (vec![], vec![]);
    let mut rows = table.query(partition()).sort_key(SortKey::begins_with(&index.item(""))).stream();
    while let Some(r) = rows.try_next().await? {
        match &r.data {
            Data::Batch(b) => _ = used.insert(batch_path(index, b.file)),
            Data::Retired(_) if r.created_at < old => expired.push(r.into_inner()),
            Data::Retired(l) => used.extend(l.iter().cloned()),
            Data::Call(_) if r.created_at < old => calls.push(r.item.clone()),
            _ => {}
        }
    }
    let (_, after) = manifest(ctx, index).await?;
    for m in [before, after] {
        used.extend(m.files(index));
        used.extend(m.set_aside.iter().map(|b| batch_path(index, b.file)));
    }

    // calls are repeated within minutes, or not at all
    for r in calls {
        table.delete(&Record::shared(&index.name, &r)).await?;
    }
    // the files first, so that a crash in between leaves the row to find them by
    for r in &expired {
        let Data::Retired(l) = &r.data else { continue };
        for path in l {
            bucket.delete(path.clone()).await?;
        }
        step("clean up: retired files deleted").await?;
        table.delete(&Record::shared(&index.name, &r.item)).await?;
    }
    for path in candidates.into_iter().filter(|p| !used.contains(p)) {
        bucket.delete(path).await?;
        step("clean up: abandoned file deleted").await?;
    }
    Ok(())
}
