//! Evidence grounding (ROADMAP 7.2): paragraph-level attribution, quote
//! verification, source independence and cross-source comparison.
//!
//! Everything in this module is deterministic and fully offline: no
//! network access and no LLM calls.
//!
//! Offset convention: every `char_start` / `char_end` pair in this module is
//! a range of Unicode scalar values (`char`s) into the original
//! [`SourceDocument::text`], never a byte offset. Round-trip with
//! `text.chars().skip(char_start).take(char_end - char_start)`.
//!
//! Analysis is bounded: only the first [`MAX_DOCUMENTS`] documents, and the
//! first [`MAX_DOCUMENT_CHARS`] chars of each, are considered.

pub mod compare;
pub mod independence;
pub mod quote;

use std::collections::{BTreeSet, HashMap};

use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use compare::{
    ClaimExcerpt, ConflictKind, ConsensusLevel, EvidenceConflict, TopicComparison,
    compare_and_detect_conflicts,
};
pub use independence::{ClusterReason, IndependenceReport, SourceCluster, evaluate_independence};
pub use quote::{
    CitationCheck, LocatedQuote, QuoteVerification, VerificationStatus, locate_quotes,
    verify_inline_citations, verify_quote,
};

/// Documents analyzed per call; later ones are ignored.
pub const MAX_DOCUMENTS: usize = 128;
/// Chars analyzed per document; the rest of the text is ignored.
pub const MAX_DOCUMENT_CHARS: usize = 500_000;
/// Paragraphs returned per document.
pub const MAX_PARAGRAPHS: usize = 5_000;
/// Sentences returned per [`split_sentences`] call.
const MAX_SENTENCES: usize = 10_000;
/// Heading length kept, since every paragraph below clones its heading path.
const MAX_HEADING_CHARS: usize = 200;

/// Timestamps of one source document. `published_at` / `modified_at` are
/// normalized to RFC 3339 UTC when parseable (ISO-8601, RFC 2822 and a few
/// plain formats); unparseable values are kept as the raw string.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct SourceTimestamps {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_at: Option<String>,
    pub fetched_at: String,
}

impl SourceTimestamps {
    /// Builds timestamps, normalizing every parseable date to RFC 3339 UTC.
    pub fn new(
        published_at: Option<String>,
        modified_at: Option<String>,
        fetched_at: String,
    ) -> Self {
        Self {
            published_at: published_at.map(|raw| normalize_timestamp(&raw)),
            modified_at: modified_at.map(|raw| normalize_timestamp(&raw)),
            fetched_at: normalize_timestamp(&fetched_at),
        }
    }
}

/// One fetched source document.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct SourceDocument {
    pub id: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_url: Option<String>,
    pub title: String,
    pub text: String,
    pub timestamps: SourceTimestamps,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub merged_sources: Vec<String>,
}

/// One semantic paragraph of a source document, with its exact char span in
/// the original text and a stable id/fingerprint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct EvidenceParagraph {
    pub paragraph_id: String,
    pub source_id: String,
    pub source_url: String,
    pub index: usize,
    pub heading_path: Vec<String>,
    pub text: String,
    pub char_start: usize,
    pub char_end: usize,
    pub fingerprint: String,
}

/// One source as seen through the independence analysis.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct GroundedSource {
    pub source_id: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canonical_url: Option<String>,
    pub title: String,
    pub cluster_id: usize,
    /// True when no other source was clustered with this one.
    pub independent: bool,
    pub timestamps: SourceTimestamps,
    pub paragraph_count: usize,
}

/// Structured, grounded output for one query over a set of source documents.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct EvidenceBundle {
    pub query: String,
    pub generated_at: String,
    pub sources: Vec<GroundedSource>,
    pub quotes: Vec<LocatedQuote>,
    pub independence: IndependenceReport,
    pub comparisons: Vec<TopicComparison>,
    pub conflicts: Vec<EvidenceConflict>,
}

