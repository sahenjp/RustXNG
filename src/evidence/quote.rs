//! Quote span identification and quote-to-source verification.
//!
//! All offsets are char offsets into the original source text (see
//! [`crate::evidence`] for the convention).

use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

use regex::Regex;
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

use crate::evidence::{
    EvidenceParagraph, MAX_DOCUMENT_CHARS, Sentence, SourceDocument, SourceTimestamps, char_prefix,
    content_terms, split_sentences,
};

/// Query chars turned into search terms.
const MAX_QUERY_CHARS: usize = 512;
/// Citations checked per report.
const MAX_CITATIONS: usize = 2_000;
/// Sentence length kept per citation, as each check carries its own copy.
const MAX_CITED_CHARS: usize = 2_000;

/// One located quote: the highest-relevance sentence of a top paragraph,
/// with its exact char span in the original source text.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct LocatedQuote {
    pub quote_id: String,
    pub source_id: String,
    pub source_url: String,
    pub paragraph_id: String,
    pub quote: String,
    pub char_start: usize,
    pub char_end: usize,
    pub score: f64,
    pub matched_terms: Vec<String>,
    pub verified: bool,
    pub timestamps: SourceTimestamps,
}

/// How well a quote matches its source text.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    ExactMatch,
    NormalizedMatch,
    PartialMatch,
    Mismatch,
}

/// Result of [`verify_quote`]. Spans are char offsets into `source_text`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct QuoteVerification {
    pub status: VerificationStatus,
    pub matched_char_start: Option<usize>,
    pub matched_char_end: Option<usize>,
    pub similarity: f64,
}

/// One `[n]` citation found in a synthesized report, checked against sources.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct CitationCheck {
    /// The citation as written, e.g. `[1]`.
    pub citation: String,
    /// The 1-based source index the citation refers to.
    pub source_index: usize,
    /// The sentence containing the citation.
    pub sentence: String,
    /// Whether the cited index exists in the provided sources.
    pub in_range: bool,
    /// Whether the cited source text contains supporting terms of the claim.
    pub supported: bool,
    pub matched_terms: Vec<String>,
}

/// Locates up to `max_quotes` quotes: the best-scoring sentence of each
/// top-relevance paragraph. Scores are the share of distinct query terms
/// (whitespace tokens plus CJK/Hangul bigrams, case-insensitive) contained in
/// the sentence; ties break by paragraph order, then span start.
pub fn locate_quotes(
    query: &str,
    paragraphs: &[EvidenceParagraph],
    timestamps_by_source: &HashMap<String, SourceTimestamps>,
    max_quotes: usize,
) -> Vec<LocatedQuote> {
    let terms = query_terms(query);
    if terms.is_empty() || max_quotes == 0 {
        return Vec::new();
    }
    // Best sentence of each paragraph: (score, paragraph index, sentence, terms).
    let mut candidates = Vec::new();
    for (paragraph_index, paragraph) in paragraphs.iter().enumerate() {
        let mut best: Option<(Sentence<'_>, Vec<&String>)> = None;
        for sentence in split_sentences(&paragraph.text) {
            let lower = sentence.text.to_lowercase();
            let matched: Vec<&String> = terms
                .iter()
                .filter(|term| lower.contains(term.as_str()))
                .collect();
            if matched.len() > best.as_ref().map_or(0, |(_, terms)| terms.len()) {
                best = Some((sentence, matched));
            }
        }
        if let Some((sentence, matched)) = best {
            let score = matched.len() as f64 / terms.len() as f64;
            candidates.push((score, paragraph_index, sentence, matched));
        }
    }
    candidates.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));

    let mut quotes = Vec::new();
    for (score, paragraph_index, sentence, matched) in candidates.into_iter().take(max_quotes) {
        let paragraph = &paragraphs[paragraph_index];
        let verification = verify_quote(sentence.text, &paragraph.text);
        let verified = matches!(
            verification.status,
            VerificationStatus::ExactMatch | VerificationStatus::NormalizedMatch
        );
        quotes.push(LocatedQuote {
            quote_id: format!("{}:q0", paragraph.paragraph_id),
            source_id: paragraph.source_id.clone(),
            source_url: paragraph.source_url.clone(),
            paragraph_id: paragraph.paragraph_id.clone(),
            quote: sentence.text.to_string(),
            char_start: paragraph.char_start + sentence.char_start,
            char_end: paragraph.char_start + sentence.char_end,
            score,
            matched_terms: matched.into_iter().cloned().collect(),
            verified,
            timestamps: timestamps_by_source
                .get(&paragraph.source_id)
                .cloned()
                .unwrap_or_default(),
        });
    }
    quotes
}

