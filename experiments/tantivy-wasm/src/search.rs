//! "Run, fetch what's missing, run again" over several segments, with word statistics from all.

use std::collections::HashMap;

use tantivy::collector::TopDocs;
use tantivy::directory::Directory;
use tantivy::query::{Bm25StatisticsProvider, BooleanQuery, FuzzyTermQuery, Occur, Query, QueryParser, TermQuery};
use tantivy::schema::{Field, IndexRecordOption, Value};
use tantivy::{DocAddress, Index, ReloadPolicy, Searcher, TantivyDocument, TantivyError, Term};

use crate::pack::PackDirectory;
use crate::Res;

pub type Hit = (f32, String);

pub fn open(dir: &(impl Directory + Clone)) -> Res<Searcher> {
    let index = Index::open(dir.clone())?;
    Ok(index.reader_builder().reload_policy(ReloadPolicy::Manual).doc_store_cache_num_blocks(4).try_into()?.searcher())
}

/// `prefix*` alone, or the query parser's syntax; `@owner` at the end adds the fixed filter.
pub fn parse(index: &Index, q: &str) -> Res<Box<dyn Query>> {
    let s = index.schema();
    let (title, body, owner) = (s.get_field("title")?, s.get_field("body")?, s.get_field("owner")?);
    let (q, who) = q.split_once('@').map_or((q, None), |(a, b)| (a.trim(), Some(b)));
    let query: Box<dyn Query> = match q.strip_suffix('*') {
        Some(p) => Box::new(FuzzyTermQuery::new_prefix(Term::from_field_text(body, p), 0, true)),
        None => {
            let mut p = QueryParser::for_index(index, vec![title, body]);
            p.set_field_boost(title, 2.0);
            p.parse_query(q)?
        }
    };
    let Some(who) = who else { return Ok(query) };
    let filter = TermQuery::new(Term::from_field_text(owner, who), IndexRecordOption::Basic);
    Ok(Box::new(BooleanQuery::new(vec![
        (Occur::Must, query),
        (Occur::Must, Box::new(tantivy::query::ConstScoreQuery::new(Box::new(filter), 0.0))),
    ])))
}

#[derive(Default)]
struct Stats { docs: u64, tokens: HashMap<Field, u64>, freqs: HashMap<Term, u64> }
impl Bm25StatisticsProvider for Stats {
    fn total_num_tokens(&self, f: Field) -> Res<u64> { Ok(self.tokens.get(&f).copied().unwrap_or(0)) }
    fn total_num_docs(&self) -> Res<u64> { Ok(self.docs) }
    fn doc_freq(&self, t: &Term) -> Res<u64> { Ok(self.freqs.get(t).copied().unwrap_or(0)) }
}

struct Segment { dir: PackDirectory, searcher: Option<Searcher>, hits: Option<Vec<(f32, DocAddress)>>, counted: bool }

pub struct Search { query: String, k: usize, segments: Vec<Segment>, stats: Stats, top: Option<Vec<(f32, usize, DocAddress)>> }

/// `Ok(None)` if a block was missing.
fn wait<T>(dir: &PackDirectory, missing: &mut bool, r: Res<T>) -> Res<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) => {
            if dir.has_missing() { *missing = true; Ok(None) } else { Err(e) }
        }
    }
}

fn prefetch(s: &Searcher, t: &Term, positions: bool) -> Res<()> {
    let option = if positions { IndexRecordOption::WithFreqsAndPositions } else { IndexRecordOption::WithFreqs };
    for r in s.segment_readers() {
        let norms = r.get_fieldnorms_reader(t.field()).map(|_| ());
        let index = r.inverted_index(t.field())?;
        if let Some(info) = index.get_term_info(t)? { index.read_postings_from_terminfo(&info, option)?; }
        norms?;
    }
    Ok(())
}

impl Search {
    pub fn new(query: &str, k: usize, dirs: Vec<PackDirectory>) -> Self {
        let segments = dirs.into_iter().map(|dir| Segment { dir, searcher: None, hits: None, counted: false }).collect();
        Search { query: query.into(), k, segments, stats: Stats::default(), top: None }
    }

