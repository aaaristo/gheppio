//! One file per segment, and a directory that reads it through a block cache.
//!
//! Layout: the segment's files, then a footer: copies of the blocks needed to open the segment,
//! a JSON table of contents, and the lengths of both.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tantivy::directory::error::{DeleteError, LockError, OpenReadError, OpenWriteError};
use tantivy::directory::{
    Directory, DirectoryLock, FileHandle, Lock, OwnedBytes, RamDirectory, WatchCallback, WatchHandle, WritePtr,
};
use tantivy::{HasLen, Index};

use crate::Res;

pub const BLOCK: usize = 64 * 1024;

#[derive(Default)]
struct Cache {
    blocks: HashMap<usize, OwnedBytes>,
    missing: BTreeSet<usize>,
    /// When set, every block read is noted here (to find out what opening needs).
    trace: Option<BTreeSet<usize>>,
}

#[derive(Clone)]
pub struct PackDirectory {
    files: Arc<BTreeMap<PathBuf, Range<usize>>>,
    meta: Arc<Vec<u8>>,
    /// The whole data, when it is in memory anyway: pieces and where they start. No file of the
    /// segment is split over two pieces.
    whole: Option<Arc<Vec<(usize, OwnedBytes)>>>,
    cache: Arc<Mutex<Cache>>,
    data_len: usize,
}

impl std::fmt::Debug for PackDirectory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("PackDirectory") }
}

fn bad(m: &str) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, m) }

/// Packs the only segment of an index. Returns the pieces of the file in order, without copying the
/// segment, so that they can be uploaded one by one. The last piece is the footer.
pub fn pack(index: &Index, ram: &RamDirectory) -> Res<Vec<OwnedBytes>> {
    let mut pieces = vec![];
    let mut data_len = 0;
    let mut toc = serde_json::Map::new();
    let mut files: Vec<PathBuf> = index.load_metas()?.list_segment_files().into_iter().collect();
    files.sort();
    for p in files {
        if !ram.exists(&p)? { continue; }
        // the raw file, with Tantivy's own footer
        let b = ram.open_read(&p)?.read_bytes()?;
        toc.insert(p.to_string_lossy().into(), serde_json::json!([data_len, data_len + b.len()]));
        let start = data_len;
        data_len += b.len();
        pieces.push((start, b));
    }
    let meta = String::from_utf8(ram.atomic_read(Path::new("meta.json"))?).map_err(|_| bad("meta"))?;

    let mut dir = PackDirectory::new(parse_files(&toc)?, meta.clone().into_bytes(), data_len);
    dir.whole = Some(Arc::new(pieces.clone()));
    dir.cache.lock().unwrap().trace = Some(BTreeSet::new());
    let searcher = crate::search::open(&dir)?;
    // the start of every field's index, and the whole word dictionary: looking up words is most of
    // the rounds of a cold search otherwise
    for r in searcher.segment_readers() {
        for (field, e) in searcher.schema().fields() { if e.is_indexed() { r.inverted_index(field)?; } }
    }
    for (p, r) in dir.files.iter() { if p.extension().is_some_and(|e| e == "term") { dir.read(r.clone())?; } }
    let hot = dir.cache.lock().unwrap().trace.take().unwrap();

    let mut footer = vec![];
    for b in &hot {
        let r = block_range(*b, data_len);
        for (start, p) in &pieces {
            let (from, to) = (r.start.max(*start), r.end.min(start + p.len()));
            if from < to { footer.extend_from_slice(&p[from - start..to - start]); }
        }
    }
    let hot_len = footer.len();
    let json = serde_json::to_vec(&serde_json::json!({ "files": toc, "meta": meta, "hot": hot })).unwrap();
    footer.extend_from_slice(&json);
    footer.extend_from_slice(&(hot_len as u32).to_le_bytes());
    footer.extend_from_slice(&(json.len() as u32).to_le_bytes());
    Ok(pieces.into_iter().map(|p| p.1).chain([OwnedBytes::new(footer)]).collect())
}

fn block_range(b: usize, len: usize) -> Range<usize> { b * BLOCK..((b + 1) * BLOCK).min(len) }

fn parse_files(toc: &serde_json::Map<String, serde_json::Value>) -> io::Result<BTreeMap<PathBuf, Range<usize>>> {
    toc.iter()
        .map(|(k, v)| {
            let n = |i: usize| v[i].as_u64().map(|x| x as usize).ok_or_else(|| bad("range"));
            Ok((PathBuf::from(k), n(0)?..n(1)?))
        })
        .collect()
}

/// Length of the footer, from the last 8 bytes of a pack.
pub fn footer_len(tail: &[u8]) -> usize {
    let n = |r: Range<usize>| u32::from_le_bytes(tail[r].try_into().unwrap()) as usize;
    let t = tail.len();
    n(t - 8..t - 4) + n(t - 4..t) + 8
}

impl PackDirectory {
    fn new(files: BTreeMap<PathBuf, Range<usize>>, meta: Vec<u8>, data_len: usize) -> Self {
        PackDirectory { files: Arc::new(files), meta: Arc::new(meta), whole: None, cache: Default::default(), data_len }
    }

