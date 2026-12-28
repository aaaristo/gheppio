//! Text rules (DESIGN.md, section 8). Changing what they produce makes existing indexes wrong:
//! add a new version instead.

use tantivy::tokenizer::{
    AsciiFoldingFilter, Language, LowerCaser, RemoveLongFilter, Stemmer, TextAnalyzer, Token, TokenStream, Tokenizer,
};
use unicode_segmentation::UnicodeSegmentation;

pub const TEXT_RULES: u32 = 1;

/// Longer words are left out: they are encoded data, not something people search for.
const MAX_WORD_BYTES: usize = 200;

/// Words at Unicode word boundaries.
#[derive(Clone, Default)]
struct Words;

struct WordStream<'a> {
    words: unicode_segmentation::UnicodeWordIndices<'a>,
    token: Token,
}

impl Tokenizer for Words {
    type TokenStream<'a> = WordStream<'a>;
    fn token_stream<'a>(&'a mut self, text: &'a str) -> WordStream<'a> {
        WordStream { words: text.unicode_word_indices(), token: Token::default() }
    }
}

impl TokenStream for WordStream<'_> {
    fn advance(&mut self) -> bool {
        let Some((at, word)) = self.words.next() else { return false };
        self.token.position = self.token.position.wrapping_add(1); // starts at usize::MAX
        self.token.offset_from = at;
        self.token.offset_to = at + word.len();
        self.token.text.clear();
        self.token.text.push_str(word);
        true
    }
    fn token(&self) -> &Token {
        &self.token
    }
    fn token_mut(&mut self) -> &mut Token {
        &mut self.token
    }
}

pub fn language(name: &str) -> Option<Language> {
    use Language::*;
    [
        ("arabic", Arabic), ("danish", Danish), ("dutch", Dutch), ("english", English), ("finnish", Finnish),
        ("french", French), ("german", German), ("greek", Greek), ("hungarian", Hungarian), ("italian", Italian),
        ("norwegian", Norwegian), ("portuguese", Portuguese), ("romanian", Romanian), ("russian", Russian),
        ("spanish", Spanish), ("swedish", Swedish), ("tamil", Tamil), ("turkish", Turkish),
    ]
    .into_iter()
    .find_map(|(n, l)| (n == name).then_some(l))
}

pub fn analyzer(language: Option<Language>) -> TextAnalyzer {
    let words = TextAnalyzer::builder(Words).filter(RemoveLongFilter::limit(MAX_WORD_BYTES)).filter(LowerCaser);
    // endings first: the stemmers need the accents
    match language {
        Some(l) => words.filter(Stemmer::new(l)).filter(AsciiFoldingFilter).build(),
        None => words.filter(AsciiFoldingFilter).build(),
    }
}

/// The words of a text with their positions.
pub fn words(analyzer: &mut TextAnalyzer, text: &str) -> Vec<(usize, String)> {
    let mut out = vec![];
    analyzer.token_stream(text).process(&mut |t| out.push((t.position, t.text.clone())));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(l: Option<&str>, s: &str) -> Vec<String> {
        words(&mut analyzer(l.and_then(language)), s).into_iter().map(|w| w.1).collect()
    }

    #[test]
    fn text_rules() {
        assert_eq!(split(None, "They hover—while HUNTING! Perché l'età, 3.5 km"), ["they", "hover", "while", "hunting", "perche", "l'eta", "3.5", "km"]);
        assert_eq!(split(Some("english"), "hunting hunted hunts"), ["hunt", "hunt", "hunt"]);
        assert!(split(None, &"x".repeat(500)).is_empty());
        let at: Vec<_> = words(&mut analyzer(None), "a b c").into_iter().map(|w| w.0).collect();
        assert_eq!(at, [0, 1, 2]);
    }
}
