//! One file per segment, and a directory that reads it through a block cache.
//!
//! Layout: the segment's files and the order of its `id`s, then a footer: copies of the parts that every search needs (what
//! opening the segment and each field's word dictionary reads), a JSON table of contents, and the
//! lengths of both as two little-endian `u32`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use rondine::{Error, Result};
use serde::{Deserialize, Serialize};
use tantivy::directory::error::{DeleteError, LockError, OpenReadError, OpenWriteError};
use tantivy::directory::{
    Directory, DirectoryLock, FileHandle, Lock, OwnedBytes, RamDirectory, WatchCallback, WatchHandle, WritePtr,
};
use tantivy::{HasLen, Index};

use super::{internal, search};

/// Unit of the cache. Smaller means less data per search, larger means fewer requests.
/// Tests use tiny blocks, so that even small segments have parts to fetch.
pub const BLOCK: usize = if cfg!(test) { 1024 } else { 16 * 1024 };
const META: &str = "meta.json";
/// Our own file: the place of each document in `id` order, as `u32`s.
const RANKS: &str = "ranks";

#[derive(Serialize, Deserialize)]
struct Contents {
    files: BTreeMap<PathBuf, Range<usize>>,
    /// Tantivy's own description of the segment.
    meta: String,
    /// The parts copied into the footer, in order.
    hot: Vec<Range<usize>>,
}

#[derive(Default)]
struct Cache {
    blocks: HashMap<usize, OwnedBytes>,
    /// The parts from the footer, by where they start. They don't overlap.
    hot: BTreeMap<usize, OwnedBytes>,
    /// The whole file, if it was loaded at once.
    whole: Option<OwnedBytes>,
    missing: BTreeSet<usize>,
    /// When set, every read is noted here.
    trace: Option<Vec<Range<usize>>>,
}

/// Reads a segment file from the blocks in memory. Reading any other block fails and is noted,
/// so that the caller can fetch it and try again.
#[derive(Clone)]
pub struct PackDirectory {
    files: Arc<BTreeMap<PathBuf, Range<usize>>>,
    meta: Arc<str>,
    data_len: usize,
    cache: Arc<Mutex<Cache>>,
}

fn damaged(what: &str) -> Error {
    Error::internal(format!("damaged segment file: {what}"))
}

/// Sorts ranges and joins those that overlap or nearly touch.
fn join(mut l: Vec<Range<usize>>) -> Vec<Range<usize>> {
    const GAP: usize = 64;
    l.sort_by_key(|r| r.start);
    let mut out: Vec<Range<usize>> = vec![];
    for r in l {
        match out.last_mut() {
            Some(last) if r.start <= last.end + GAP => last.end = last.end.max(r.end),
            _ => out.push(r),
        }
    }
    out
}

fn block_range(b: usize, len: usize) -> Range<usize> {
    b * BLOCK..((b + 1) * BLOCK).min(len)
}

