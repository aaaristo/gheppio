//! The schema of an index, as users write it and as Tantivy needs it.

use std::collections::BTreeMap;

use rondine::{Error, Result};
use serde::{Deserialize, Serialize};
use tantivy::schema::{
    DateOptions, FAST, Field, IndexRecordOption, Schema, TextFieldIndexing, TextOptions, STORED, STRING,
};
use tantivy::tokenizer::TokenizerManager;

use super::text;

pub const ID: &str = "id";
pub const PARENT: &str = "parent";
pub const VERSION: &str = "version";
const RESERVED: [&str; 4] = [ID, PARENT, VERSION, "score"];
const MAX_FIELDS: usize = 50;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexSchema {
    pub fields: BTreeMap<String, FieldType>,
    /// Version of the text rules, set when the index is created.
    #[serde(default = "current_rules")]
    pub text_rules: u32,
    /// Set if documents can be found by meaning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meaning: Option<Meaning>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Meaning {
    /// Text fields whose texts the model reads, in this order.
    pub fields: Vec<String>,
    /// Vectors of different models can't be compared, so an index keeps its model.
    pub model: String,
}

fn current_rules() -> u32 {
    text::TEXT_RULES
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum FieldType {
    /// Searched word by word.
    Text {
        #[serde(default = "one")]
        boost: f32,
        #[serde(default)]
        stored: bool,
        /// Also match other endings of a word in this language, such as `hunt` and `hunting`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        language: Option<String>,
    },
    /// Matched as a whole, for filters.
    Keyword {
        #[serde(default)]
        stored: bool,
    },
    /// A point in time in RFC 3339 format, such as `2026-12-28T10:00:00Z`.
    Date {
        #[serde(default)]
        stored: bool,
    },
}

fn one() -> f32 {
    1.0
}

/// A schema ready to use.
pub struct Compiled {
    pub tantivy: Schema,
    pub tokenizers: TokenizerManager,
    pub id: Field,
    pub parent: Field,
    pub version: Field,
    pub fields: BTreeMap<String, (Field, FieldType)>,
}

impl IndexSchema {
    pub fn check(&self) -> Result<()> {
        let bad = |m: String| Err(Error::invalid(m));
        if self.fields.is_empty() || self.fields.len() > MAX_FIELDS {
            return bad(format!("an index needs 1 to {MAX_FIELDS} fields"));
        }
        if self.text_rules != text::TEXT_RULES {
            return bad(format!("text_rules must be {}", text::TEXT_RULES));
        }
        if let Some(m) = &self.meaning {
            if m.fields.is_empty() {
                return bad("`meaning` needs at least one field".into());
            }
            for (i, name) in m.fields.iter().enumerate() {
                if !matches!(self.fields.get(name), Some(FieldType::Text { .. })) {
                    return bad(format!("`meaning`: `{name}` is not a text field of this index"));
                }
                if m.fields[..i].contains(name) {
                    return bad(format!("`meaning` has the field `{name}` twice"));
                }
            }
        }
        for (name, t) in &self.fields {
            let ok = |c: char| c.is_ascii_alphanumeric() || c == '_';
            if RESERVED.contains(&name.as_str()) {
                return bad(format!("the field name `{name}` is reserved"));
            }
            if name.is_empty() || name.len() > 64 || !name.chars().all(ok) || !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
                return bad(format!("field name `{name}`: use up to 64 letters, digits and _, starting with a letter"));
            }
            if let FieldType::Text { boost, language, .. } = t {
                if !(boost.is_finite() && *boost > 0.0 && *boost <= 100.0) {
                    return bad(format!("field `{name}`: boost must be above 0 and at most 100"));
                }
                if let Some(l) = language.as_deref().filter(|l| text::language(l).is_none()) {
                    return bad(format!("field `{name}`: unknown language `{l}`"));
                }
            }
        }
        Ok(())
    }

    pub fn compile(&self) -> Result<Compiled> {
        if self.text_rules != text::TEXT_RULES {
            return Err(Error::internal(format!("text rules {} are not supported", self.text_rules)));
        }
        let mut b = Schema::builder();
        let tokenizers = TokenizerManager::default();
        let id = b.add_text_field(ID, STRING | STORED);
        let parent = b.add_text_field(PARENT, STRING | STORED);
        // a column of its own, which searches never read
        let version = b.add_u64_field(VERSION, FAST);
        let mut fields = BTreeMap::new();
        for (name, t) in &self.fields {
            let field = match t {
                FieldType::Text { stored, language, .. } => {
                    let l = language.as_deref().and_then(text::language);
                    let tokenizer = format!("words_{}", language.as_deref().unwrap_or("any"));
                    tokenizers.register(&tokenizer, text::analyzer(l));
                    let o = TextOptions::default().set_indexing_options(
                        TextFieldIndexing::default()
                            .set_tokenizer(&tokenizer)
                            .set_index_option(IndexRecordOption::WithFreqsAndPositions),
                    );
                    b.add_text_field(name, if *stored { o.set_stored() } else { o })
                }
                FieldType::Keyword { stored } => {
                    b.add_text_field(name, if *stored { STRING | STORED } else { STRING })
                }
                FieldType::Date { stored } => {
                    let o = DateOptions::default().set_indexed();
                    b.add_date_field(name, if *stored { o.set_stored() } else { o })
                }
            };
            fields.insert(name.clone(), (field, t.clone()));
        }
        Ok(Compiled { tantivy: b.build(), tokenizers, id, parent, version, fields })
    }
}
