//! Runs a search: manifest, footers, then rounds of missing blocks.

use rondine::prelude::*;

use crate::engine::{Hit, PackDirectory, Search, SearchRequest};
use crate::model::{manifest, segment_path, Files, Manifest};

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
    let footers = m.segments.iter().map(|s| (s.id, s.size - s.footer, s.size)).collect();
    for (s, footer) in m.segments.iter().zip(fetch_all(ctx, index, footers).await?) {
        search.add(PackDirectory::from_footer(s.size as usize, &footer)?);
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
        let blocks = missing.iter().map(|(i, r)| (m.segments[*i].id, r.start as u64, r.end as u64)).collect();
        for ((i, r), bytes) in missing.iter().zip(fetch_all(ctx, index, blocks).await?) {
            search.supply(*i, r.start, &bytes);
        }
    }
}

/// Parts of segments, as (segment, start, end), in the order asked for.
async fn fetch_all(ctx: &Ctx, index: &str, parts: Vec<(Ulid, u64, u64)>) -> Result<Vec<Bytes>> {
    let requests = parts.into_iter().map(|(segment, start, end)| {
        let (bucket, path) = (ctx.bucket::<Files>(), segment_path(index, segment));
        async move {
            let part = bucket.get_range(path, start..end).await?;
            match part.bytes.len() as u64 == end - start {
                true => Ok(part.bytes),
                false => Err(Error::internal(format!("segment {segment} is shorter than the manifest says"))),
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
