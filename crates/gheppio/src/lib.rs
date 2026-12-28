//! Gheppio: full-text search that runs on any cloud, built on Rondine. See `DESIGN.md`.
//!
//! - [`engine`] turns documents into segments and searches them. It does no input or output.
//! - The other modules connect it to tables, buckets, queues and HTTP through Rondine. No code
//!   here names or detects a cloud.

pub mod api;
pub mod engine;
pub mod indexing;
pub mod model;
pub mod searching;
#[cfg(test)]
mod tests;

use rondine::prelude::*;

pub fn app() -> App {
    App::new("gheppio")
        .endpoints(endpoints![api::create_index, api::get_index, api::add_documents, api::search])
        .tables(tables![model::Record])
        .bucket::<model::Files>()
        .on_change(indexing::record_changed)
        .on_message(indexing::index_batches)
        .schedule(indexing::requeue_waiting)
}

/// Where tests stop the work, as if the process had died there. Does nothing in a real build.
pub(crate) fn step(_name: &'static str) -> Result<()> {
    #[cfg(test)]
    tests::maybe_crash(_name)?;
    Ok(())
}
