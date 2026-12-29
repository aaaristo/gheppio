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
pub mod upkeep;
pub mod versions;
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
        .on_message(upkeep::merge_segments)
        .on_message(upkeep::clean_index)
        .schedule(indexing::requeue_waiting)
        .schedule(upkeep::clean_all)
}

/// Where tests stop the work, as if the process had died there, or let another handler run. Does nothing in a real build.
pub(crate) async fn step(_name: &'static str) -> Result<()> {
    #[cfg(test)]
    tests::at_step(_name).await?;
    Ok(())
}