/// Verifies a quote against its source text.
///
/// - `ExactMatch` (similarity 1.0): the quote is a literal substring.
/// - `NormalizedMatch` (>= 0.95): matches after lowercasing and dropping
///   whitespace/punctuation; the span is mapped back to the source.
/// - `PartialMatch`: at least half of the quote's tokens occur in the source.
/// - `Mismatch`: anything else, including a quote with no visible text.
pub fn verify_quote(quote: &str, source_text: &str) -> QuoteVerification {
    if quote.chars().all(is_blank) {
        return QuoteVerification {
            status: VerificationStatus::Mismatch,
            matched_char_start: None,
            matched_char_end: None,
            similarity: 0.0,
        };
    }
    if let Some(byte_index) = source_text.find(quote) {
        let start = source_text[..byte_index].chars().count();
        let end = start + quote.chars().count();
        return QuoteVerification {
            status: VerificationStatus::ExactMatch,
            matched_char_start: Some(start),
            matched_char_end: Some(end),
            similarity: 1.0,
        };
    }
    // Normalized match with a mapping from normalized to original char index.
    let (norm_source, map) = normalize_chars(source_text);
    let (norm_quote, _) = normalize_chars(quote);
    if !norm_quote.is_empty() {
        if let Some(byte_index) = norm_source.find(norm_quote.as_str()) {
            let norm_start = norm_source[..byte_index].chars().count();
            let norm_len = norm_quote.chars().count();
            let start = map[norm_start];
            let end = map[norm_start + norm_len - 1] + 1;
            let similarity = 0.95 + 0.04 * (norm_len as f64 / norm_quote.chars().count() as f64);
            return QuoteVerification {
                status: VerificationStatus::NormalizedMatch,
                matched_char_start: Some(start),
                matched_char_end: Some(end),
                similarity,
            };
        }
    }
    // Token overlap fallback.
    let source_tokens = token_set(source_text);
    let quote_tokens = token_set(quote);
    if quote_tokens.is_empty() {
        return QuoteVerification {
            status: VerificationStatus::Mismatch,
            matched_char_start: None,
            matched_char_end: None,
            similarity: 0.0,
        };
    }
    let overlap = quote_tokens.intersection(&source_tokens).count();
    let ratio = overlap as f64 / quote_tokens.len() as f64;
    if ratio >= 0.5 {
        QuoteVerification {
            status: VerificationStatus::PartialMatch,
            matched_char_start: None,
            matched_char_end: None,
            similarity: ratio * 0.9,
        }
    } else {
        QuoteVerification {
            status: VerificationStatus::Mismatch,
            matched_char_start: None,
            matched_char_end: None,
            similarity: ratio * 0.5,
        }
    }
}

/// Whitespace, control and invisible formatting chars, which quote nothing.
fn is_blank(c: char) -> bool {
    c.is_whitespace()
        || c.is_control()
        || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}')
}

