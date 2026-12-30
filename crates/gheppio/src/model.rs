//! What is stored in the table and the bucket (DESIGN.md, section 4).

use std::collections::BTreeSet;

use rondine::prelude::*;

use crate::engine::{Document, IndexSchema};

/// Version of the layout of the table, the bucket and the segment files. An index with `meaning` has a
/// higher one, so that a Gheppio that would lose its vectors refuses it.
pub fn format(schema: &IndexSchema) -> u32 {
    if schema.meaning.is_some() { 4 } else { 3 }
}

/// Everything about one index, in one partition so that changes to it can be atomic.
#[derive(Debug, Clone, Serialize, Deserialize, Entity)]
#[entity(
    table = "indexes",
    partition_key = index,
    sort_key = item,
    index(name = by_kind, partition_key = kind, sort_key = created_at),
)]
pub struct Record {
    pub index: String,
    pub item: String,
    /// The variant of `data`, to find the waiting batches of all indexes.
    pub kind: String,
    pub created_at: Timestamp,
    pub data: Data,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Data {
    Manifest(Manifest),
    /// Last sequence number given out.
    Counter(u64),
    Batch(Batch),
    Trial(Trial),
    Indexing(Indexing),
    /// Files that searches on an older version may still need, by path.
    Retired(Vec<String>),
    Embedding(Embedding),
    /// The sequence number given to a call from another app, to recognise it when repeated.
    Call(u64),
}

/// The current version of an index. Replacing it is what makes new segments visible.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub schema: IndexSchema,
    pub segments: Vec<SegmentEntry>,
    /// Every batch up to this one is indexed or set aside.
    pub applied: u64,
    /// Batches that could not be indexed. Their files are kept.
    #[serde(default)]
    pub set_aside: Vec<Batch>,
    /// File with the deletions that had a version (`versions::Removed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<Ulid>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SegmentEntry {
    pub id: Ulid,
    pub size: u64,
    /// Length of the footer, so that it can be fetched exactly.
    pub footer: u64,
    pub documents: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deletes: Option<Deletes>,
    /// Texts that wait for a vector.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub texts: Option<Texts>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub vectors: Vec<VectorPart>,
}

/// A file with texts of one segment.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Texts {
    pub file: Ulid,
    pub size: u64,
    pub count: u32,
    /// How many of them have no vector yet.
    pub waiting: u32,
}

/// Part of a file with vectors. One file can serve several segments.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VectorPart {
    pub file: Ulid,
    pub at: u64,
    pub count: u32,
    /// Of texts longer than the model can read.
    pub cut: u32,
    /// Not really there, because the model failed on the text.
    pub failed: u32,
}

/// The documents of a segment that were deleted or replaced.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Deletes {
    pub file: Ulid,
    /// Where this segment's part of the file starts. One file can serve several segments.
    pub at: u64,
    pub count: u32,
}

impl Manifest {
    /// The files that this version of the index needs, except those of batches.
    pub fn files(&self, index: &str) -> BTreeSet<String> {
        let segments = self.segments.iter().map(|s| segment_path(index, s.id));
        let deletes = self.segments.iter().filter_map(|s| s.deletes.as_ref()).map(|d| deletes_path(index, d.file));
        let texts = self.segments.iter().filter_map(|s| s.texts.as_ref()).map(|t| texts_path(index, t.file));
        let vectors = self.segments.iter().flat_map(|s| &s.vectors).map(|v| vectors_path(index, v.file));
        segments.chain(deletes).chain(texts).chain(vectors).chain(self.removed.map(|id| removed_path(index, id))).collect()
    }
}

impl SegmentEntry {
    pub fn deleted(&self) -> u32 {
        self.deletes.as_ref().map_or(0, |d| d.count)
    }
}

/// Documents accepted by one request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Batch {
    pub sequence: u64,
    pub file: Ulid,
    pub size: u64,
    pub documents: u32,
}