    /// Runs as far as the blocks in memory allow. `None`: fetch what `take_missing` says, call again.
    pub fn run(&mut self) -> Res<Option<Vec<Hit>>> {
        let mut missing = false;
        for s in &mut self.segments {
            if s.searcher.is_none() { s.searcher = wait(&s.dir, &mut missing, open(&s.dir))?; }
            let Some(searcher) = &s.searcher else { continue };
            if s.counted { continue; }
            // each segment is counted once, when all its numbers are available
            let query = parse(searcher.index(), &self.query)?;
            let mut terms = vec![];
            let mut positions = false;
            query.query_terms(&mut |t, p| { terms.push(t.clone()); positions |= p; });
            terms.sort();
            terms.dedup();
            let mut found = vec![];
            for t in &terms {
                // no early exit: note the missing blocks of every term in one round
                if let Some(n) = wait(&s.dir, &mut missing, searcher.doc_freq(t))? { found.push((t.clone(), n)); }
            }
            let mut tokens = HashMap::new();
            for t in &terms {
                if let Some(n) = wait(&s.dir, &mut missing, searcher.total_num_tokens(t.field()))? { tokens.insert(t.field(), n); }
            }
            // ask for every term's matches now; left to itself, a run stops at the first missing one
            let mut fetched = true;
            for t in &terms { fetched &= wait(&s.dir, &mut missing, prefetch(searcher, t, positions))?.is_some(); }
            if !fetched || found.len() < terms.len() || terms.iter().any(|t| !tokens.contains_key(&t.field())) { continue; }
            for (t, n) in found { *self.stats.freqs.entry(t).or_default() += n; }
            for (f, n) in tokens { *self.stats.tokens.entry(f).or_default() += n; }
            self.stats.docs += searcher.num_docs();
            s.counted = true;
        }
        if missing { return Ok(None); }

        for s in &mut self.segments {
            if s.hits.is_some() { continue; }
            let searcher = s.searcher.as_ref().unwrap();
            let query = parse(searcher.index(), &self.query)?;
            let r = searcher.search_with_statistics_provider(&*query, &TopDocs::with_limit(self.k).order_by_score(), &self.stats);
            s.hits = wait(&s.dir, &mut missing, r)?;
        }
        if missing { return Ok(None); }

        if self.top.is_none() {
            let mut all: Vec<_> = self.segments.iter().enumerate()
                .flat_map(|(i, s)| s.hits.as_ref().unwrap().iter().map(move |(score, a)| (*score, i, *a))).collect();
            all.sort_by(|a, b| b.0.total_cmp(&a.0));
            all.truncate(self.k);
            self.top = Some(all);
        }
        let mut out = vec![];
        for (score, i, a) in self.top.as_ref().unwrap() {
            let s = &self.segments[*i];
            if let Some(id) = wait(&s.dir, &mut missing, doc_id(s.searcher.as_ref().unwrap(), *a))? { out.push((*score, id)); }
        }
        if missing { return Ok(None); }
        out.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        Ok(Some(out))
    }

    /// (segment, range) pairs to fetch.
    pub fn take_missing(&self) -> Vec<(usize, std::ops::Range<usize>)> {
        self.segments.iter().enumerate().flat_map(|(i, s)| s.dir.take_missing().into_iter().map(move |r| (i, r))).collect()
    }
    pub fn supply(&self, segment: usize, start: usize, bytes: &[u8]) { self.segments[segment].dir.supply(start, bytes) }
}

pub fn doc_id(s: &Searcher, a: DocAddress) -> Res<String> {
    let d: TantivyDocument = s.doc(a)?;
    let f = s.schema().get_field("id")?;
    d.get_first(f).and_then(|v| v.as_str()).map(str::to_owned).ok_or_else(|| TantivyError::InternalError("no id".into()))
}

/// Ordinary Tantivy, for comparison.
pub fn plain(s: &Searcher, q: &str, k: usize) -> Res<Vec<Hit>> {
    let query = parse(s.index(), q)?;
    let mut out = s.search(&*query, &TopDocs::with_limit(k).order_by_score())?
        .into_iter().map(|(score, a)| Ok((score, doc_id(s, a)?))).collect::<Res<Vec<_>>>()?;
    out.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    Ok(out)
}
