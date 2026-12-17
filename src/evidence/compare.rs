//! Multi-source comparison and deterministic contradiction detection.
//!
//! Sentences ("claims") that share strong topic/entity overlap (stop words
//! excluded) are grouped into topics. Conflicts are only flagged between
//! claims from different independence clusters, so self-contrast inside one
//! source never produces a conflict.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

use crate::evidence::{
    EvidenceParagraph, IndependenceReport, SourceDocument, UnionFind, bounded_documents,
    content_terms, split_sentences,
};

/// How much independent agreement a topic has.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConsensusLevel {
    StrongConsensus,
    PartialAgreement,
    SingleSource,
    Conflicting,
}

/// The kind of deterministic contradiction found between two claims.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    NumericDiscrepancy,
    DateDiscrepancy,
    PolarityConflict,
}

/// One claim sentence with its provenance.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct ClaimExcerpt {
    pub source_id: String,
    pub source_url: String,
    pub paragraph_id: String,
    pub text: String,
    pub char_start: usize,
    pub char_end: usize,
}

/// Claims from different sources that talk about the same topic.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct TopicComparison {
    pub topic_terms: Vec<String>,
    pub supporting_sources: Vec<String>,
    pub independent_support_count: usize,
    pub excerpts: Vec<ClaimExcerpt>,
    pub consensus: ConsensusLevel,
}

/// A concrete contradiction between two independent sources.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct EvidenceConflict {
    pub conflict_kind: ConflictKind,
    pub topic_terms: Vec<String>,
    pub claim_a: ClaimExcerpt,
    pub claim_b: ClaimExcerpt,
    pub summary: String,
}

/// Claims considered in total; pairwise comparison is quadratic in this.
const MAX_CLAIMS: usize = 400;
/// Minimum sentence length to count as a claim.
const MIN_CLAIM_CHARS: usize = 8;
/// Longer "sentences" are tables or unpunctuated dumps, not claims.
const MAX_CLAIM_CHARS: usize = 500;
/// Minimum shared content terms for two claims to share a topic.
const MIN_SHARED_TERMS: usize = 2;
/// Minimum Jaccard similarity of the term sets to share a topic.
const TOPIC_JACCARD: f64 = 0.2;
/// Excerpts kept per topic.
const MAX_EXCERPTS: usize = 6;
/// Conflicts kept per topic.
const MAX_TOPIC_CONFLICTS: usize = 50;
/// Topic terms kept per comparison.
const MAX_TOPIC_TERMS: usize = 8;

/// One sentence claim, with everything pairwise comparison needs.
struct Claim {
    excerpt: ClaimExcerpt,
    cluster: usize,
    terms: BTreeSet<String>,
    numbers: BTreeMap<String, BTreeSet<String>>,
    dates: BTreeSet<String>,
    polarity: Polarity,
}