/// Packs the only segment of an index; returns the file and the length of its footer. Takes the
/// index, to free its memory early.
pub(super) fn pack(index: Index, ram: RamDirectory) -> Result<(Vec<u8>, usize)> {
    let mut out = vec![];
    let mut files = BTreeMap::new();
    let listed: BTreeSet<PathBuf> = index.load_metas().map_err(internal)?.list_segment_files().into_iter().collect();
    for path in listed {
        if !ram.exists(&path).map_err(|e| internal(e.into()))? {
            continue;
        }
        let file = ram.open_read(&path).map_err(|e| internal(e.into()))?;
        let bytes = file.read_bytes().map_err(|e| internal(e.into()))?;
        files.insert(path, out.len()..out.len() + bytes.len());
        out.extend_from_slice(&bytes);
    }
    let meta = ram.atomic_read(Path::new(META)).map_err(|e| internal(e.into()))?;
    let meta = String::from_utf8(meta).map_err(|_| damaged("meta"))?;

    drop((index, ram));

    let dir = PackDirectory::new(files.clone(), &meta, out.len());
    dir.supply(0, &out);
    let ranks = search::ranks(&search::open(&dir).map_err(internal)?).map_err(internal)?;
    files.insert(RANKS.into(), out.len()..out.len() + ranks.len() * 4);
    out.extend(ranks.iter().flat_map(|r| r.to_le_bytes()));
    let data_len = out.len();
    dir.cache().trace = Some(vec![]);
    let searcher = search::open(&dir).map_err(internal)?;
    for r in searcher.segment_readers() {
        for (field, _) in searcher.schema().fields().filter(|(_, e)| e.is_indexed()) {
            r.inverted_index(field).map_err(internal)?;
        }
    }
    let hot = join(dir.cache().trace.take().unwrap_or_default());

    for r in &hot {
        out.extend_from_within(r.clone());
    }
    let hot_len = out.len() - data_len;
    let json = serde_json::to_vec(&Contents { files, meta, hot })?;
    out.extend_from_slice(&json);
    out.extend_from_slice(&(hot_len as u32).to_le_bytes());
    out.extend_from_slice(&(json.len() as u32).to_le_bytes());
    let footer = out.len() - data_len;
    Ok((out, footer))
}

impl PackDirectory {
    fn new(files: BTreeMap<PathBuf, Range<usize>>, meta: &str, data_len: usize) -> Self {
        PackDirectory { files: Arc::new(files), meta: meta.into(), data_len, cache: Default::default() }
    }

    fn cache(&self) -> MutexGuard<'_, Cache> {
        // a panic elsewhere can't leave the cache half changed
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Opens a segment file of `size` bytes from its footer alone.
    pub fn from_footer(size: usize, footer: &[u8]) -> Result<Self> {
        let number = |from_end: usize| -> Option<usize> {
            let at = footer.len().checked_sub(from_end)?;
            Some(u32::from_le_bytes(footer[at..at + 4].try_into().ok()?) as usize)
        };
        let (hot_len, json_len) = number(8).zip(number(4)).ok_or_else(|| damaged("too short"))?;
        if hot_len + json_len + 8 != footer.len() || footer.len() > size {
            return Err(damaged("lengths"));
        }
        let c: Contents = serde_json::from_slice(&footer[hot_len..hot_len + json_len]).map_err(|_| damaged("contents"))?;
        let dir = Self::new(c.files, &c.meta, size - footer.len());
        let mut at = 0;
        for r in c.hot {
            if r.start >= r.end || r.end > dir.data_len || at + r.len() > hot_len {
                return Err(damaged("parts"));
            }
            dir.cache().hot.insert(r.start, OwnedBytes::new(footer[at..at + r.len()].to_vec()));
            at += r.len();
        }
        Ok(dir)
    }

    /// Opens a segment file that is completely in memory.
    pub fn whole(bytes: Vec<u8>, footer: usize) -> Result<Self> {
        let start = bytes.len().checked_sub(footer).ok_or_else(|| damaged("too short"))?;
        let dir = Self::from_footer(bytes.len(), &bytes[start..])?;
        let mut c = dir.cache();
        c.hot.clear();
        c.whole = Some(OwnedBytes::new(bytes));
        drop(c);
        Ok(dir)
    }

    /// Adds fetched bytes. `start` must be the start of a range from `take_missing`.
    pub fn supply(&self, start: usize, bytes: &[u8]) {
        let mut c = self.cache();
        for (i, chunk) in bytes.chunks(BLOCK).enumerate() {
            c.blocks.insert(start / BLOCK + i, OwnedBytes::new(chunk.to_vec()));
        }
    }

    /// The ranges that reads asked for and didn't find, neighbours joined. Clears the list.
    pub fn take_missing(&self) -> Vec<Range<usize>> {
        let mut out: Vec<Range<usize>> = vec![];
        for b in std::mem::take(&mut self.cache().missing) {
            let r = block_range(b, self.data_len);
            match out.last_mut() {
                Some(last) if last.end == r.start => last.end = r.end,
                _ => out.push(r),
            }
        }
        out
    }

