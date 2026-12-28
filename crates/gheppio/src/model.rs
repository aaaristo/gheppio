//! What is stored in the table and the bucket (DESIGN.md, section 4).

use rondine::prelude::*;

use crate::engine::IndexSchema;

/// Version of the layout of the table, the bucket and the segment files.
pub const FORMAT: u32 = 1;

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
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SegmentEntry {
    pub id: Ulid,
    pub size: u64,
    /// Length of the footer, so that it can be fetched exactly.
    pub footer: u64,
    pub documents: u32,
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
}

pub const MANIFEST: &str = "manifest";
pub const COUNTER: &str = "counter";
pub const TRIAL: &str = "trial";
pub const BATCH_PREFIX: &str = "batch#";

impl Record {
    pub fn new(index: &str, now: Timestamp, data: Data) -> Self {
        let (item, kind) = match &data {
            Data::Manifest(_) => (MANIFEST.into(), MANIFEST),
            Data::Counter(_) => (COUNTER.into(), COUNTER),
            Data::Trial(_) => (TRIAL.into(), TRIAL),
            Data::Batch(b) => (format!("{BATCH_PREFIX}{:020}", b.sequence), "batch"),
        };
        Record { index: index.into(), item, kind: kind.into(), created_at: now, data }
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

/// Index the waiting batches of an index. Carries no batch, so a repeated message is harmless.
#[derive(Debug, Clone, Serialize, Deserialize, Message)]
#[message(queue = "index-batches", max_attempts = 12)]
pub struct IndexBatches {
    pub index: String,
}

/// Reads the manifest, with its version for a conditional replacement.
pub async fn manifest(ctx: &Ctx, index: &str) -> Result<(Doc<Record>, Manifest)> {
    let doc = ctx
        .table::<Record>()
        .get(&Record::item(index, MANIFEST))
        .await?
        .ok_or_else(|| Error::not_found(format!("index `{index}` not found")))?;
    let Data::Manifest(m) = doc.data.clone() else { return Err(Error::internal("the manifest record is damaged")) };
    if m.format != FORMAT {
        return Err(Error::internal(format!("index `{index}` has format {}, this version reads {FORMAT}", m.format)));
    }
    Ok((doc, m))
}