/// Normalizes a date string to RFC 3339 UTC when it parses (RFC 3339,
/// RFC 2822, ISO-like and plain `YYYY-MM-DD` / `YYYY/MM/DD`); otherwise the
/// raw string is returned unchanged so no information is lost.
pub fn normalize_timestamp(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let to_rfc3339 = |date: chrono::DateTime<chrono::Utc>| {
        date.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    };
    if let Ok(date) = chrono::DateTime::parse_from_rfc3339(trimmed) {
        return to_rfc3339(date.with_timezone(&chrono::Utc));
    }
    if let Ok(date) = chrono::DateTime::parse_from_rfc2822(trimmed) {
        return to_rfc3339(date.with_timezone(&chrono::Utc));
    }
    if let Ok(date) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S") {
        return to_rfc3339(date.and_utc());
    }
    if let Ok(date) = chrono::NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S") {
        return to_rfc3339(date.and_utc());
    }
    for format in ["%Y-%m-%d", "%Y/%m/%d"] {
        if let Ok(date) = chrono::NaiveDate::parse_from_str(trimmed, format) {
            return to_rfc3339(date.and_time(chrono::NaiveTime::MIN).and_utc());
        }
    }
    raw.to_string()
}

/// Current time as RFC 3339 UTC.
pub fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Union-Find with path compression and union by rank, shared by the
/// independence clustering and the topic grouping.
pub(crate) struct UnionFind {
    parent: Vec<usize>,
    rank: Vec<u8>,
}

impl UnionFind {
    pub(crate) fn new(n: usize) -> Self {
        Self {
            parent: (0..n).collect(),
            rank: vec![0; n],
        }
    }

    pub(crate) fn find(&mut self, mut i: usize) -> usize {
        while self.parent[i] != i {
            let parent = self.parent[i];
            self.parent[i] = self.parent[parent];
            i = parent;
        }
        i
    }

    pub(crate) fn union(&mut self, a: usize, b: usize) {
        let (mut ra, mut rb) = (self.find(a), self.find(b));
        if ra == rb {
            return;
        }
        if self.rank[ra] < self.rank[rb] {
            std::mem::swap(&mut ra, &mut rb);
        }
        self.parent[rb] = ra;
        if self.rank[ra] == self.rank[rb] {
            self.rank[ra] += 1;
        }
    }
}

/// The documents within [`MAX_DOCUMENTS`].
pub(crate) fn bounded_documents(docs: &[SourceDocument]) -> &[SourceDocument] {
    &docs[..docs.len().min(MAX_DOCUMENTS)]
}