/// Groups claims into topics across sources and detects deterministic
/// conflicts between claims from different independence clusters.
///
/// The claim budget is split evenly across sources, so one huge document
/// cannot crowd out the others.
pub fn compare_and_detect_conflicts(
    docs: &[SourceDocument],
    paragraphs: &[EvidenceParagraph],
    independence: &IndependenceReport,
) -> (Vec<TopicComparison>, Vec<EvidenceConflict>) {
    let mut cluster_of: HashMap<&str, usize> = HashMap::new();
    for cluster in &independence.clusters {
        for id in &cluster.member_source_ids {
            cluster_of.insert(id.as_str(), cluster.cluster_id);
        }
    }
    // Sources missing from the report get their own singleton cluster.
    let mut next_cluster = independence
        .clusters
        .iter()
        .map(|cluster| cluster.cluster_id.saturating_add(1))
        .max()
        .unwrap_or(0);
    for doc in bounded_documents(docs) {
        cluster_of.entry(doc.id.as_str()).or_insert_with(|| {
            let id = next_cluster;
            next_cluster = next_cluster.saturating_add(1);
            id
        });
    }

    let source_count = paragraphs
        .iter()
        .map(|paragraph| paragraph.source_id.as_str())
        .collect::<HashSet<_>>()
        .len();
    let claims_per_source = (MAX_CLAIMS / source_count.max(1)).max(1);
    let mut source_claims: HashMap<&str, HashSet<&str>> = HashMap::new();
    let mut claims: Vec<Claim> = Vec::new();
    'paragraphs: for paragraph in paragraphs {
        let cluster = cluster_of.get(paragraph.source_id.as_str()).copied();
        let seen = source_claims
            .entry(paragraph.source_id.as_str())
            .or_default();
        if seen.len() >= claims_per_source {
            continue;
        }
        for sentence in split_sentences(&paragraph.text) {
            let length = sentence.char_end - sentence.char_start;
            if !(MIN_CLAIM_CHARS..=MAX_CLAIM_CHARS).contains(&length) {
                continue;
            }
            let terms = content_terms(sentence.text);
            // Repeating a sentence adds no evidence but would use up the budget.
            if terms.len() < MIN_SHARED_TERMS || !seen.insert(sentence.text) {
                continue;
            }
            claims.push(Claim {
                excerpt: ClaimExcerpt {
                    source_id: paragraph.source_id.clone(),
                    source_url: paragraph.source_url.clone(),
                    paragraph_id: paragraph.paragraph_id.clone(),
                    text: sentence.text.to_string(),
                    char_start: paragraph.char_start + sentence.char_start,
                    char_end: paragraph.char_start + sentence.char_end,
                },
                cluster: cluster.unwrap_or(usize::MAX),
                numbers: numeric_mentions(sentence.text),
                dates: date_tokens(sentence.text),
                polarity: polarity(sentence.text, &terms),
                terms,
            });
            if claims.len() >= MAX_CLAIMS {
                break 'paragraphs;
            }
            if seen.len() >= claims_per_source {
                break;
            }
        }
    }

    // Topic grouping: union claims with strong term overlap.
    let mut uf = UnionFind::new(claims.len());
    for i in 0..claims.len() {
        for j in (i + 1)..claims.len() {
            let shared = claims[i].terms.intersection(&claims[j].terms).count();
            if shared < MIN_SHARED_TERMS {
                continue;
            }
            let union = claims[i].terms.len() + claims[j].terms.len() - shared;
            if shared as f64 / union as f64 >= TOPIC_JACCARD {
                uf.union(i, j);
            }
        }
    }
    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..claims.len() {
        groups.entry(uf.find(i)).or_default().push(i);
    }
    let mut ordered: Vec<Vec<usize>> = groups
        .into_values()
        .filter(|members| members.len() >= 2)
        .collect();
    ordered.sort_by_key(|members| members.iter().min().copied().unwrap_or(0));

    let mut comparisons = Vec::new();
    let mut conflicts = Vec::new();
    for members in ordered {
        // Deterministic claim order inside the topic.
        let mut members = members;
        members.sort_by(|&a, &b| {
            claims[a]
                .excerpt
                .source_id
                .cmp(&claims[b].excerpt.source_id)
                .then(
                    claims[a]
                        .excerpt
                        .char_start
                        .cmp(&claims[b].excerpt.char_start),
                )
        });

        // Topic terms: terms carried by at least two claims of the topic.
        let mut term_count: HashMap<&str, usize> = HashMap::new();
        for &i in &members {
            for term in &claims[i].terms {
                *term_count.entry(term.as_str()).or_insert(0) += 1;
            }
        }
        let mut topic_terms: Vec<String> = term_count
            .iter()
            .filter(|(_, count)| **count >= 2)
            .map(|(term, _)| (*term).to_string())
            .collect();
        topic_terms.sort();
        topic_terms.truncate(MAX_TOPIC_TERMS);

        let supporting_sources: Vec<String> = {
            let set: BTreeSet<&str> = members
                .iter()
                .map(|&i| claims[i].excerpt.source_id.as_str())
                .collect();
            set.into_iter().map(str::to_string).collect()
        };
        let independent_support_count: usize = {
            let set: BTreeSet<usize> = members.iter().map(|&i| claims[i].cluster).collect();
            set.len()
        };
        let excerpts: Vec<ClaimExcerpt> = members
            .iter()
            .take(MAX_EXCERPTS)
            .map(|&i| claims[i].excerpt.clone())
            .collect();

        // Conflicts only between claims from different clusters.
        let mut topic_conflicts = Vec::new();
        'pairs: for a in 0..members.len() {
            for b in (a + 1)..members.len() {
                let (ca, cb) = (&claims[members[a]], &claims[members[b]]);
                if ca.cluster == cb.cluster {
                    continue;
                }
                topic_conflicts.extend(pair_conflicts(ca, cb, &topic_terms));
                if topic_conflicts.len() >= MAX_TOPIC_CONFLICTS {
                    topic_conflicts.truncate(MAX_TOPIC_CONFLICTS);
                    break 'pairs;
                }
            }
        }
        let consensus = if !topic_conflicts.is_empty() {
            ConsensusLevel::Conflicting
        } else {
            match independent_support_count {
                count if count >= 3 => ConsensusLevel::StrongConsensus,
                2 => ConsensusLevel::PartialAgreement,
                _ => ConsensusLevel::SingleSource,
            }
        };
        conflicts.extend(topic_conflicts);
        comparisons.push(TopicComparison {
            topic_terms,
            supporting_sources,
            independent_support_count,
            excerpts,
            consensus,
        });
    }
    (comparisons, conflicts)
}

