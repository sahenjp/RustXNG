// SPDX-License-Identifier: AGPL-3.0-or-later
//! Exact token counting and bounded payload checks shared by HTTP and MCP.

use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

pub const MAX_PAYLOAD_TOKENS: usize = 64_000;

/// A bundled BPE encoding used for exact payload budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum Tokenizer {
    #[serde(rename = "cl100k_base")]
    Cl100kBase,
    #[serde(rename = "o200k_base")]
    O200kBase,
}

/// Backwards-compatible name used by the MCP surface.
pub use Tokenizer as PayloadTokenizer;

impl Tokenizer {
    fn name(self) -> &'static str {
        match self {
            Self::Cl100kBase => "cl100k_base",
            Self::O200kBase => "o200k_base",
        }
    }

    pub(crate) fn encoding(self) -> &'static tiktoken::CoreBpe {
        // get_encoding uses bundled ranks and caches the tokenizer. Treat web
        // text that resembles special tokens as ordinary text, never controls.
        tiktoken::get_encoding(self.name()).expect("supported bundled encoding")
    }

    pub fn count(self, text: &str) -> usize {
        self.encoding().count(text)
    }
}

/// Counts `text` exactly with the selected tokenizer.
pub fn count_tokens(text: &str, tokenizer: Tokenizer) -> usize {
    tokenizer.count(text)
}

/// Truncates at a token boundary, preferring paragraph, line, then sentence ends.
///
/// Returns the text, its exact token count, and whether input was omitted. The
/// byte cut never splits a UTF-8 character even when a BPE token does.
pub fn truncate_to_tokens(
    text: &str,
    max_tokens: usize,
    tokenizer: Tokenizer,
) -> (String, usize, bool) {
    let encoding = tokenizer.encoding();
    let tokens = encoding.encode(text);
    if tokens.len() <= max_tokens {
        return (text.to_string(), tokens.len(), false);
    }
    if max_tokens == 0 {
        return (String::new(), 0, !text.is_empty());
    }
    let bytes = encoding.decode(&tokens[..max_tokens]);
    let valid = match std::str::from_utf8(&bytes) {
        Ok(_) => bytes.len(),
        Err(error) => error.valid_up_to(),
    };
    let cut = String::from_utf8_lossy(&bytes[..valid]).into_owned();
    let cut = clean_cut(&cut);
    let count = encoding.count(&cut);
    (cut, count, true)
}

fn clean_cut(text: &str) -> String {
    for delimiter in ["\n\n", "\n"] {
        if let Some(at) = text.rfind(delimiter)
            && at > 0
        {
            return text[..at].trim_end().to_string();
        }
    }
    let sentence = text.char_indices().rev().find_map(|(index, character)| {
        matches!(character, '.' | '!' | '?' | '。' | '！' | '？')
            .then_some(index + character.len_utf8())
    });
    match sentence {
        Some(end) if end > 0 => text[..end].trim_end().to_string(),
        _ => text.trim_end().to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TokenBudgetInfo {
    pub tokenizer: Tokenizer,
    pub max_tokens: usize,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct TokenBudget(Option<TokenBudgetInfo>);

impl TokenBudget {
    pub fn parse(name: &str, max_tokens: usize) -> Result<Self, String> {
        let name = name.trim();
        if name.is_empty() && max_tokens == 0 {
            return Ok(Self::default());
        }
        let tokenizer = match name {
            "cl100k_base" => Tokenizer::Cl100kBase,
            "o200k_base" => Tokenizer::O200kBase,
            "" => return Err("max_payload_tokens requires an explicit tokenizer".into()),
            _ => return Err("tokenizer must be cl100k_base or o200k_base".into()),
        };
        if !(1..=MAX_PAYLOAD_TOKENS).contains(&max_tokens) {
            return Err(format!(
                "max_payload_tokens must be between 1 and {MAX_PAYLOAD_TOKENS} when tokenizer is selected"
            ));
        }
        Ok(Self(Some(TokenBudgetInfo {
            tokenizer,
            max_tokens,
        })))
    }

    pub fn info(self) -> Option<TokenBudgetInfo> {
        self.0
    }

    pub fn fits<T: Serialize>(
        self,
        value: &T,
        max_chars: usize,
        max_bytes: usize,
    ) -> Result<bool, String> {
        // rmcp builds structuredContent via serde_json::Value. Use the same
        // representation/key order for token counting, including budget metadata.
        let json = if self.0.is_some() {
            serde_json::to_string(&serde_json::to_value(value).map_err(|e| e.to_string())?)
        } else {
            serde_json::to_string(value)
        }
        .map_err(|e| e.to_string())?;
        if json.len() > max_bytes || json.chars().count() > max_chars {
            return Ok(false);
        }
        Ok(self
            .0
            .is_none_or(|budget| budget.tokenizer.count(&json) <= budget.max_tokens))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_require_an_explicit_encoding_and_positive_bound() {
        assert!(TokenBudget::parse("", 0).unwrap().info().is_none());
        assert!(TokenBudget::parse("", 10).is_err());
        assert!(TokenBudget::parse("guess-from-model", 10).is_err());
        assert!(TokenBudget::parse("o200k_base", 0).is_err());
        assert!(TokenBudget::parse("cl100k_base", MAX_PAYLOAD_TOKENS + 1).is_err());
    }

    #[test]
    fn known_counts_and_special_looking_text_are_ordinary() {
        assert_eq!(Tokenizer::Cl100kBase.count("hello world"), 2);
        assert_eq!(Tokenizer::O200kBase.count("hello world"), 2);
        let text = "日本語<|endoftext|>😀";
        for name in ["cl100k_base", "o200k_base"] {
            let encoding = tiktoken::get_encoding(name).unwrap();
            assert_eq!(encoding.count(text), encoding.encode(text).len());
            assert!(encoding.count(text) > encoding.count_with_special_tokens(text));
        }
    }

    #[test]
    fn token_truncation_respects_utf8_and_prefers_clean_boundaries() {
        let text = "One complete sentence. Another sentence follows.\n\nSecond paragraph.";
        let (cut, count, truncated) = truncate_to_tokens(text, 8, Tokenizer::Cl100kBase);
        assert!(truncated);
        assert_eq!(count, count_tokens(&cut, Tokenizer::Cl100kBase));
        assert!(cut.ends_with('.'));
        assert!(!cut.contains("Second paragraph"));

        let unicode = "日本語の文章をここで切ります。次の文です。";
        let (cut, count, truncated) = truncate_to_tokens(unicode, 5, Tokenizer::O200kBase);
        assert!(truncated);
        assert_eq!(count, count_tokens(&cut, Tokenizer::O200kBase));
        assert!(cut.len() <= unicode.len());
    }

    #[test]
    fn count_matches_the_structured_value_including_json_escapes() {
        #[derive(Serialize)]
        struct Reordered<'a> {
            z: &'a str,
            a: &'a str,
        }
        let value = Reordered {
            z: "日本語\n\"😀",
            a: "source",
        };
        let json = serde_json::to_value(&value).unwrap().to_string();
        let count = Tokenizer::Cl100kBase.count(&json);
        assert!(
            TokenBudget::parse("cl100k_base", count)
                .unwrap()
                .fits(&value, 1000, 1000)
                .unwrap()
        );
        assert!(
            !TokenBudget::parse("cl100k_base", count - 1)
                .unwrap()
                .fits(&value, 1000, 1000)
                .unwrap()
        );
    }
}
