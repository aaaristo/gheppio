//! The HTTP API (DESIGN.md, section 3). It doesn't check who is calling: Gheppio is always deployed
//! as a private app, so the cloud only lets in other apps with permission (section 9).

use std::collections::{BTreeMap, BTreeSet};

use rondine::prelude::*;

use crate::engine::{FieldType, Hit, IndexSchema, Match, Meaning, SearchRequest};
use crate::model::{format, lost_race, manifest, Batch, Changes, Data, Manifest, Record, COUNTER};
use crate::{embedder, indexing, searching};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewIndex {
    pub fields: BTreeMap<String, FieldType>,
    /// Also find documents by meaning.
    #[serde(default)]
    pub meaning: Option<NewMeaning>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewMeaning {
    pub fields: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct MeaningInfo {
    pub fields: Vec<String>,
    pub model: String,
    /// Documents that will be found by meaning later.
    pub waiting: u64,
    /// Documents of which the model read only the beginning.
    pub cut: u64,
    /// Documents on which the model failed. They can only be found by words.
    pub failed: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct IndexInfo {
    pub index: String,
    pub fields: BTreeMap<String, FieldType>,
    /// Last batch accepted, and last batch that searches include.
    pub accepted: u64,
    pub applied: u64,
    pub documents: u64,
    pub segments: usize,
    pub bytes: u64,
    /// Batches that could not be indexed.
    pub set_aside: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meaning: Option<MeaningInfo>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Accepted {
    pub sequence: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SearchResponse {
    /// The version that was searched: the last batch it includes.
    pub sequence: u64,
    /// For a search by meaning: documents it can't find, because they have no vector yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub without_vector: Option<u64>,
    pub hits: Vec<Hit>,
}

/// Creates an index. Repeating the request is harmless; a different schema is a conflict.
#[endpoint(PUT "/indexes/{index}")]
pub async fn create_index(ctx: Ctx, Path(index): Path<String>, Json(req): Json<NewIndex>) -> ApiResult<Json<IndexInfo>> {
    let ok = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_';
    if index.is_empty() || index.len() > 64 || !index.chars().all(ok) {
        return Err(ApiError::bad_request("an index name has 1 to 64 lowercase letters, digits, - and _"));
    }
    let meaning = req.meaning.map(|n| Meaning { fields: n.fields, model: embedder::file().name.into() });
    let schema = IndexSchema { fields: req.fields, text_rules: crate::engine::TEXT_RULES, meaning };
    schema.check()?;
    let new = Manifest { format: format(&schema), schema: schema.clone(), segments: vec![], applied: 0, set_aside: vec![], removed: None };
    let now = ctx.now();
    let created = ctx
        .table::<Record>()
        .batch(Record::partition(&index))
        .insert(&Record::new(&index, now, Data::Manifest(new)))
        .insert(&Record::new(&index, now, Data::Counter(0)))
        .commit()
        .await;
    if let Err(e) = created {
        if !lost_race(&e) {
            return Err(e.into());
        }
        if manifest(&ctx, &index).await?.1.schema != schema {
            return Err(ApiError::conflict(format!("index `{index}` exists with other fields")));
        }
    }
    if schema.meaning.is_some() {
        // also when repeated, in case the first request stopped before this
        embedder::request(&ctx).await?;
    }
    info(&ctx, index).await.map(Json)
}

#[endpoint(GET "/indexes/{index}")]
pub async fn get_index(ctx: Ctx, Path(index): Path<String>) -> ApiResult<Json<IndexInfo>> {
    info(&ctx, index).await.map(Json)
}

async fn info(ctx: &Ctx, index: String) -> ApiResult<IndexInfo> {
    let (_, m) = manifest(ctx, &index).await?;
    let counter = ctx.table::<Record>().get(&Record::item(&index, COUNTER)).await?.or_not_found()?;
    let Data::Counter(accepted) = counter.data else { return Err(ApiError::internal("the counter is damaged")) };
    let parts = || m.segments.iter().flat_map(|s| &s.vectors);
    let meaning = m.schema.meaning.as_ref().map(|n| MeaningInfo {
        fields: n.fields.clone(),
        model: n.model.clone(),
        waiting: waiting(&m),
        cut: parts().map(|p| p.cut as u64).sum(),
        failed: parts().map(|p| p.failed as u64).sum(),
    });
    Ok(IndexInfo {
        index,
        meaning,
        fields: m.schema.fields,
        accepted,
        applied: m.applied,
        documents: m.segments.iter().map(|s| (s.documents - s.deleted()) as u64).sum(),
        segments: m.segments.len(),
        bytes: m.segments.iter().map(|s| s.size).sum(),
        set_aside: m.set_aside.iter().map(|b: &Batch| b.sequence).collect(),
    })
}

fn waiting(m: &Manifest) -> u64 {
    m.segments.iter().filter_map(|s| s.texts.as_ref()).map(|t| t.waiting as u64).sum()
}

/// Most documents to add and delete in one request. Indexing looks each of them up in every segment.
pub const MAX_CHANGES: usize = 1_000;

/// Rondine sends this with calls between apps, the same for every attempt.
const CALL_ID_HEADER: &str = "rondine-call-id";

/// Accepts documents to add, replace or delete. They are safe once this returns, and searchable soon after.
#[endpoint(POST "/indexes/{index}/documents")]
pub async fn add_documents(ctx: Ctx, Path(index): Path<String>, headers: HeaderMap, Json(req): Json<Changes>) -> ApiResult<(StatusCode, Json<Accepted>)> {
    let (_, m) = manifest(&ctx, &index).await?;
    if req.put.is_empty() && req.delete.is_empty() {
        return Err(ApiError::bad_request("`put` and `delete` are both empty"));
    }
    let changes = req.put.len() + req.delete.len();
    if changes > MAX_CHANGES {
        return Err(Error::limit_exceeded(format!(
            "`put` and `delete` have {changes} entries together, the limit is {MAX_CHANGES}; send them in several requests"
        ))
        .into());
    }
    let put: BTreeSet<_> = req.put.iter().map(|d| &d.id).collect();
    if let Some(id) = req.delete.iter().map(|d| d.id()).find(|id| put.contains(id)) {
        return Err(ApiError::bad_request(format!("document `{id}` is in both `put` and `delete`")));
    }
    for d in &req.put {
        d.check(&m.schema)?;
    }
    let call = headers.get(CALL_ID_HEADER).map(|v| v.to_str().unwrap_or_default());
    if call.is_some_and(|id| id.is_empty() || id.len() > 200) {
        return Err(ApiError::bad_request(format!("`{CALL_ID_HEADER}` must have 1 to 200 ASCII characters")));
    }
    let sequence = indexing::accept(&ctx, &index, &req, call).await?;
    Ok((StatusCode::ACCEPTED, Json(Accepted { sequence })))
}

#[endpoint(POST "/indexes/{index}/search")]
pub async fn search(ctx: Ctx, Path(index): Path<String>, Json(req): Json<SearchRequest>) -> ApiResult<Json<SearchResponse>> {
    let m = searching::version(&ctx, &index, req.at_least).await?;
    let hits = searching::search(&ctx, &index, &m, &req).await?;
    let without_vector = (req.by != Match::Words).then(|| waiting(&m));
    Ok(Json(SearchResponse { sequence: m.applied, without_vector, hits }))
}