/// The longest prefix of `text` with at most `max_chars` chars.
pub(crate) fn char_prefix(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

/// One source line without its terminator.
struct Line {
    byte_start: usize,
    byte_end: usize,
    char_start: usize,
}

/// Splits text/markdown into semantic paragraphs.
///
/// Blank lines separate paragraphs; ATX headings (`#`..`######`) update the
/// heading path instead of becoming paragraphs; each list item is its own
/// paragraph; fenced code blocks are skipped (they are not prose). The
/// returned `text` is always an exact substring of `doc.text` at
/// `char_start..char_end` (char offsets). At most [`MAX_PARAGRAPHS`] are
/// returned, from the first [`MAX_DOCUMENT_CHARS`] chars.
pub fn extract_paragraphs(doc: &SourceDocument) -> Vec<EvidenceParagraph> {
    let text = char_prefix(&doc.text, MAX_DOCUMENT_CHARS);
    let mut lines: Vec<Line> = Vec::new();
    let (mut byte_start, mut char_start) = (0, 0);
    for line in text.split_inclusive('\n') {
        let content = line.strip_suffix('\n').unwrap_or(line);
        let content = content.strip_suffix('\r').unwrap_or(content);
        lines.push(Line {
            byte_start,
            byte_end: byte_start + content.len(),
            char_start,
        });
        byte_start += line.len();
        char_start += line.chars().count();
    }

    let mut paragraphs: Vec<EvidenceParagraph> = Vec::new();
    let mut heading_path: Vec<String> = Vec::new();
    let mut in_fence = false;
    let mut block: Vec<usize> = Vec::new();

    for (line_index, line) in lines.iter().enumerate() {
        let trimmed = text[line.byte_start..line.byte_end].trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            flush_block(
                &mut block,
                &lines,
                text,
                &heading_path,
                doc,
                &mut paragraphs,
            );
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if trimmed.is_empty() {
            flush_block(
                &mut block,
                &lines,
                text,
                &heading_path,
                doc,
                &mut paragraphs,
            );
            continue;
        }
        if let Some((level, title)) = heading_of(trimmed) {
            flush_block(
                &mut block,
                &lines,
                text,
                &heading_path,
                doc,
                &mut paragraphs,
            );
            heading_path.truncate(level - 1);
            heading_path.push(title);
            continue;
        }
        if is_list_item(trimmed) && !block.is_empty() {
            flush_block(
                &mut block,
                &lines,
                text,
                &heading_path,
                doc,
                &mut paragraphs,
            );
        }
        block.push(line_index);
    }
    flush_block(
        &mut block,
        &lines,
        text,
        &heading_path,
        doc,
        &mut paragraphs,
    );
    paragraphs
}

/// Turns the buffered line indices into one paragraph. The paragraph text is
/// the exact source substring spanning the buffered lines, so char offsets
/// round-trip against `SourceDocument::text`.
fn flush_block(
    block: &mut Vec<usize>,
    lines: &[Line],
    text: &str,
    heading_path: &[String],
    doc: &SourceDocument,
    paragraphs: &mut Vec<EvidenceParagraph>,
) {
    let (Some(&first), Some(&last)) = (block.first(), block.last()) else {
        return;
    };
    block.clear();
    if paragraphs.len() >= MAX_PARAGRAPHS {
        return;
    }
    let slice = &text[lines[first].byte_start..lines[last].byte_end];
    if slice.trim().is_empty() {
        return;
    }
    let char_start = lines[first].char_start;
    let char_end = char_start + slice.chars().count();
    let index = paragraphs.len();
    paragraphs.push(EvidenceParagraph {
        paragraph_id: format!("{}:p{index}", doc.id),
        source_id: doc.id.clone(),
        source_url: doc.url.clone(),
        index,
        heading_path: heading_path.to_vec(),
        text: slice.to_string(),
        char_start,
        char_end,
        fingerprint: fingerprint(slice),
    });
}

/// First 16 hex chars (64 bits) of the SHA-256 of the paragraph text.
fn fingerprint(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    hex[..16].to_string()
}

/// Parses an ATX heading line into (level, title), or None.
fn heading_of(line: &str) -> Option<(usize, String)> {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &line[hashes..];
    if !rest.is_empty() && !rest.starts_with(' ') {
        return None;
    }
    let title = rest.trim().trim_end_matches('#').trim();
    Some((hashes, char_prefix(title, MAX_HEADING_CHARS).to_string()))
}

/// Whether a line starts a markdown list item (`- `, `* `, `+ `, `1. `).
fn is_list_item(line: &str) -> bool {
    if line.starts_with("- ") || line.starts_with("* ") || line.starts_with("+ ") {
        return true;
    }
    let digits: usize = line.chars().take_while(|c| c.is_ascii_digit()).count();
    digits > 0 && line[digits..].starts_with(". ")
}

/// One trimmed sentence and its char span in the split text.
pub(crate) struct Sentence<'a> {
    pub(crate) text: &'a str,
    pub(crate) char_start: usize,
    pub(crate) char_end: usize,
}

/// Splits text into at most [`MAX_SENTENCES`] sentences. Sentence-ending
/// punctuation (`.`, `!`, `?`, `。`, `！`, `？`) stays inside the span; line
/// breaks end a sentence without being included. A `.` between ASCII digits
/// is a decimal or version separator, not a boundary.
pub(crate) fn split_sentences(text: &str) -> Vec<Sentence<'_>> {
    let mut sentences = Vec::new();
    let (mut start_byte, mut start_char) = (0, 0);
    let mut previous: Option<char> = None;
    let mut chars = text.char_indices().enumerate().peekable();
    while let Some((char_index, (byte, c))) = chars.next() {
        let after = byte + c.len_utf8();
        let between_digits = previous.is_some_and(|p| p.is_ascii_digit())
            && chars.peek().is_some_and(|(_, (_, n))| n.is_ascii_digit());
        previous = Some(c);
        let end = match c {
            '\n' => byte,
            '.' if between_digits => continue,
            '.' | '!' | '?' | '。' | '！' | '？' => after,
            _ => continue,
        };
        sentences.extend(trimmed_sentence(&text[start_byte..end], start_char));
        if sentences.len() >= MAX_SENTENCES {
            return sentences;
        }
        (start_byte, start_char) = (after, char_index + 1);
    }
    sentences.extend(trimmed_sentence(&text[start_byte..], start_char));
    sentences
}

/// Trims a raw span starting at `char_start`; `None` when nothing is left.
fn trimmed_sentence(raw: &str, char_start: usize) -> Option<Sentence<'_>> {
    let without_lead = raw.trim_start();
    let text = without_lead.trim_end();
    if text.is_empty() {
        return None;
    }
    let lead = &raw[..raw.len() - without_lead.len()];
    let char_start = char_start + lead.chars().count();
    Some(Sentence {
        text,
        char_start,
        char_end: char_start + text.chars().count(),
    })
}

