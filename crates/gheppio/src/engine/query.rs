//! The query language: words, `"phrases"`, `prefix*`, `-excluded` and `field:word`.
//!
//! Any text is a valid query. A document matches if it contains at least one of the words that
//! aren't excluded; the more and the rarer the words it contains, the higher it ranks.

use std::collections::{BTreeMap, BTreeSet};

use rondine::{Error, Result};
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, ConstScoreQuery, EmptyQuery, EnableScoring, Explanation, Occur, PhraseQuery, Query, Scorer,
    TermQuery, TermSetQuery, Weight,
};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, DocSet, Score, SegmentReader, Term};

use super::document::parse_date;
use super::schema::{Compiled, FieldType, ID, PARENT};
use super::text;

/// Most words in one query, and most different words one `prefix*` may stand for (to measure).
pub const MAX_WORDS: usize = 20;
pub const MAX_PREFIX_WORDS: usize = 1_000;

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Words,
    Phrase,
    Prefix,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Clause {
    pub excluded: bool,
    pub field: Option<String>,
    pub kind: Kind,
    pub text: String,
}

/// Splits a query into clauses. `is_field` tells which `name:` prefixes are fields; others are text.
pub fn parse(query: &str, is_field: impl Fn(&str) -> bool) -> Vec<Clause> {
    let mut out = vec![];
    let mut rest = query.trim_start();
    while !rest.is_empty() {
        let mut excluded = false;
        if let Some(r) = rest.strip_prefix('-').filter(|r| r.starts_with(|c: char| !c.is_whitespace())) {
            (excluded, rest) = (true, r);
        }
        let mut field = None;
        if let Some((name, r)) = rest.split_once(':') {
            if is_field(name) && r.starts_with(|c: char| !c.is_whitespace()) {
                (field, rest) = (Some(name.to_string()), r);
            }
        }
        let (kind, text);
        if let Some(r) = rest.strip_prefix('"') {
            let (t, r) = r.split_once('"').unwrap_or((r, ""));
            (kind, text, rest) = (Kind::Phrase, t, r);
        } else {
            let end = rest.find(|c: char| c.is_whitespace() || c == '"').unwrap_or(rest.len());
            let word;
            (word, rest) = rest.split_at(end);
            (kind, text) = match word.strip_suffix('*') {
                Some(p) if !p.is_empty() => (Kind::Prefix, p),
                _ => (Kind::Words, word),
            };
        }
        if !text.trim().is_empty() {
            out.push(Clause { excluded, field, kind, text: text.to_string() });
        }
        rest = rest.trim_start();
    }
    out
}

/// One `prefix*` in one field.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Prefix {
    pub field: Field,
    pub start: String,
}

enum Part {
    Term(Term),
    Phrase(Vec<(usize, Term)>),
    Prefix(Prefix),
}

/// A query checked against a schema.
pub struct Plan {
    /// Per clause, the fields it looks in with their boosts.
    clauses: Vec<(bool, Vec<(Part, f32)>)>,
    filters: Vec<Term>,
    /// What the text model should read of the query.
    pub meaning: String,
}

type Clauses = Vec<(Occur, Box<dyn Query>)>;

/// The words each prefix stands for, in all segments.
pub type Expansions = BTreeMap<Prefix, BTreeSet<String>>;