/// How often indexing was started from this batch without getting past it. Written before the
/// work, so that it also counts attempts that ran out of memory or time.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Trial {
    pub sequence: u64,
    pub tries: u32,
    /// When the last of them began.
    pub began: Timestamp,
}

/// Who is indexing the waiting batches. It only saves work: two at once are safe, but one of them works for nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Indexing {
    /// Which chain of messages. Others leave the work to it until then.
    pub holder: Ulid,
    pub until: Timestamp,
}

/// Who is making vectors for one share of the texts, and how often it tried the same ones.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Embedding {
    /// Which chain of messages. Others leave the work to it until then.
    pub holder: Ulid,
    pub until: Timestamp,
    /// Hash of the first text it works on.
    pub first: String,
    pub tries: u32,
    /// When the last of them began.
    pub began: Timestamp,
}

pub const MANIFEST: &str = "manifest";
pub const COUNTER: &str = "counter";
pub const TRIAL: &str = "trial";
pub const INDEXING: &str = "indexing";
pub const BATCH_PREFIX: &str = "batch#";
pub const RETIRED_PREFIX: &str = "retired#";
pub const CALL_PREFIX: &str = "call#";
pub const EMBEDDING_PREFIX: &str = "embedding#";

impl Record {
    pub fn new(index: &str, now: Timestamp, data: Data) -> Self {
        let (item, kind) = match &data {
            Data::Manifest(_) => (MANIFEST.into(), MANIFEST),
            Data::Counter(_) => (COUNTER.into(), COUNTER),
            Data::Trial(_) => (TRIAL.into(), TRIAL),
            Data::Indexing(_) => (INDEXING.into(), INDEXING),
            Data::Retired(_) => (RETIRED_PREFIX.into(), "retired"), // `retired` and `call` add the rest
            Data::Embedding(_) => (EMBEDDING_PREFIX.into(), "embedding"), // `embedding` adds the rest
            Data::Call(_) => (CALL_PREFIX.into(), "call"),
            Data::Batch(b) => (format!("{BATCH_PREFIX}{:020}", b.sequence), "batch"),
        };
        Record { index: index.into(), item, kind: kind.into(), created_at: now, data }
    }

    pub fn retired(index: &str, now: Timestamp, id: Ulid, files: Vec<String>) -> Self {
        let mut r = Record::new(index, now, Data::Retired(files));
        r.item += &id.to_string();
        r
    }

    pub fn call(index: &str, now: Timestamp, id: &str, sequence: u64) -> Self {
        let mut r = Record::new(index, now, Data::Call(sequence));
        r.item += id;
        r
    }

    pub fn embedding(index: &str, now: Timestamp, share: u8, e: Embedding) -> Self {
        let mut r = Record::new(index, now, Data::Embedding(e));
        r.item += &share.to_string();
        r
    }

    pub fn item(index: &str, item: &str) -> Key<Record> {
        Record::key(&index.to_string(), &item.to_string())
    }
}

#[derive(Bucket)]
#[bucket(name = "files")]
pub struct Files;

pub fn batch_path(index: &str, id: Ulid) -> String {
    format!("{index}/batches/{id}")
}

pub fn segment_path(index: &str, id: Ulid) -> String {
    format!("{index}/segments/{id}")
}

pub fn deletes_path(index: &str, id: Ulid) -> String {
    format!("{index}/deletes/{id}")
}

pub fn texts_path(index: &str, id: Ulid) -> String {
    format!("{index}/texts/{id}")
}

pub fn vectors_path(index: &str, id: Ulid) -> String {
    format!("{index}/vectors/{id}")
}

pub fn removed_path(index: &str, id: Ulid) -> String {
    format!("{index}/removed/{id}")
}

/// What a batch file holds. No `id` is in both lists.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Changes {
    #[serde(default)]
    pub put: Vec<Document>,
    #[serde(default)]
    pub delete: Vec<Deletion>,
}

