//! The HTTP API (DESIGN.md, section 3). It doesn't check who is calling: Gheppio is always deployed
//! as a private app, so the cloud only lets in other apps with permission (section 9).

use std::collections::{BTreeMap, BTreeSet};

use rondine::prelude::*;

use crate::engine::{FieldType, Hit, IndexSchema, Match, Meaning, SearchRequest};
use crate::model::*;
use crate::{embedder, indexing, searching, step};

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
    let new_index = Index { name: index.clone(), id: ctx.ulid() };
    let new = Manifest { format: FORMAT, id: new_index.id, schema: schema.clone(), segments: vec![], applied: 0, set_aside: vec![], removed: None };
    let now = ctx.now();
    let created = ctx
        .table::<Record>()
        .batch(Record::partition(&index))
        .insert(&Record::new(&new_index, now, Data::Manifest(new)))
        .insert(&Record::new(&new_index, now, Data::Counter(0)))
        .commit()
        .await;
    if let Err(e) = created {
        if !lost_race(&e) {
            return Err(e.into());
        }
        if find(&ctx, &index).await?.1.schema != schema {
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
    let (this, m) = find(ctx, &index).await?;
    let counter = ctx.table::<Record>().get(&Record::item(&this, COUNTER)).await?.or_not_found()?;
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

fn call_id(headers: &HeaderMap) -> ApiResult<Option<&str>> {
    let call = headers.get(CALL_ID_HEADER).map(|v| v.to_str().unwrap_or_default());
    if call.is_some_and(|id| id.is_empty() || id.len() > 200) {
        return Err(ApiError::bad_request(format!("`{CALL_ID_HEADER}` must have 1 to 200 ASCII characters")));
    }
    Ok(call)
}

/// Deletes an index for good. Its name is free when this returns; its files are deleted in the background.
#[endpoint(DELETE "/indexes/{index}")]
pub async fn delete_index(ctx: Ctx, Path(name): Path<String>, headers: HeaderMap) -> ApiResult<StatusCode> {
    let call = call_id(&headers)?;
    let table = ctx.table::<Record>();
    let mut deleting: Option<Index> = None;
    for attempt in 0..10u32 {
        // a repeated call must not delete a new index
        if let Some(call) = call {
            if table.get(&Record::shared(&name, &format!("{DELETED_BY_PREFIX}{call}"))).await?.is_some() {
                return Ok(StatusCode::NO_CONTENT);
            }
        }
        // In any format, to get rid of an index that this version can't read. Always the index that was there at first.
        let index = match &deleting {
            Some(index) if is_deleted(&ctx, index).await? => return Ok(StatusCode::NO_CONTENT),
            Some(index) => index.clone(),
            None => Index { name: name.clone(), id: row(&ctx, &name).await?.1.id },
        };
        step("delete: index read").await?;
        let now = ctx.now();
        // The first insert fails if this index was deleted already, and then nothing happens to a new one.
        let mut batch = table
            .batch(Record::partition(&name))
            .insert(&Record::new(&index, now, Data::Deleted(DeletedIndex { id: index.id, call: call.map(Into::into) })))
            .delete(&Record::shared(&name, MANIFEST))
            .delete(&Record::item(&index, COUNTER));
        if let Some(call) = call {
            batch = batch.insert(&Record::deleted_by(&index, now, call));
        }
        match batch.commit().await {
            Ok(_) => {
                step("delete: index deleted").await?;
                return Ok(StatusCode::NO_CONTENT);
            }
            Err(e) if lost_race(&e) => {
                deleting = Some(index);
                ctx.sleep(std::time::Duration::from_millis(20 << attempt.min(5))).await;
            }
            Err(e) => return Err(e.into()),
        }
    }
    Err(Error::unavailable("the index is changing too often to delete it; try again").into())
}

/// Accepts documents to add, replace or delete. They are safe once this returns, and searchable soon after.
#[endpoint(POST "/indexes/{index}/documents")]
pub async fn add_documents(ctx: Ctx, Path(index): Path<String>, headers: HeaderMap, Json(req): Json<Changes>) -> ApiResult<(StatusCode, Json<Accepted>)> {
    let (index, m) = find(&ctx, &index).await?;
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
    let call = call_id(&headers)?;
    let sequence = indexing::accept(&ctx, &index, &req, call).await?;
    Ok((StatusCode::ACCEPTED, Json(Accepted { sequence })))
}

#[endpoint(POST "/indexes/{index}/search")]
pub async fn search(ctx: Ctx, Path(index): Path<String>, Json(req): Json<SearchRequest>) -> ApiResult<Json<SearchResponse>> {
    let (index, m) = searching::version(&ctx, &index, req.at_least).await?;
    step("search: version read").await?;
    let hits = match searching::search(&ctx, &index, &m, &req).await {
        // its files disappear while the search reads them
        Err(_) if is_deleted(&ctx, &index).await? => return Err(ApiError::not_found(format!("index `{index}` not found"))),
        hits => hits?,
    };
    let without_vector = (req.by != Match::Words).then(|| waiting(&m));
    Ok(Json(SearchResponse { sequence: m.applied, without_vector, hits }))
}