    /// The place of each document in `id` order.
    pub(super) fn ranks(&self) -> io::Result<Vec<u32>> {
        let range = self.files.get(Path::new(RANKS)).cloned().ok_or(io::ErrorKind::NotFound)?;
        Ok(self.read(range)?.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)).collect())
    }

    pub(super) fn has_missing(&self) -> bool {
        !self.cache().missing.is_empty()
    }

    fn read(&self, r: Range<usize>) -> io::Result<OwnedBytes> {
        if r.is_empty() {
            return Ok(OwnedBytes::empty());
        }
        if r.end > self.data_len {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "read past the end of the segment"));
        }
        let blocks = r.start / BLOCK..(r.end - 1) / BLOCK + 1;
        let mut c = self.cache();
        if let Some(t) = &mut c.trace {
            t.push(r.clone());
        }
        if let Some(whole) = &c.whole {
            return Ok(whole.slice(r));
        }
        if let Some((start, part)) = c.hot.range(..=r.start).next_back().filter(|(s, p)| r.end <= *s + p.len()) {
            return Ok(part.slice(r.start - start..r.end - start));
        }
        let missing: Vec<_> = blocks.clone().filter(|b| !c.blocks.contains_key(b)).collect();
        if !missing.is_empty() {
            c.missing.extend(missing);
            return Err(io::Error::new(io::ErrorKind::WouldBlock, "block not in memory"));
        }
        let within = |b: usize| r.start.max(b * BLOCK) - b * BLOCK..r.end.min((b + 1) * BLOCK) - b * BLOCK;
        if blocks.len() == 1 {
            return Ok(c.blocks[&blocks.start].slice(within(blocks.start)));
        }
        let mut out = Vec::with_capacity(r.len());
        for b in blocks {
            out.extend_from_slice(&c.blocks[&b][within(b)]);
        }
        Ok(OwnedBytes::new(out))
    }
}

impl std::fmt::Debug for PackDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PackDirectory")
    }
}

#[derive(Debug)]
struct PackFile {
    dir: PackDirectory,
    range: Range<usize>,
}

impl HasLen for PackFile {
    fn len(&self) -> usize {
        self.range.len()
    }
}

impl FileHandle for PackFile {
    fn read_bytes(&self, r: Range<usize>) -> io::Result<OwnedBytes> {
        self.dir.read(self.range.start + r.start..self.range.start + r.end)
    }
}

/// Read-only: everything that would write fails.
impl Directory for PackDirectory {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        let range = self.files.get(path).cloned().ok_or_else(|| OpenReadError::FileDoesNotExist(path.into()))?;
        Ok(Arc::new(PackFile { dir: self.clone(), range }))
    }
    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        Ok(path == Path::new(META) || self.files.contains_key(path))
    }
    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        match path == Path::new(META) {
            true => Ok(self.meta.as_bytes().to_vec()),
            false => Err(OpenReadError::FileDoesNotExist(path.into())),
        }
    }
    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        Err(DeleteError::FileDoesNotExist(path.into()))
    }
    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        Err(OpenWriteError::FileAlreadyExists(path.into()))
    }
    fn atomic_write(&self, _: &Path, _: &[u8]) -> io::Result<()> {
        Err(io::ErrorKind::PermissionDenied.into())
    }
    fn sync_directory(&self) -> io::Result<()> {
        Ok(())
    }
    fn acquire_lock(&self, _: &Lock) -> Result<DirectoryLock, LockError> {
        Ok(DirectoryLock::from(Box::new(())))
    }
    fn watch(&self, _: WatchCallback) -> tantivy::Result<WatchHandle> {
        Ok(WatchHandle::empty())
    }
}
