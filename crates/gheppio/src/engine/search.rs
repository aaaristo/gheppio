//! "Run, fetch what's missing, run again" over several segments (DESIGN.md, section 6).

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;

use rondine::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tantivy::directory::Directory;
use tantivy::postings::TermInfo;
use tantivy::query::{Bm25StatisticsProvider, EnableScoring, Query};
use tantivy::schema::{Field, IndexRecordOption, Value as _};
use tantivy::{DocAddress, DocSet, Index, ReloadPolicy, Searcher, TantivyDocument, Term, TERMINATED};

use super::document::format_date;
use super::{internal, Deleted};
use super::pack::PackDirectory;
use super::query::{Expansions, Plan, Prefix, MAX_PREFIX_WORDS};
use super::schema::{Compiled, IndexSchema, ID, VERSION};

pub const MAX_LIMIT: usize = 100;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchRequest {
    #[serde(default)]
    pub query: String,
    /// Fields that must have exactly this value.
    #[serde(default)]
    pub filter: BTreeMap<String, String>,
    #[serde(default)]
    pub limit: Option<usize>,
    /// How documents are found.
    #[serde(default, rename = "match")]
    pub by: Match,
    /// Wait until this batch is indexed.
    #[serde(default)]
    pub at_least: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Match {
    #[default]
    Words,
    Meaning,
    Both,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hit {
    pub id: String,
    pub score: f32,
    /// `parent` and the stored fields.
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}

/// A hit, and where it is stored: its segment, by the order they were added, and its number there.
#[derive(Debug, Clone)]
pub struct Placed {
    pub hit: Hit,
    pub segment: usize,
    pub doc: u32,
}

/// What some of the segments add to the statistics of a search. Only valid for the same request and schema.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Counts {
    documents: u64,
    /// Words per field, by the number of the field.
    words: Vec<(u32, u64)>,
    /// Documents with each word of the query, in the order of `Search::words`.
    frequencies: Vec<u64>,
    /// What each prefix stands for, in the order of `Plan::prefixes`.
    prefixes: Vec<Vec<String>>,
}

pub(super) fn open(dir: &(impl Directory + Clone)) -> tantivy::Result<Searcher> {
    let index = Index::open(dir.clone())?;
    // `Manual`: the default starts a thread that watches for changes
    let reader = index.reader_builder().reload_policy(ReloadPolicy::Manual).doc_store_cache_num_blocks(4);
    Ok(reader.try_into()?.searcher())
}

/// Word statistics of all segments, so that scores don't depend on how documents are split up.
#[derive(Default)]
struct Statistics {
    documents: u64,
    words: HashMap<Field, u64>,
    frequencies: HashMap<Term, u64>,
}

impl Bm25StatisticsProvider for Statistics {
    fn total_num_tokens(&self, f: Field) -> tantivy::Result<u64> {
        Ok(self.words.get(&f).copied().unwrap_or(0))
    }
    fn total_num_docs(&self) -> tantivy::Result<u64> {
        Ok(self.documents)
    }
    fn doc_freq(&self, t: &Term) -> tantivy::Result<u64> {
        Ok(self.frequencies.get(t).copied().unwrap_or(0))
    }
}

struct Segment {
    dir: PackDirectory,
    searcher: Option<Searcher>,
    /// Its statistics are included and the matches of every word are in memory.
    counted: bool,
    deleted: Deleted,
    /// Place of each document in `id` order. Only loaded when equal scores need it.
    ranks: Option<Vec<u32>>,
    top: Option<Vec<(f32, u32)>>,
}

impl Segment {
    /// Turns a failed read of a missing block into `None`; other errors are real.
    fn wait<T>(&self, r: tantivy::Result<T>) -> Result<Option<T>> {
        match r {
            Ok(v) => Ok(Some(v)),
            Err(_) if self.dir.has_missing() => Ok(None),
            Err(e) => Err(internal(e)),
        }
    }
}

/// One search. Call `run` until it returns the hits, and supply the missing blocks in between.
pub struct Search {
    compiled: Compiled,
    plan: Plan,
    /// The query without prefixes, to know its words.
    words: Vec<(Term, bool)>,
    limit: usize,
    by_meaning: bool,
    segments: Vec<Segment>,
    statistics: Statistics,
    /// `statistics` is complete, and already includes the segments of this search.
    totals: bool,
    expansions: Expansions,
    winners: Option<Vec<(f32, usize, u32)>>,
}

impl Search {
    pub fn new(schema: &IndexSchema, request: &SearchRequest) -> Result<Search> {
        let limit = request.limit.unwrap_or(10);
        if !(1..=MAX_LIMIT).contains(&limit) {
            return Err(Error::invalid(format!("limit must be 1 to {MAX_LIMIT}")));
        }
        let compiled = schema.compile()?;
        let plan = Plan::new(&compiled, &request.query, &request.filter, request.by == Match::Meaning)?;
        let mut words: BTreeMap<Term, bool> = BTreeMap::new();
        plan.query(&Expansions::new()).query_terms(&mut |t, positions| *words.entry(t.clone()).or_default() |= positions);
        Ok(Search {
            compiled,
            plan,
            words: words.into_iter().collect(),
            limit,
            by_meaning: request.by == Match::Meaning,
            segments: vec![],
            statistics: Statistics::default(),
            totals: false,
            expansions: Expansions::new(),
            winners: None,
        })
    }

    /// What the text model should read of the query.
    pub fn meaning(&self) -> &str {
        &self.plan.meaning
    }

    /// For a search by meaning: per segment, the documents that are deleted or that the filter and
    /// excluded words leave out. `None` as in `run`.
    pub fn hidden(&mut self) -> Result<Option<Vec<Deleted>>> {
        if self.plan.matches_all() {
            return Ok(Some(self.segments.iter().map(|s| s.deleted.clone()).collect()));
        }
        let mut complete = true;
        for i in 0..self.segments.len() {
            complete &= self.count(i)?;
        }
        if !complete {
            return Ok(None);
        }
        let query = self.plan.query(&self.expansions);
        let mut out = vec![];
        for s in &self.segments {
            match s.wait(others(s, &*query)).transpose() {
                Some(l) => out.push(l?),
                None => complete = false,
            }
        }
        Ok(complete.then_some(out))
    }

    /// The place of each document of a segment in `id` order. `None` as in `run`.
    pub fn ranks(&self, segment: usize) -> Result<Option<Vec<u32>>> {
        let s = &self.segments[segment];
        s.wait(s.dir.ranks().map_err(Into::into))
    }

    /// For a search by meaning: sets the best documents of each segment, best first. `run` then only
    /// chooses among them.
    pub fn choose(&mut self, best: Vec<Vec<(f32, u32)>>) {
        for (s, best) in self.segments.iter_mut().zip(best) {
            s.top = Some(best);
        }
    }

    /// Adds a segment. All of them must be there before the first `run`.
    pub fn add(&mut self, dir: PackDirectory, deleted: Deleted) {
        self.segments.push(Segment { dir, searcher: None, counted: false, deleted, ranks: None, top: None });
    }

    /// Whether this search must know the counts of all segments: scores depend on them, and so does whether a
    /// prefix stands for too many words.
    pub fn needs_counts(&self) -> bool {
        let ranked = !self.by_meaning && !self.words.is_empty();
        ranked || !self.plan.prefixes().is_empty()
    }

    /// Adds what other segments counted.
    pub fn add_counts(&mut self, c: Counts) -> Result<()> {
        let prefixes = self.plan.prefixes();
        if c.frequencies.len() != self.words.len() || c.prefixes.len() != prefixes.len() {
            return Err(Error::internal("the counts are of another search"));
        }
        if !self.totals {
            self.statistics.documents += c.documents;
            for ((t, _), n) in self.words.iter().zip(c.frequencies) {
                *self.statistics.frequencies.entry(t.clone()).or_default() += n;
            }
            for (f, n) in c.words {
                *self.statistics.words.entry(Field::from_field_id(f)).or_default() += n;
            }
        }
        for (prefix, words) in prefixes.into_iter().zip(c.prefixes) {
            let all = self.expansions.entry(prefix.clone()).or_default();
            all.extend(words);
            if all.len() > MAX_PREFIX_WORDS {
                return Err(too_many(&prefix));
            }
        }
        Ok(())
    }

    /// Uses these counts of all segments, instead of only those that this search has.
    pub fn set_totals(&mut self, c: Counts) -> Result<()> {
        self.add_counts(c)?;
        self.totals = true;
        Ok(())
    }

    /// The counts so far, without the words of prefixes: a segment only needs those it has itself.
    pub fn totals(&self) -> Counts {
        Counts { prefixes: vec![vec![]; self.plan.prefixes().len()], ..self.counts() }
    }

    fn counts(&self) -> Counts {
        let st = &self.statistics;
        let words_of = |p: &Prefix| self.expansions.get(p).map(|w| w.iter().cloned().collect()).unwrap_or_default();
        Counts {
            documents: st.documents,
            words: st.words.iter().map(|(f, n)| (f.field_id(), *n)).collect(),
            frequencies: self.words.iter().map(|(t, _)| st.frequencies.get(t).copied().unwrap_or(0)).collect(),
            prefixes: self.plan.prefixes().iter().map(words_of).collect(),
        }
    }

    /// Counts all segments of this search. `None` as in `run`.
    pub fn count_all(&mut self) -> Result<Option<Counts>> {
        let mut complete = true;
        for i in 0..self.segments.len() {
            complete &= self.count(i)?;
        }
        Ok(complete.then(|| self.counts()))
    }

    /// Runs as far as the blocks in memory allow. `None` means: fetch what `take_missing`
    /// returns, `supply` it and run again.
    pub fn run(&mut self) -> Result<Option<Vec<Placed>>> {
        // Each phase needs the one before to be complete in every segment. Within a phase all
        // segments go as far as they can, to ask for many blocks at once.
        let mut complete = true;
        for i in 0..self.segments.len() {
            complete &= self.count(i)?; // opens the segment, too
        }
        if !complete {
            return Ok(None);
        }

        let query = self.plan.query(&self.expansions);
        for s in &mut self.segments {
            if s.top.is_none() {
                complete &= find_top(s, &*query, self.limit, &self.statistics)?;
            }
        }
        if !complete {
            return Ok(None);
        }

        let winners = self.winners.get_or_insert_with(|| {
            let mut all: Vec<_> = (self.segments.iter().enumerate())
                .flat_map(|(i, s)| s.top.iter().flatten().map(move |(score, a)| (*score, i, *a)))
                .collect();
            all.sort_by(|a, b| b.0.total_cmp(&a.0));
            // everything tied with the last place stays, because the `id`s decide
            if let Some(last) = all.get(self.limit - 1).map(|w| w.0) {
                all.retain(|w| w.0 >= last);
            }
            all
        });
        let winners = winners.clone();
        let Some(mut hits) = self.load(&winners)? else { return Ok(None) };
        hits.sort_by(|a, b| b.hit.score.total_cmp(&a.hit.score).then_with(|| a.hit.id.cmp(&b.hit.id)));
        hits.truncate(self.limit);
        Ok(Some(hits))
    }

    /// Reads the stored fields of documents, given as score, segment and number. `None` as in `run`.
    pub fn load(&mut self, documents: &[(f32, usize, u32)]) -> Result<Option<Vec<Placed>>> {
        let (mut hits, mut complete) = (vec![], true);
        for &(score, segment, doc) in documents {
            let s = &mut self.segments[segment];
            if s.searcher.is_none() {
                s.searcher = s.wait(open(&s.dir))?;
            }
            let found = match &s.searcher {
                Some(searcher) => s.wait(searcher.doc::<TantivyDocument>(DocAddress::new(0, doc)))?,
                None => None,
            };
            match found {
                Some(d) => hits.push(Placed { hit: hit(&self.compiled, score, &d), segment, doc }),
                None => complete = false,
            }
        }
        Ok(complete.then_some(hits))
    }

    /// Opens a segment, adds its statistics and expands prefixes. `false` if a block is missing.
    fn count(&mut self, i: usize) -> Result<bool> {
        let s = &mut self.segments[i];
        if s.counted {
            return Ok(true);
        }
        if s.searcher.is_none() {
            s.searcher = s.wait(open(&s.dir))?;
        }
        let Some(searcher) = &s.searcher else { return Ok(false) };
        let mut complete = true;
        let (mut c, mut tokens) = (Counts::default(), BTreeMap::new());
        for (term, positions) in &self.words {
            match s.wait(searcher.doc_freq(term))? {
                Some(n) => c.frequencies.push(n),
                None => complete = false,
            }
            match s.wait(searcher.total_num_tokens(term.field()))? {
                Some(n) => _ = tokens.insert(term.field().field_id(), n),
                None => complete = false,
            }
            let option = if *positions { IndexRecordOption::WithFreqsAndPositions } else { IndexRecordOption::WithFreqs };
            complete &= s.wait(prefetch(searcher, term, option))?.is_some();
        }
        for prefix in self.plan.prefixes() {
            let Some(words) = s.wait(expand(searcher, &prefix))? else {
                complete = false;
                continue;
            };
            if words.len() > MAX_PREFIX_WORDS {
                return Err(too_many(&prefix));
            }
            for w in &words {
                let term = Term::from_field_text(prefix.field, w);
                complete &= s.wait(prefetch(searcher, &term, IndexRecordOption::Basic))?.is_some();
            }
            c.prefixes.push(words);
        }
        if !complete {
            return Ok(false);
        }

        // deleted documents count until a merge removes them, as they do in the words' statistics
        c.documents = searcher.segment_readers().iter().map(|r| r.max_doc() as u64).sum();
        c.words = tokens.into_iter().collect();
        // nothing above changed the totals, so each segment is counted exactly once
        self.add_counts(c)?;
        self.segments[i].counted = true;
        Ok(true)
    }

    /// The missing ranges, by segment in the order they were added.
    pub fn take_missing(&self) -> Vec<(usize, Range<usize>)> {
        let segments = self.segments.iter().enumerate();
        segments.flat_map(|(i, s)| s.dir.take_missing().into_iter().map(move |r| (i, r))).collect()
    }

    pub fn supply(&self, segment: usize, start: usize, bytes: &[u8]) {
        self.segments[segment].dir.supply(start, bytes)
    }
}

fn too_many(p: &Prefix) -> Error {
    Error::limit_exceeded(format!("`{}*` stands for more than {MAX_PREFIX_WORDS} words; use a longer start", p.start))
}

/// Finds the best documents of one segment. `false` if a block is missing.
fn find_top(s: &mut Segment, q: &dyn Query, limit: usize, st: &Statistics) -> Result<bool> {
    let Some(searcher) = &s.searcher else { return Ok(false) };
    if s.ranks.is_none() {
        let Some((best, cut)) = s.wait(top(searcher, q, limit, st, &s.deleted, None))? else { return Ok(false) };
        if !cut {
            s.top = Some(best);
            return Ok(true);
        }
        // Several documents share the last place. The first `id`s get it, so that the answer
        // doesn't depend on where documents are stored.
        s.ranks = s.wait(s.dir.ranks().map_err(Into::into))?;
    }
    let Some(ranks) = &s.ranks else { return Ok(false) };
    s.top = s.wait(top(searcher, q, limit, st, &s.deleted, Some(ranks)))?.map(|t| t.0);
    Ok(s.top.is_some())
}

/// The documents of a segment that don't match, or are deleted.
fn others(s: &Segment, q: &dyn Query) -> tantivy::Result<Deleted> {
    let Some(searcher) = &s.searcher else { return Ok(s.deleted.clone()) };
    let r = searcher.segment_reader(0);
    let mut out = Deleted::all(r.max_doc());
    let weight = q.weight(EnableScoring::disabled_from_searcher(searcher))?;
    weight.for_each_no_score(r, &mut |docs| {
        docs.iter().filter(|d| !s.deleted.contains(**d)).for_each(|d| out.remove(*d));
    })?;
    Ok(out)
}

/// The best documents, and whether one with the same score as the last was left out.
fn top(
    s: &Searcher,
    q: &dyn Query,
    limit: usize,
    st: &Statistics,
    deleted: &Deleted,
    ranks: Option<&[u32]>,
) -> tantivy::Result<(Vec<(f32, u32)>, bool)> {
    let weight = q.weight(EnableScoring::enabled_from_statistics_provider(st, s))?;
    let place = |doc: u32| ranks.map_or(doc, |r| r[doc as usize]);
    let mut best: Vec<(f32, u32)> = Vec::with_capacity(limit + 1);
    let mut left_out = f32::MIN;
    let mut threshold = f32::MIN;
    for r in s.segment_readers() {
        weight.for_each_pruning(threshold, r, &mut |doc, score| {
            if !deleted.contains(doc) {
                let at = best.partition_point(|b| b.0 > score || (b.0 == score && place(b.1) < place(doc)));
                best.insert(at, (score, doc));
                if best.len() > limit {
                    left_out = left_out.max(best.pop().map_or(f32::MIN, |b| b.0));
                }
                if best.len() == limit {
                    // Only higher scores are reported, and equal ones matter here. The margin also
                    // covers rounding in Tantivy's estimates of what a block can score.
                    let last = best[limit - 1].0;
                    threshold = last - last.abs() * 1e-6 - f32::MIN_POSITIVE;
                }
            }
            threshold
        })?;
    }
    let cut = best.len() == limit && best[limit - 1].0 == left_out;
    Ok((best, cut))
}

/// The place of each document in `id` order. The dictionary of `id`s is sorted, and each belongs to
/// one document.
pub(super) fn ranks(s: &Searcher) -> tantivy::Result<Vec<u32>> {
    let segment = s.segment_reader(0);
    let mut out = vec![0; segment.max_doc() as usize];
    let index = segment.inverted_index(s.schema().get_field(ID)?)?;
    let mut ids = index.terms().stream()?;
    let mut rank = 0;
    while ids.advance() {
        let p = index.read_postings_from_terminfo(ids.value(), IndexRecordOption::Basic)?;
        if p.doc() != TERMINATED {
            out[p.doc() as usize] = rank;
        }
        rank += 1;
    }
    Ok(out)
}

/// A document with one of the wanted `id`s. It may be marked as deleted.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Found {
    /// Place of its `id` in the list given to `find`.
    pub id: usize,
    /// Its number in the segment.
    pub doc: u32,
    pub version: Option<u64>,
}

