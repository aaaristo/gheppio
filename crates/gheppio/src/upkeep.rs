//! Merging segments and deleting files that are no longer needed (DESIGN.md, section 7).

use std::collections::{BTreeMap, BTreeSet};

use rondine::prelude::*;

use crate::engine::{self, deleted_since, Deleted};
use crate::model::*;
use crate::step;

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
        let mut total = 0;
        let fits = level.iter().take(MOST).take_while(|s| {
            total += s.size;
            total <= MAX_SEGMENT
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
    merge(&ctx, &msg.index).await
}

pub(crate) async fn merge(ctx: &Ctx, index: &str) -> Result<()> {
    let (_, m) = manifest(ctx, index).await?;
    let Some(chosen) = choose(&m) else { return Ok(()) };
    let entries: Vec<_> = m.segments.iter().filter(|s| chosen.contains(&s.id)).cloned().collect();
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

    for _ in 0..10 {
        let (doc, mut m) = manifest(ctx, index).await?;
        let current: Vec<_> = m.segments.iter().filter(|s| chosen.contains(&s.id)).cloned().collect();
        if current.len() != entries.len() {
            return Ok(()); // another merge was faster; clean-up removes our file
        }
        // Batches indexed meanwhile may have deleted some of the documents.
        let mut entry = new.clone();
        if current != entries {
            let mut both = vec![];
            for (s, then) in current.iter().zip(&then) {
                both.push((then.clone(), deleted(ctx, index, s).await?));
            }
            entry.deletes = Some(upload_deletes(ctx, index, &deleted_since(&both)).await?);
            step("merge: deletes uploaded").await?;
        }
        let mut retired: Vec<_> = current.iter().flat_map(|s| files(index, s)).collect();
        m.segments.retain(|s| !chosen.contains(&s.id));
        m.segments.push(entry);
        retired.extend(drop_empty(index, &mut m));
        let more = choose(&m).is_some();
        if commit(ctx, index, doc, m, retired).await? {
            step("merge: manifest replaced").await?;
            if more {
                ctx.send(MergeSegments { index: index.into() }).await?;
            }
            return Ok(());
        }
    }
    Err(Error::unavailable("the index changed too often to finish a merge"))
}

fn files(index: &str, s: &SegmentEntry) -> Vec<String> {
    let deletes = s.deletes.iter().map(|d| deletes_path(index, d.file));
    std::iter::once(segment_path(index, s.id)).chain(deletes).collect()
}

/// Unlists segments without valid documents and returns their files.
pub(crate) fn drop_empty(index: &str, m: &mut Manifest) -> Vec<String> {
    let all = std::mem::take(&mut m.segments).into_iter();
    let (empty, rest): (Vec<_>, Vec<_>) = all.partition(|s| s.deleted() == s.documents);
    m.segments = rest;
    empty.iter().flat_map(|s| files(index, s)).collect()
}

pub(crate) async fn deleted(ctx: &Ctx, index: &str, s: &SegmentEntry) -> Result<Deleted> {
    match &s.deletes {
        None => Ok(Deleted::none(s.documents)),
        Some(d) => Deleted::from_bytes(s.documents, &ctx.bucket::<Files>().get(deletes_path(index, d.file)).await?.bytes),
    }
}

pub(crate) async fn upload(ctx: &Ctx, index: &str, s: engine::Segment) -> Result<SegmentEntry> {
    let id = ctx.ulid();
    let entry =
        SegmentEntry { id, size: s.bytes.len() as u64, footer: s.footer as u64, documents: s.documents, deletes: None };
    ctx.bucket::<Files>().put(segment_path(index, id), s.bytes).await?;
    Ok(entry)
}

pub(crate) async fn upload_deletes(ctx: &Ctx, index: &str, d: &Deleted) -> Result<Deletes> {
    let file = ctx.ulid();
    ctx.bucket::<Files>().put(deletes_path(index, file), d.to_bytes()).await?;
    Ok(Deletes { file, count: d.count() })
}

/// Hourly, for every index.
#[schedule(cron = "17 * * * *", run = once_globally)]
pub async fn clean_all(ctx: Ctx, _tick: Tick) -> Result<()> {
    let mut all = ctx.table::<Record>().query(Record::by_kind(&MANIFEST.to_string())).stream();
    while let Some(r) = all.try_next().await? {
        ctx.send(CleanUp { index: r.index.clone() }).await?;
    }
    Ok(())
}

#[on_message]
pub async fn clean_index(ctx: Ctx, msg: CleanUp) -> Result<()> {
    clean(&ctx, &msg.index).await?;
    // in case the message that asks for a merge got lost
    ctx.send(MergeSegments { index: msg.index }).await
}

pub(crate) async fn clean(ctx: &Ctx, index: &str) -> Result<()> {
    let (table, bucket) = (ctx.table::<Record>(), ctx.bucket::<Files>());
    let partition = || Record::partition(&index.to_string());
    let old = ctx.now() - 1.hours();

    // Listed before reading what is in use, so that a file that comes into use meanwhile is kept.
    let mut candidates = vec![];
    let mut cursor = None;
    loop {
        let page = bucket.list(&format!("{index}/"), cursor).await?;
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
    let mut rows = table.query(partition()).stream();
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
        used.extend(m.segments.iter().flat_map(|s| files(index, s)));
        used.extend(m.removed.map(|id| removed_path(index, id)));
        used.extend(m.set_aside.iter().map(|b| batch_path(index, b.file)));
    }

    // calls are repeated within minutes, or not at all
    for r in calls {
        table.delete(&Record::item(index, &r)).await?;
    }
    // the files first, so that a crash in between leaves the row to find them by
    for r in &expired {
        let Data::Retired(l) = &r.data else { continue };
        for path in l {
            bucket.delete(path.clone()).await?;
        }
        step("clean up: retired files deleted").await?;
        table.delete(&Record::item(index, &r.item)).await?;
    }
    for path in candidates.into_iter().filter(|p| !used.contains(p)) {
        bucket.delete(path).await?;
        step("clean up: abandoned file deleted").await?;
    }
    Ok(())
}
