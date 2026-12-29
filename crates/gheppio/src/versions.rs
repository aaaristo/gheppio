//! Which changes are outdated (DESIGN.md, section 5, "Version numbers"). No input or output.

use std::collections::BTreeMap;
use std::time::Duration;

use rondine::prelude::*;

use crate::engine::Document;
use crate::model::Changes;

/// How long a deletion with a version is remembered.
pub const REMEMBER: Duration = Duration::from_secs(24 * 3600);
/// Most bytes of `id`s remembered per index. Beyond that, the oldest deletions are forgotten early.
const MAX_REMEMBERED: usize = if cfg!(test) { 1_000 } else { 4 << 20 };
/// Roughly what an entry takes besides its `id`.
const ENTRY: usize = 60;

/// What a run of batches does to one document.
#[derive(Debug, PartialEq)]
pub struct Edit {
    /// The new content, or `None` to delete the document.
    pub document: Option<Document>,
    pub version: Option<u64>,
    /// It follows a change without a version, so what is stored doesn't matter.
    pub forced: bool,
}

impl Edit {
    /// Whether what is stored is as new as this change.
    pub fn is_outdated(&self, stored: Option<u64>) -> bool {
        !self.forced && self.version.is_some_and(|v| stored.is_some_and(|s| s >= v))
    }
}

/// Puts the changes of a run together, in the order they were accepted.
pub fn combine(run: impl IntoIterator<Item = Changes>) -> BTreeMap<String, Edit> {
    let mut out: BTreeMap<String, Edit> = BTreeMap::new();
    for c in run {
        let put = c.put.into_iter().map(|d| (d.id.clone(), d.version, Some(d)));
        let delete = c.delete.into_iter().map(|d| {
            let (id, version) = d.into_parts();
            (id, version, None)
        });
        for (id, version, document) in put.chain(delete) {
            let mut new = Edit { document, version, forced: version.is_none() };
            if let Some(before) = out.get(&id) {
                // compared with each other even if both are forced
                if version.is_some_and(|v| before.version.is_some_and(|b| b >= v)) {
                    continue;
                }
                new.forced |= before.forced;
            }
            out.insert(id, new);
        }
    }
    out
}

/// Deletions that had a version, by `id`, so that an older change can't bring the document back.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Removed(BTreeMap<String, Removal>);

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Removal {
    version: u64,
    at: Timestamp,
}

impl Removed {
    pub fn version(&self, id: &str) -> Option<u64> {
        self.0.get(id).map(|r| r.version)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Notes the changes that are carried out, and forgets what is old.
    pub fn update(&mut self, changes: &BTreeMap<String, Edit>, now: Timestamp) {
        for (id, c) in changes {
            match (&c.document, c.version) {
                (None, Some(version)) => _ = self.0.insert(id.clone(), Removal { version, at: now }),
                _ => _ = self.0.remove(id),
            }
        }
        self.0.retain(|_, r| r.at > now - REMEMBER);
        let mut size: usize = self.0.keys().map(|id| id.len() + ENTRY).sum();
        if size > MAX_REMEMBERED {
            let mut oldest: Vec<_> = self.0.iter().map(|(id, r)| (r.at, id.clone())).collect();
            oldest.sort();
            for (_, id) in oldest {
                if size <= MAX_REMEMBERED {
                    break;
                }
                size -= id.len() + ENTRY;
                self.0.remove(&id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn many_deletions_forget_the_oldest() {
        let mut removed = Removed::default();
        let time = |n: u64| Timestamp::from_millis(1_800_000_000_000 + n as i64);
        for n in 0..50 {
            let change = Edit { document: None, version: Some(n), forced: false };
            removed.update(&BTreeMap::from([(format!("d{n:02}"), change)]), time(n));
        }
        assert_eq!(removed.0.len(), MAX_REMEMBERED / (ENTRY + 3));
        assert_eq!((removed.version("d49"), removed.version("d00")), (Some(49), None));
    }
}