/// Looking up one `id` takes as long as passing this many in the dictionary, roughly.
pub(super) const LOOKUP_COST: usize = 300;

/// Looks for documents with these `id`s, which must be sorted, and reads their versions if asked to. `None` if a
/// block is missing, as in `Search::run`.
pub fn find(schema: &IndexSchema, dir: &PackDirectory, ids: &[&str], versions: bool) -> Result<Option<Vec<Found>>> {
    debug_assert!(ids.is_sorted());
    let id = schema.compile()?.id;
    let run = || -> tantivy::Result<Vec<Found>> {
        let s = open(dir)?;
        let (mut out, mut failed) = (vec![], None);
        let segment = s.segment_reader(0);
        let index = segment.inverted_index(id)?;
        let mut note = |i: usize, info: &TermInfo| match index.read_postings_from_terminfo(info, IndexRecordOption::Basic) {
            Ok(p) if p.doc() != TERMINATED => out.push(Found { id: i, doc: p.doc(), version: None }),
            Ok(_) => {}
            Err(e) => failed = Some(e),
        };
        let mut missing = None;
        if let (true, Some(first), Some(last)) = (ids.len() * LOOKUP_COST > segment.max_doc() as usize, ids.first(), ids.last()) {
            // both are sorted, so one pass over the dictionary finds them all
            let mut stored = index.terms().range().ge(first).le(last).into_stream()?;
            let mut i = 0;
            while i < ids.len() && stored.advance() {
                while i < ids.len() && ids[i].as_bytes() < stored.key() {
                    i += 1;
                }
                if i < ids.len() && ids[i].as_bytes() == stored.key() {
                    note(i, stored.value());
                }
            }
        } else {
            for (i, text) in ids.iter().enumerate() {
                match index.get_term_info(&Term::from_field_text(id, text)) {
                    Ok(info) => info.iter().for_each(|info| note(i, info)),
                    Err(e) => missing = Some(e),
                }
            }
        }
        if let Some(e) = missing {
            return Err(e.into());
        }
        if let Some(e) = failed {
            return Err(e.into());
        }
        if versions && !out.is_empty() {
            // there is no column if no document has a version
            if let Some(column) = segment.fast_fields().column_opt::<u64>(VERSION)? {
                out.iter_mut().for_each(|f| f.version = column.first(f.doc));
            }
        }
        Ok(out)
    };
    match run() {
        Ok(l) => Ok(Some(l)),
        Err(_) if dir.has_missing() => Ok(None),
        Err(e) => Err(internal(e)),
    }
}

