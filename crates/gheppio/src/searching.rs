//! Runs a search: manifest, footers, then rounds of missing blocks.

use rondine::prelude::*;

use crate::engine::{Deleted, Hit, PackDirectory, Search, SearchRequest};
use crate::model::{deletes_path, manifest, segment_path, Files, Manifest};

/// Requests in flight per search. Targets that allow fewer queue the rest.
const PARALLEL: usize = 32;
/// Most bytes one search may fetch (to measure).
const MAX_FETCH: usize = 64 << 20;

/// Searches one version of the index.
pub async fn search(ctx: &Ctx, index: &str, m: &Manifest, request: &SearchRequest) -> Result<Vec<Hit>> {
    let mut search = Search::new(&m.schema, request)?;
    let mut fetched = 0;
    let mut budget = |bytes: usize| {
        fetched += bytes;
        match fetched > MAX_FETCH {
            true => Err(Error::limit_exceeded(format!("this search needs more than {} MB of the index", MAX_FETCH >> 20))),
            false => Ok(()),
        }
    };

    budget(m.segments.iter().map(|s| s.footer as usize).sum())?;
    // the footer of each segment, then the deletes files of those that have one
    let mut parts: Vec<Part> =
        m.segments.iter().map(|s| (segment_path(index, s.id), s.size - s.footer, s.size)).collect();
    for s in &m.segments {
        parts.extend(s.deletes.iter().map(|d| (deletes_path(index, d.file), d.at, d.at + Deleted::file_size(s.documents))));
    }
    let mut footers = fetch_all(ctx, parts).await?;
    let mut deletes = footers.split_off(m.segments.len()).into_iter();
    for (s, footer) in m.segments.iter().zip(footers) {
        let deleted = match s.deletes.as_ref().and_then(|_| deletes.next()) {
            Some(bytes) => Deleted::from_bytes(s.documents, &bytes)?,
            None => Deleted::none(s.documents),
        };
        search.add(PackDirectory::from_footer(s.size as usize, &footer)?, deleted);
    }
    loop {
        if let Some(hits) = search.run()? {
            return Ok(hits);
        }
        let missing = search.take_missing();
        if missing.is_empty() {
            return Err(Error::internal("a search stopped without saying what it needs"));
        }
        budget(missing.iter().map(|(_, r)| r.len()).sum())?;
        let blocks = missing.iter().map(|(i, r)| (segment_path(index, m.segments[*i].id), r.start as u64, r.end as u64)).collect();
        for ((i, r), bytes) in missing.iter().zip(fetch_all(ctx, blocks).await?) {
            search.supply(*i, r.start, &bytes);
        }
    }
}

/// Part of a file: its path, start and end.
type Part = (String, u64, u64);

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
pub async fn version(ctx: &Ctx, index: &str, at_least: Option<u64>) -> ApiResult<Manifest> {
    let wanted = at_least.unwrap_or(0);
    for wait in [100, 200, 400, 800, 1500, 2000, 0] {
        let (_, m) = manifest(ctx, index).await?;
        if m.applied >= wanted {
            return Ok(m);
        }
        ctx.sleep(std::time::Duration::from_millis(wait)).await;
    }
    Err(ApiError::conflict(format!("batch {wanted} isn't indexed yet; try again shortly")))
}
