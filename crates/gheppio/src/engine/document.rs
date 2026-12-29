//! Documents as users send them.

use rondine::{Error, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tantivy::time::format_description::well_known::Rfc3339;
use tantivy::time::OffsetDateTime;
use tantivy::{DateTime, TantivyDocument};

use super::schema::{Compiled, FieldType, IndexSchema};

/// Most text one document may hold (to measure). Larger ones are split into passages.
pub const MAX_TEXT_BYTES: usize = 1_000_000;
const MAX_ID_BYTES: usize = 512;
/// Tantivy ignores longer terms, which would make a filter miss them silently.
const MAX_KEYWORD_BYTES: usize = 1_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Document {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Higher is newer. An older version never replaces a newer one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}

pub fn parse_date(s: &str) -> Option<DateTime> {
    OffsetDateTime::parse(s, &Rfc3339).ok().map(DateTime::from_utc)
}

pub fn format_date(d: DateTime) -> String {
    d.into_utc().format(&Rfc3339).unwrap_or_default()
}

impl Document {
    /// Checks the document against the schema, so that indexing it later can't fail.
    /// `LimitExceeded` if it is too large, otherwise `Invalid`.
    pub fn check(&self, schema: &IndexSchema) -> Result<()> {
        let bad = |m: String| Err(Error::invalid(format!("document `{}`: {m}", self.id)));
        for (name, id) in [("id", Some(&self.id)), ("parent", self.parent.as_ref())] {
            if id.is_some_and(|i| i.is_empty() || i.len() > MAX_ID_BYTES) {
                return bad(format!("{name} must have 1 to {MAX_ID_BYTES} bytes"));
            }
        }
        let mut size = 0;
        for (name, v) in &self.fields {
            let Some(t) = schema.fields.get(name) else { return bad(format!("unknown field `{name}`")) };
            match (t, v) {
                (_, Value::Null) => {}
                (FieldType::Text { .. }, Value::String(s)) => size += s.len(),
                (FieldType::Text { .. }, _) => return bad(format!("`{name}` must be a string")),
                (FieldType::Keyword { .. }, v) => {
                    let Some(k) = keywords(v) else {
                        return bad(format!("`{name}` must be a string or a list of strings"));
                    };
                    if k.iter().any(|s| s.len() > MAX_KEYWORD_BYTES) {
                        return bad(format!("`{name}` is longer than {MAX_KEYWORD_BYTES} bytes"));
                    }
                    size += k.iter().map(|s| s.len()).sum::<usize>();
                }
                (FieldType::Date { .. }, v) => {
                    if v.as_str().and_then(parse_date).is_none() {
                        return bad(format!("`{name}` must be a date like 2026-12-28T10:00:00Z"));
                    }
                }
            }
        }
        if size > MAX_TEXT_BYTES {
            return Err(Error::limit_exceeded(format!(
                "document `{}` has {size} bytes of text, the limit is {MAX_TEXT_BYTES}; split it into passages that share a `parent`",
                self.id
            )));
        }
        Ok(())
    }

    /// The texts of these fields, one per line.
    pub fn text(&self, fields: &[String]) -> String {
        fields.iter().filter_map(|f| self.fields.get(f)?.as_str()).collect::<Vec<_>>().join("\n")
    }

    pub(super) fn to_tantivy(&self, c: &Compiled) -> Result<TantivyDocument> {
        let mut d = TantivyDocument::default();
        d.add_text(c.id, &self.id);
        if let Some(p) = &self.parent {
            d.add_text(c.parent, p);
        }
        if let Some(v) = self.version {
            d.add_u64(c.version, v);
        }
        for (name, v) in &self.fields {
            let wrong = || Error::internal(format!("document `{}`: field `{name}` doesn't fit the schema", self.id));
            let (field, t) = c.fields.get(name).ok_or_else(wrong)?;
            match (t, v) {
                (_, Value::Null) => {}
                (FieldType::Text { .. }, Value::String(s)) => d.add_text(*field, s),
                (FieldType::Keyword { .. }, v) => keywords(v).ok_or_else(wrong)?.iter().for_each(|s| d.add_text(*field, s)),
                (FieldType::Date { .. }, v) => d.add_date(*field, v.as_str().and_then(parse_date).ok_or_else(wrong)?),
                _ => return Err(wrong()),
            }
        }
        Ok(d)
    }
}

fn keywords(v: &Value) -> Option<Vec<&str>> {
    match v {
        Value::String(s) => Some(vec![s]),
        Value::Array(l) => l.iter().map(Value::as_str).collect(),
        _ => None,
    }
}