/// Reads the matches of a word now. Left to itself, a search stops at the first missing block.
fn prefetch(s: &Searcher, term: &Term, option: IndexRecordOption) -> tantivy::Result<()> {
    for r in s.segment_readers() {
        let lengths = match s.schema().get_field_entry(term.field()).has_fieldnorms() {
            true => r.get_fieldnorms_reader(term.field()).map(|_| ()),
            false => Ok(()),
        };
        let index = r.inverted_index(term.field())?;
        if let Some(info) = index.get_term_info(term)? {
            index.read_postings_from_terminfo(&info, option)?;
        }
        lengths?;
    }
    Ok(())
}

/// The words with this start in one segment, at most one more than allowed.
fn expand(s: &Searcher, p: &Prefix) -> tantivy::Result<Vec<String>> {
    let mut out = vec![];
    for r in s.segment_readers() {
        let index = r.inverted_index(p.field)?;
        // Both ends, so that only this part of the dictionary is read. No text contains the byte 0xff.
        let end = [p.start.as_bytes(), &[0xff]].concat();
        let mut words = index.terms().range().ge(p.start.as_bytes()).lt(end).limit(MAX_PREFIX_WORDS as u64 + 1).into_stream()?;
        while words.advance() && words.key().starts_with(p.start.as_bytes()) && out.len() <= MAX_PREFIX_WORDS {
            out.push(String::from_utf8_lossy(words.key()).into_owned());
        }
    }
    Ok(out)
}

fn hit(c: &Compiled, score: f32, d: &TantivyDocument) -> Hit {
    let mut id = String::new();
    let mut fields = Map::new();
    for (field, value) in d.field_values() {
        let name = c.tantivy.get_field_name(field);
        let v = match (value.as_str(), value.as_datetime()) {
            (Some(s), _) if name == ID => {
                id = s.to_string();
                continue;
            }
            (Some(s), _) => Value::from(s),
            (_, Some(t)) => Value::from(format_date(t)),
            _ => continue,
        };
        match fields.get_mut(name) {
            None => _ = fields.insert(name.to_string(), v),
            Some(Value::Array(l)) => l.push(v),
            Some(first) => *first = Value::Array(vec![first.take(), v]),
        }
    }
    Hit { id, score, fields }
}