/// All deterministic conflicts between two cross-cluster claims.
fn pair_conflicts(a: &Claim, b: &Claim, topic_terms: &[String]) -> Vec<EvidenceConflict> {
    let mut out = Vec::new();
    let label = topic_terms.join(", ");

    if let Some((unit, values_a, values_b)) = first_numeric_discrepancy(&a.numbers, &b.numbers) {
        out.push(EvidenceConflict {
            conflict_kind: ConflictKind::NumericDiscrepancy,
            topic_terms: topic_terms.to_vec(),
            claim_a: a.excerpt.clone(),
            claim_b: b.excerpt.clone(),
            summary: format!(
                "Numeric discrepancy ({unit}) on [{label}]: {} reports {values_a:?}, {} reports {values_b:?}",
                a.excerpt.source_id, b.excerpt.source_id
            ),
        });
    }

    let (dates_a, dates_b) = (&a.dates, &b.dates);
    if !dates_a.is_empty() && !dates_b.is_empty() && dates_a != dates_b {
        out.push(EvidenceConflict {
            conflict_kind: ConflictKind::DateDiscrepancy,
            topic_terms: topic_terms.to_vec(),
            claim_a: a.excerpt.clone(),
            claim_b: b.excerpt.clone(),
            summary: format!(
                "Date discrepancy on [{label}]: {} mentions {dates_a:?}, {} mentions {dates_b:?}",
                a.excerpt.source_id, b.excerpt.source_id
            ),
        });
    }

    let contradicted: Vec<String> = a
        .polarity
        .negated
        .intersection(&b.polarity.positive)
        .chain(b.polarity.negated.intersection(&a.polarity.positive))
        .cloned()
        .collect();
    if !contradicted.is_empty() {
        out.push(EvidenceConflict {
            conflict_kind: ConflictKind::PolarityConflict,
            topic_terms: topic_terms.to_vec(),
            claim_a: a.excerpt.clone(),
            claim_b: b.excerpt.clone(),
            summary: format!(
                "Polarity conflict on [{label}]: one source negates {contradicted:?}, the other asserts it ({} vs {})",
                a.excerpt.source_id, b.excerpt.source_id
            ),
        });
    }
    out
}

/// Canonical numeric values grouped by normalized unit. Version
/// numbers (`1.2.3`) get unit `version`; years and ISO dates are excluded
/// (they are handled by [`date_tokens`]).
fn numeric_mentions(text: &str) -> BTreeMap<String, BTreeSet<String>> {
    let mut excluded: Vec<(usize, usize)> = Vec::new();
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for m in version_regex().find_iter(text) {
        excluded.push((m.start(), m.end()));
        out.entry("version".to_string())
            .or_default()
            .insert(m.as_str().to_string());
    }
    for m in date_regex().find_iter(text) {
        excluded.push((m.start(), m.end()));
    }
    for m in year_mentions(text) {
        excluded.push((m.start(), m.end()));
    }
    for m in number_regex().find_iter(text) {
        if excluded
            .iter()
            .any(|(s, e)| m.start() >= *s && m.start() < *e)
        {
            continue;
        }
        let value = canonical_number(m.as_str());
        let unit = unit_after(&text[m.end()..])
            .or_else(|| unit_before(&text[..m.start()]))
            .unwrap_or_default();
        out.entry(unit).or_default().insert(value);
    }
    out
}

/// First unit (alphabetical order) whose value set differs between the two
/// claims.
fn first_numeric_discrepancy<'a>(
    a: &'a BTreeMap<String, BTreeSet<String>>,
    b: &'a BTreeMap<String, BTreeSet<String>>,
) -> Option<(&'a str, &'a BTreeSet<String>, &'a BTreeSet<String>)> {
    a.iter().find_map(|(unit, values_a)| {
        let values_b = b.get(unit)?;
        (values_a != values_b).then_some((unit.as_str(), values_a, values_b))
    })
}

/// `1,234.50` -> `1234.5` so equal numbers compare equal across formats.
/// Textual, because `f64` merges distinct long numbers and overflows to `inf`.
fn canonical_number(raw: &str) -> String {
    let cleaned = raw.replace(',', "");
    let (integer, fraction) = cleaned.split_once('.').unwrap_or((&cleaned, ""));
    let integer = match integer.trim_start_matches('0') {
        "" => "0",
        digits => digits,
    };
    match fraction.trim_end_matches('0') {
        "" => integer.to_string(),
        digits => format!("{integer}.{digits}"),
    }
}