/// Checks the `[n]` citations in a synthesized report against `sources`
/// (1-based). A citation is `supported` when the cited document exists and
/// contains at least half of the claim sentence's content terms (or any
/// term for very short claims). Only the first 2,000 citations are checked.
pub fn verify_inline_citations(
    report_text: &str,
    sources: &[SourceDocument],
) -> Vec<CitationCheck> {
    let mut checks = Vec::new();
    let mut lowered: HashMap<usize, String> = HashMap::new();
    for sentence in split_sentences(report_text) {
        let claim = char_prefix(sentence.text, MAX_CITED_CHARS);
        let mut terms: Option<BTreeSet<String>> = None;
        // Repeated citations in one sentence reuse the same source scan.
        let mut matches_by_source: HashMap<usize, Vec<String>> = HashMap::new();
        for capture in citation_regex().captures_iter(sentence.text) {
            if checks.len() >= MAX_CITATIONS {
                return checks;
            }
            let index: usize = capture[1].parse().unwrap_or(0);
            let source = index.checked_sub(1).and_then(|i| sources.get(i));
            let mut matched_terms = Vec::new();
            let mut supported = false;
            if let Some(source) = source {
                let terms = terms.get_or_insert_with(|| content_terms(claim));
                matched_terms = matches_by_source
                    .entry(index)
                    .or_insert_with(|| {
                        let text = lowered.entry(index).or_insert_with(|| {
                            char_prefix(&source.text, MAX_DOCUMENT_CHARS).to_lowercase()
                        });
                        terms
                            .iter()
                            .filter(|term| text.contains(term.as_str()))
                            .cloned()
                            .collect()
                    })
                    .clone();
                let ratio = matched_terms.len() as f64 / terms.len().max(1) as f64;
                supported = !matched_terms.is_empty() && (terms.len() <= 2 || ratio >= 0.5);
            }
            checks.push(CitationCheck {
                citation: capture[0].to_string(),
                source_index: index,
                sentence: claim.to_string(),
                in_range: source.is_some(),
                supported,
                matched_terms,
            });
        }
    }
    checks
}

fn citation_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[(\d{1,3})\]").expect("static regex"))
}

/// Query terms: ASCII words of >= 2 chars (minus stop words) plus CJK/Hangul
/// bigrams, lowercased, sorted and deduplicated.
fn query_terms(query: &str) -> Vec<String> {
    let lower = char_prefix(query, MAX_QUERY_CHARS).to_lowercase();
    let mut set: BTreeSet<String> = BTreeSet::new();
    for word in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        if word.chars().count() >= 2 && !QUERY_STOP_WORDS.binary_search(&word).is_ok() {
            set.insert(word.to_string());
        }
    }
    let cjk: Vec<char> = lower
        .chars()
        .filter(|c| !c.is_ascii() && c.is_alphanumeric())
        .collect();
    for window in cjk.windows(2) {
        set.insert(window.iter().collect());
    }
    set.into_iter().collect()
}

/// Lowercases and keeps only alphanumeric chars, returning the normalized
/// string plus a map from each normalized char index to the original one.
fn normalize_chars(text: &str) -> (String, Vec<usize>) {
    let mut normalized = String::new();
    let mut map = Vec::new();
    for (index, c) in text.chars().enumerate() {
        if c.is_alphanumeric() {
            for lower in c.to_lowercase() {
                normalized.push(lower);
                map.push(index);
            }
        }
    }
    (normalized, map)
}

/// Tokens used by the partial-match check: ASCII words plus CJK/Hangul
/// bigrams of the normalized text.
fn token_set(text: &str) -> BTreeSet<String> {
    let lower = text.to_lowercase();
    let mut tokens: BTreeSet<String> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_string)
        .collect();
    let cjk: Vec<char> = lower
        .chars()
        .filter(|c| !c.is_ascii() && c.is_alphanumeric())
        .collect();
    for window in cjk.windows(2) {
        tokens.insert(window.iter().collect());
    }
    tokens
}

/// Sorted stop-word list for [`query_terms`] (keep sorted for binary_search).
const QUERY_STOP_WORDS: &[&str] = &[
    "a", "am", "an", "and", "are", "as", "at", "be", "been", "but", "by", "can", "did", "do",
    "does", "for", "from", "had", "has", "have", "he", "her", "him", "his", "i", "if", "in",
    "into", "is", "it", "its", "me", "my", "no", "not", "of", "on", "or", "our", "she", "so",
    "that", "the", "their", "them", "they", "this", "to", "up", "us", "was", "we", "were", "what",
    "when", "which", "who", "why", "will", "with", "you", "your",
];