/// Content terms of a text for topic matching: ASCII words of >= 3 chars
/// (minus stop words, lightly stemmed) plus CJK/Hangul character bigrams.
pub(crate) fn content_terms(text: &str) -> BTreeSet<String> {
    let lower = text.to_lowercase();
    let mut terms = BTreeSet::new();
    for word in lower.split(|c: char| !c.is_ascii_alphanumeric()) {
        let len = word.chars().count();
        if len >= 3 && !STOP_WORDS.binary_search(&word).is_ok() {
            terms.insert(stem(word));
        }
    }
    let cjk: Vec<char> = lower
        .chars()
        .filter(|c| !c.is_ascii() && c.is_alphanumeric())
        .collect();
    for window in cjk.windows(2) {
        terms.insert(window.iter().collect());
    }
    terms
}

/// Drops a trailing plural `s` so "supports" and "support" land on one term.
fn stem(word: &str) -> String {
    let len = word.len();
    if len >= 5 && word.ends_with('s') && !word.ends_with("ss") {
        word[..len - 1].to_string()
    } else {
        word.to_string()
    }
}

/// Sorted stop-word list for [`content_terms`] (keep sorted for binary_search).
const STOP_WORDS: &[&str] = &[
    "about", "above", "after", "again", "all", "also", "and", "any", "are", "because", "been",
    "before", "being", "below", "between", "both", "but", "can", "could", "did", "does", "doing",
    "down", "during", "each", "for", "from", "further", "had", "has", "have", "having", "her",
    "here", "hers", "him", "his", "how", "into", "its", "itself", "just", "may", "me", "might",
    "more", "most", "must", "nor", "not", "now", "off", "once", "only", "or", "other", "our",
    "ours", "out", "over", "own", "same", "she", "should", "so", "some", "such", "than", "that",
    "the", "their", "theirs", "them", "then", "there", "these", "they", "this", "those", "through",
    "to", "too", "under", "until", "up", "very", "was", "we", "were", "what", "when", "where",
    "which", "while", "who", "whom", "why", "will", "with", "would", "you", "your", "yours",
];

/// Builds the full evidence bundle for a query over the given source documents.
/// Documents past [`MAX_DOCUMENTS`] are left out of the bundle entirely.
pub fn build_evidence_bundle(
    query: &str,
    docs: &[SourceDocument],
    max_quotes: usize,
) -> EvidenceBundle {
    let docs = bounded_documents(docs);
    let mut paragraphs = Vec::new();
    let mut timestamps_by_source: HashMap<String, SourceTimestamps> = HashMap::new();
    for doc in docs {
        timestamps_by_source.insert(doc.id.clone(), doc.timestamps.clone());
        paragraphs.extend(extract_paragraphs(doc));
    }
    let quotes = locate_quotes(query, &paragraphs, &timestamps_by_source, max_quotes);
    let independence = evaluate_independence(docs);
    let (comparisons, conflicts) = compare_and_detect_conflicts(docs, &paragraphs, &independence);

    let mut cluster_of: HashMap<&str, &SourceCluster> = HashMap::new();
    for cluster in &independence.clusters {
        for id in &cluster.member_source_ids {
            cluster_of.insert(id.as_str(), cluster);
        }
    }
    let mut paragraph_counts: HashMap<&str, usize> = HashMap::new();
    for paragraph in &paragraphs {
        *paragraph_counts
            .entry(paragraph.source_id.as_str())
            .or_insert(0) += 1;
    }
    let sources = docs
        .iter()
        .map(|doc| {
            let cluster = cluster_of.get(doc.id.as_str());
            let independent = cluster.is_none_or(|c| c.member_source_ids.len() <= 1);
            GroundedSource {
                source_id: doc.id.clone(),
                url: doc.url.clone(),
                canonical_url: doc.canonical_url.clone(),
                title: doc.title.clone(),
                cluster_id: cluster.map_or(0, |c| c.cluster_id),
                independent,
                timestamps: doc.timestamps.clone(),
                paragraph_count: paragraph_counts.get(doc.id.as_str()).copied().unwrap_or(0),
            }
        })
        .collect();

    EvidenceBundle {
        query: query.to_string(),
        generated_at: now_rfc3339(),
        sources,
        quotes,
        independence,
        comparisons,
        conflicts,
    }
}