impl Plan {
    /// With `only_restrict`, documents don't need to have the words, only to lack the excluded ones.
    pub fn new(c: &Compiled, query: &str, filter: &BTreeMap<String, String>, only_restrict: bool) -> Result<Plan> {
        let known = |n: &str| n == ID || n == PARENT || c.fields.contains_key(n);
        let mut clauses = vec![];
        let mut words = 0;
        let mut meaning: Vec<String> = vec![];
        for clause in parse(query, known) {
            let is_text = |n: &String| matches!(c.fields.get(n), Some((_, FieldType::Text { .. })));
            if !clause.excluded && clause.field.as_ref().is_none_or(is_text) {
                meaning.push(clause.text.clone());
            }
            if only_restrict && !clause.excluded {
                continue;
            }
            let mut parts = vec![];
            let mut most = 0;
            match &clause.field {
                Some(name) => match c.fields.get(name) {
                    // a boost ranks fields against each other; one named field needs none
                    Some((f, FieldType::Text { language, .. })) => {
                        most = text_part(&clause, *f, language.as_deref(), 1.0, &mut parts);
                    }
                    _ => {
                        most = 1;
                        parts.push(match clause.kind {
                            Kind::Prefix if !matches!(c.fields.get(name), Some((_, FieldType::Date { .. }))) => {
                                (Part::Prefix(Prefix { field: exact_field(c, name)?, start: clause.text.clone() }), 1.0)
                            }
                            _ => (Part::Term(exact(c, name, &clause.text)?), 1.0),
                        });
                    }
                },
                None => {
                    for (f, t) in c.fields.values() {
                        let FieldType::Text { boost, language, .. } = t else { continue };
                        most = most.max(text_part(&clause, *f, language.as_deref(), *boost, &mut parts));
                    }
                }
            }
            words += most;
            if words > MAX_WORDS {
                return Err(Error::limit_exceeded(format!("a search by words can have at most {MAX_WORDS} of them")));
            }
            clauses.push((clause.excluded, parts));
        }
        let filters = filter.iter().map(|(name, v)| exact(c, name, v)).collect::<Result<_>>()?;
        Ok(Plan { clauses, filters, meaning: meaning.join(" ") })
    }

    /// Whether it lets every document through.
    pub fn matches_all(&self) -> bool {
        self.clauses.is_empty() && self.filters.is_empty()
    }

    pub fn prefixes(&self) -> Vec<Prefix> {
        let parts = self.clauses.iter().flat_map(|(_, p)| p);
        parts.filter_map(|(p, _)| if let Part::Prefix(p) = p { Some(p.clone()) } else { None }).collect()
    }

    pub fn query(&self, expansions: &Expansions) -> Box<dyn Query> {
        let (mut wanted, mut must): (Clauses, Clauses) = (vec![], vec![]);
        let mut any_wanted = false;
        for (excluded, parts) in &self.clauses {
            any_wanted |= !excluded;
            for (part, boost) in parts {
                let q: Box<dyn Query> = match part {
                    Part::Term(t) => Box::new(TermQuery::new(t.clone(), IndexRecordOption::WithFreqs)),
                    Part::Phrase(l) => Box::new(PhraseQuery::new_with_offset(l.clone())),
                    Part::Prefix(p) => match expansions.get(p).filter(|w| !w.is_empty()) {
                        Some(w) => Box::new(TermSetQuery::new(w.iter().map(|w| Term::from_field_text(p.field, w)))),
                        None => Box::new(EmptyQuery),
                    },
                };
                match excluded {
                    true => must.push((Occur::MustNot, Box::new(Excluded(q)))),
                    false if *boost == 1.0 => wanted.push((Occur::Should, q)),
                    false => wanted.push((Occur::Should, Box::new(BoostQuery::new(q, *boost)))),
                }
            }
        }
        // words that contain nothing to search for, such as `!`, match nothing
        must.push((Occur::Must, if any_wanted { Box::new(BooleanQuery::new(wanted)) } else { Box::new(AllQuery) }));
        for t in &self.filters {
            let q = TermQuery::new(t.clone(), IndexRecordOption::Basic);
            must.push((Occur::Must, Box::new(ConstScoreQuery::new(Box::new(q), 0.0))));
        }
        Box::new(BooleanQuery::new(must))
    }
}

/// An excluded clause, sought with Tantivy's default method. The faster one of phrases fails a debug
/// assertion here: https://github.com/quickwit-oss/tantivy/issues/3247
struct Excluded<T>(T);

impl Clone for Excluded<Box<dyn Query>> {
    fn clone(&self) -> Self {
        Excluded(self.0.box_clone())
    }
}

impl std::fmt::Debug for Excluded<Box<dyn Query>> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Excluded({:?})", self.0)
    }
}

impl Query for Excluded<Box<dyn Query>> {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(Box::new(Excluded(self.0.weight(scoring)?)))
    }
    fn query_terms<'a>(&'a self, visitor: &mut dyn FnMut(&'a Term, bool)) {
        self.0.query_terms(visitor)
    }
}