    /// Opens a pack from its footer alone.
    pub fn from_footer(pack_len: usize, footer: &[u8]) -> io::Result<Self> {
        let t = footer.len();
        let json_len = u32::from_le_bytes(footer[t - 4..].try_into().unwrap()) as usize;
        let v: serde_json::Value = serde_json::from_slice(&footer[t - 8 - json_len..t - 8]).map_err(|_| bad("footer"))?;
        let dir = Self::new(
            parse_files(v["files"].as_object().ok_or_else(|| bad("files"))?)?,
            v["meta"].as_str().ok_or_else(|| bad("meta"))?.as_bytes().to_vec(),
            pack_len - t,
        );
        let mut at = 0;
        for b in v["hot"].as_array().ok_or_else(|| bad("hot"))? {
            let r = block_range(b.as_u64().unwrap() as usize, dir.data_len);
            dir.supply(r.start, &footer[at..at + r.len()]);
            at += r.len();
        }
        Ok(dir)
    }

    pub fn in_memory(pack: Vec<u8>) -> io::Result<Self> {
        let f = pack.len() - footer_len(&pack);
        let mut dir = Self::from_footer(pack.len(), &pack[f..])?;
        dir.cache = Default::default(); // the copies of the hot blocks aren't needed
        dir.whole = Some(Arc::new(vec![(0, OwnedBytes::new(pack))]));
        Ok(dir)
    }

    /// Adds fetched bytes; `start` is a block boundary.
    pub fn supply(&self, start: usize, bytes: &[u8]) {
        let mut c = self.cache.lock().unwrap();
        for (i, chunk) in bytes.chunks(BLOCK).enumerate() {
            c.blocks.insert(start / BLOCK + i, OwnedBytes::new(chunk.to_vec()));
        }
    }

    /// Ranges that reads asked for and didn't find, neighbours joined. Clears the list.
    pub fn take_missing(&self) -> Vec<Range<usize>> {
        let mut out: Vec<Range<usize>> = vec![];
        for b in std::mem::take(&mut self.cache.lock().unwrap().missing) {
            let r = block_range(b, self.data_len);
            match out.last_mut() {
                Some(l) if l.end == r.start => l.end = r.end,
                _ => out.push(r),
            }
        }
        out
    }

    /// Which of the segment's files a range touches, with each file's size (to explain reads).
    pub fn files_in(&self, r: &Range<usize>) -> Vec<(String, usize)> {
        self.files.iter().filter(|(_, f)| f.start < r.end && r.start < f.end)
            .map(|(p, f)| (p.extension().unwrap_or_default().to_string_lossy().into(), f.len())).collect()
    }

    /// Bytes of the blocks in memory.
    pub fn cached(&self) -> usize { self.cache.lock().unwrap().blocks.values().map(|b| b.len()).sum() }

    pub fn has_missing(&self) -> bool { !self.cache.lock().unwrap().missing.is_empty() }

    fn read(&self, r: Range<usize>) -> io::Result<OwnedBytes> {
        if r.is_empty() { return Ok(OwnedBytes::empty()); }
        let blocks = r.start / BLOCK..(r.end - 1) / BLOCK + 1;
        let mut c = self.cache.lock().unwrap();
        if let Some(t) = &mut c.trace { t.extend(blocks.clone()); }
        if let Some(w) = &self.whole {
            let (start, p) = &w[w.partition_point(|(start, _)| *start <= r.start) - 1];
            return Ok(p.slice(r.start - start..r.end - start));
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
        for b in blocks { out.extend_from_slice(&c.blocks[&b][within(b)]); }
        Ok(OwnedBytes::new(out))
    }
}

#[derive(Debug)]
struct PackFile { dir: PackDirectory, range: Range<usize> }
impl HasLen for PackFile { fn len(&self) -> usize { self.range.len() } }
impl FileHandle for PackFile {
    fn read_bytes(&self, r: Range<usize>) -> io::Result<OwnedBytes> {
        self.dir.read(self.range.start + r.start..self.range.start + r.end)
    }
}

impl Directory for PackDirectory {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        let range = self.files.get(path).cloned().ok_or_else(|| OpenReadError::FileDoesNotExist(path.into()))?;
        Ok(Arc::new(PackFile { dir: self.clone(), range }))
    }
    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        Ok(self.files.contains_key(path) || path == Path::new("meta.json"))
    }
    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        if path == Path::new("meta.json") { return Ok(self.meta.to_vec()); }
        Err(OpenReadError::FileDoesNotExist(path.into()))
    }
    fn delete(&self, path: &Path) -> Result<(), DeleteError> { Err(DeleteError::FileDoesNotExist(path.into())) }
    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        Err(OpenWriteError::FileAlreadyExists(path.into()))
    }
    fn atomic_write(&self, _: &Path, _: &[u8]) -> io::Result<()> { Err(io::ErrorKind::PermissionDenied.into()) }
    fn sync_directory(&self) -> io::Result<()> { Ok(()) }
    fn acquire_lock(&self, _: &Lock) -> Result<DirectoryLock, LockError> { Ok(DirectoryLock::from(Box::new(()))) }
    fn watch(&self, _: WatchCallback) -> tantivy::Result<WatchHandle> { Ok(WatchHandle::empty()) }
}