/// Unit written right after a number (`12 ms`, `25%`, `100円`).
fn unit_after(rest: &str) -> Option<String> {
    let caps = unit_regex().captures(rest)?;
    caps.get(1).map(|m| normalize_unit(m.as_str()))
}

/// Currency symbol written right before a number (`$12`, `¥100`).
fn unit_before(before: &str) -> Option<String> {
    let trimmed = before.trim_end();
    let last = trimmed.chars().last()?;
    match last {
        '$' => Some("usd".to_string()),
        '¥' => Some("jpy".to_string()),
        '€' => Some("eur".to_string()),
        _ => None,
    }
}

fn normalize_unit(raw: &str) -> String {
    match raw.trim().to_lowercase().as_str() {
        "円" => "jpy".to_string(),
        other => other.to_string(),
    }
}

/// Explicit years and ISO dates in a claim.
fn date_tokens(text: &str) -> BTreeSet<String> {
    date_regex()
        .find_iter(text)
        .map(|m| m.as_str().to_string())
        .chain(year_mentions(text).map(|m| m.as_str().to_string()))
        .collect()
}

/// Year matches that are not part of a longer digit run such as `200000`.
fn year_mentions(text: &str) -> impl Iterator<Item = regex::Match<'_>> {
    year_regex().find_iter(text).filter(|m| {
        !text[..m.start()].ends_with(char::is_numeric)
            && !text[m.end()..].starts_with(char::is_numeric)
    })
}

/// Which content terms a claim asserts vs negates.
struct Polarity {
    positive: BTreeSet<String>,
    negated: BTreeSet<String>,
}

fn polarity(text: &str, terms: &BTreeSet<String>) -> Polarity {
    let lower = text.to_lowercase();
    let mut negated: BTreeSet<String> = BTreeSet::new();
    // English markers negate the terms that follow them.
    for marker in EN_NEGATION_MARKERS {
        mark_window(&lower, terms, marker, 0, 48, &mut negated);
    }
    // Japanese markers negate the terms around them.
    for marker in JA_NEGATION_MARKERS {
        let back = 24;
        let forward = marker.chars().count() + 8;
        mark_window(&lower, terms, marker, back, forward, &mut negated);
    }
    let positive = terms.difference(&negated).cloned().collect();
    Polarity { positive, negated }
}

/// Marks every term that starts inside the window from `back` chars before a
/// marker occurrence to `forward` chars after its start as negated.
fn mark_window(
    lower: &str,
    terms: &BTreeSet<String>,
    marker: &str,
    back: usize,
    forward: usize,
    negated: &mut BTreeSet<String>,
) {
    for (marker_byte, _) in lower.match_indices(marker) {
        let window_start = lower[..marker_byte]
            .char_indices()
            .rev()
            .take(back)
            .last()
            .map_or(marker_byte, |(byte, _)| byte);
        let window_end = lower[marker_byte..]
            .char_indices()
            .nth(forward)
            .map_or(lower.len(), |(byte, _)| marker_byte + byte);
        for term in terms {
            // Only the first occurrence at or after the start can decide this.
            let in_window = lower[window_start..]
                .find(term.as_str())
                .is_some_and(|offset| window_start + offset < window_end);
            if in_window {
                negated.insert(term.clone());
            }
        }
    }
}

const EN_NEGATION_MARKERS: &[&str] = &[
    "not ",
    "n't ",
    "cannot",
    "never ",
    "no ",
    "without ",
    "lacks ",
    "lack of ",
    "unable to ",
    "fails to ",
];

const JA_NEGATION_MARKERS: &[&str] = &[
    "非対応",
    "対応していない",
    "対応していません",
    "サポートしていない",
    "サポートされていない",
    "使えない",
    "できない",
    "含まれていない",
];

fn version_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d+\.\d+\.\d+").expect("static regex"))
}

fn number_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d[\d,]*(?:\.\d+)?").expect("static regex"))
}

fn date_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\d{4}-\d{2}-\d{2}").expect("static regex"))
}

fn year_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:19|20)\d{2}").expect("static regex"))
}

fn unit_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^\s*(million|billion|trillion|ms|gb|mb|tb|kb|usd|eur|jpy|km|kg|cm|秒|分|時間|週間|か月|日|年|人|個|倍|兆|億|万|円|%)",
        )
        .expect("static regex")
    })
}