impl Weight for Excluded<Box<dyn Weight>> {
    fn scorer(&self, reader: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
        Ok(Box::new(Excluded(self.0.scorer(reader, boost)?)))
    }
    fn explain(&self, reader: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
        self.0.explain(reader, doc)
    }
}

/// `seek_danger` is left at its default on purpose.
impl DocSet for Excluded<Box<dyn Scorer>> {
    fn advance(&mut self) -> DocId {
        self.0.advance()
    }
    fn seek(&mut self, target: DocId) -> DocId {
        self.0.seek(target)
    }
    fn doc(&self) -> DocId {
        self.0.doc()
    }
    fn size_hint(&self) -> u32 {
        self.0.size_hint()
    }
}

impl Scorer for Excluded<Box<dyn Scorer>> {
    fn score(&mut self) -> Score {
        self.0.score()
    }
}

/// Adds the part of a clause for one text field; returns its number of words.
fn text_part(clause: &Clause, field: Field, language: Option<&str>, boost: f32, parts: &mut Vec<(Part, f32)>) -> usize {
    if clause.kind == Kind::Prefix {
        // the start of a word has no ending to remove, so it isn't stemmed
        let mut words = text::words(&mut text::analyzer(None), &clause.text);
        let Some((_, start)) = words.pop() else { return 0 };
        parts.push((Part::Prefix(Prefix { field, start }), boost));
        return 1;
    }
    let words = text::words(&mut text::analyzer(language.and_then(text::language)), &clause.text);
    let n = words.len();
    let mut terms: Vec<_> = words.into_iter().map(|(at, w)| (at, Term::from_field_text(field, &w))).collect();
    match n {
        0 => {}
        1 => parts.push((Part::Term(terms.remove(0).1), boost)),
        _ => parts.push((Part::Phrase(terms), boost)), // also one "word" that is several, like `well-known`
    }
    n
}

fn exact_field(c: &Compiled, name: &str) -> Result<Field> {
    match name {
        ID => Ok(c.id),
        PARENT => Ok(c.parent),
        _ => c.fields.get(name).map(|(f, _)| *f).ok_or_else(|| Error::invalid(format!("unknown field `{name}`"))),
    }
}

/// A term that must match a whole value.
fn exact(c: &Compiled, name: &str, value: &str) -> Result<Term> {
    let field = exact_field(c, name)?;
    match c.fields.get(name) {
        Some((_, FieldType::Text { .. })) => {
            Err(Error::invalid(format!("`{name}` is a text field; filters need a keyword or date field")))
        }
        Some((_, FieldType::Date { .. })) => {
            let d = parse_date(value).ok_or_else(|| Error::invalid(format!("`{name}` needs a date like 2026-12-28T10:00:00Z")))?;
            Ok(Term::from_field_date_for_search(field, d))
        }
        _ => Ok(Term::from_field_text(field, value)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn show(q: &str) -> Vec<String> {
        parse(q, |n| n == "title")
            .into_iter()
            .map(|c| format!("{}{}{:?}({})", if c.excluded { "-" } else { "" }, c.field.map_or(String::new(), |f| f + ":"), c.kind, c.text))
            .collect()
    }

    #[test]
    fn query_language() {
        assert_eq!(show(r#"hover "while hunting" kest* -mouse"#), ["Words(hover)", "Phrase(while hunting)", "Prefix(kest)", "-Words(mouse)"]);
        assert_eq!(show(r#"title:kestrel -title:"a b" title:ke*"#), ["title:Words(kestrel)", "-title:Phrase(a b)", "title:Prefix(ke)"]);
        // anything else is text
        assert_eq!(show("http://x.y other:z"), ["Words(http://x.y)", "Words(other:z)"]);
        assert_eq!(show(r#"  a - b * "" "open quote"#), ["Words(a)", "Words(-)", "Words(b)", "Words(*)", "Phrase(open quote)"]);
        assert_eq!(show(r#"a"b c"d title:"#), ["Words(a)", "Phrase(b c)", "Words(d)", "Words(title:)"]);
        assert!(show(" \n ").is_empty());
    }
}