/// An `id`, or an `id` with the version that no longer exists.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged, expecting = "`delete` takes ids, or objects with `id` and a whole number as `version`")]
pub enum Deletion {
    Id(String),
    Versioned(VersionedId),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VersionedId {
    pub id: String,
    pub version: u64,
}

impl Deletion {
    pub fn id(&self) -> &String {
        match self {
            Deletion::Id(id) => id,
            Deletion::Versioned(v) => &v.id,
        }
    }

    pub fn into_parts(self) -> (String, Option<u64>) {
        match self {
            Deletion::Id(id) => (id, None),
            Deletion::Versioned(v) => (v.id, Some(v.version)),
        }
    }
}

/// Merge small segments of an index, if there are enough.
#[derive(Debug, Clone, Serialize, Deserialize, Message)]
#[message(queue = "merge-segments", max_attempts = 5)]
pub struct MergeSegments {
    pub index: String,
}

/// Delete the files that an index no longer needs.
#[derive(Debug, Clone, Serialize, Deserialize, Message)]
#[message(queue = "clean-up", max_attempts = 5)]
pub struct CleanUp {
    pub index: String,
}

/// Index the waiting batches of an index. Carries no batch, so a repeated message is harmless.
#[derive(Debug, Clone, Serialize, Deserialize, Message)]
#[message(queue = "index-batches", max_attempts = 12)]
pub struct IndexBatches {
    pub index: String,
    /// The same in all messages of a chain, and when a message is delivered again.
    pub chain: Ulid,
}

/// Fetch one part of the text model.
#[derive(Debug, Clone, Serialize, Deserialize, Message)]
#[message(queue = "fetch-model", max_attempts = 8)]
pub struct FetchModel {
    pub model: String,
    pub part: usize,
}

/// Make vectors for one share of the texts that wait.
#[derive(Debug, Clone, Serialize, Deserialize, Message)]
#[message(queue = "embed-texts", max_attempts = 12)]
pub struct EmbedTexts {
    pub index: String,
    pub share: u8,
    /// The same in all messages of a chain.
    pub chain: Ulid,
}

/// Reads the manifest, with its version for a conditional replacement.
pub async fn manifest(ctx: &Ctx, index: &str) -> Result<(Doc<Record>, Manifest)> {
    let doc = ctx
        .table::<Record>()
        .get(&Record::item(index, MANIFEST))
        .await?
        .ok_or_else(|| Error::not_found(format!("index `{index}` not found")))?;
    let Data::Manifest(m) = doc.data.clone() else { return Err(Error::internal("the manifest record is damaged")) };
    if m.format != format(&m.schema) {
        return Err(Error::internal(format!("index `{index}` has format {}, this version reads {}", m.format, format(&m.schema))));
    }
    Ok((doc, m))
}

/// Makes a new version of the index current, and notes the files it no longer lists. `false` if
/// the manifest changed since it was read.
pub async fn commit(ctx: &Ctx, index: &str, mut doc: Doc<Record>, m: Manifest) -> Result<bool> {
    let Data::Manifest(before) = &doc.data else { return Err(Error::internal("the manifest record is damaged")) };
    let retired: Vec<_> = before.files(index).difference(&m.files(index)).cloned().collect();
    doc.data = Data::Manifest(m);
    let table = ctx.table::<Record>();
    let mut batch = table.batch(Record::partition(&index.to_string())).replace(&doc);
    if !retired.is_empty() {
        batch = batch.insert(&Record::retired(index, ctx.now(), ctx.ulid(), retired));
    }
    match batch.commit().await {
        Ok(_) => Ok(true),
        Err(e) if lost_race(&e) => Ok(false),
        Err(e) => Err(e),
    }
}

/// Whether a conditional write failed because someone else was faster.
pub fn lost_race(e: &Error) -> bool {
    matches!(e.kind(), rondine::ErrorKind::Conflict | rondine::ErrorKind::PreconditionFailed)
}
