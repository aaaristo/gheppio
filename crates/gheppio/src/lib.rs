//! Gheppio: full-text search that runs on any cloud, built on [Rondine](https://github.com/aaaristo/rondine).
//!
//! This crate is a Rondine app, [`app`]; other apps use it over HTTP. How to deploy and call it is in the
//! [README](https://github.com/aaaristo/gheppio#readme), how it works in
//! [DESIGN.md](https://github.com/aaaristo/gheppio/blob/main/DESIGN.md).

// - `engine` turns documents into segments and searches them. It does no input or output.
// - The other modules connect it to tables, buckets, queues and HTTP through Rondine. No code
//   here detects a cloud. Only a default setting in `app` names one.

mod api;
mod embedder;
mod engine;
mod groups;
mod indexing;
mod meaning;
mod model;
mod searching;
mod upkeep;
mod versions;
#[cfg(test)]
mod tests;

use rondine::app::Cloud;
use rondine::prelude::*;

/// The app, for a deploy crate.
///
/// It doesn't check who is calling. Always deploy it with `Env::new().private()`, so that the cloud only
/// lets in your other apps.
pub fn app() -> App {
    App::new("gheppio")
        .endpoints(endpoints![api::create_index, api::get_index, api::delete_index, api::add_documents, api::search])
        .tables(tables![model::Record])
        .bucket::<model::Files>()
        .var_or(groups::GROUP_MB, "300")
        // a Worker has less memory and computing time than the functions of other clouds
        .var_on(Cloud::Cloudflare, groups::GROUP_MB, "32")
        .var_or(groups::FAN_OUT, "32")
        .piece(searching::count_group)
        .piece(searching::search_group)
        .on_change(indexing::record_changed)
        .on_message(indexing::index_batches)
        .on_message(upkeep::merge_segments)
        .on_message(upkeep::clean_index)
        .on_message(upkeep::remove_index)
        .on_message(embedder::fetch_model)
        .on_message(meaning::embed_texts)
        .schedule(indexing::requeue_waiting)
        .schedule(upkeep::clean_all)
}

/// Where tests stop the work, as if the process had died there, or let another handler run. Does nothing in a real build.
pub(crate) async fn step(_name: &'static str) -> Result<()> {
    #[cfg(test)]
    tests::at_step(_name).await?;
    Ok(())
}
