//! Ranking and policy for merged results: query-term relevance, source
//! authority, page-language preference and de-duplication grouping.
//!
//! Everything here is a pure function over a result (or a slice of results):
//! no I/O, configuration lookup or container state. The caller supplies one
//! reference time for the entire batch.

use std::collections::HashMap;

use super::{RankingOptions, SearchResult, content_host, domain_matches, host_of};
use crate::query::{
    Freshness, QueryUnderstanding, RankingHints, SearchIntent, contains_concept, query_language,
};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

/// Lowercase query terms (latin words of 3+, plus CJK bigrams) used by
/// [`relevance`].
pub fn query_terms(text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    let mut terms: Vec<String> = lower
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| word.chars().count() >= 3)
        .map(str::to_string)
        .collect();
    let cjk: Vec<char> = lower
        .chars()
        .filter(|character| !character.is_ascii() && character.is_alphanumeric())
        .collect();
    for window in cjk.windows(2) {
        terms.push(window.iter().collect());
    }
    terms.sort();
    terms.dedup();
    terms
}

/// How many of the query terms appear in the URL + title (0.0 ..= 1.0).
///
/// A query term in the path/slug (e.g. `functions-json` for "json functions")
/// is a strong signal; the helper counts distinct terms present in the
/// lowercased URL and title.
pub(crate) fn relevance(url: &str, title: &str, content: &str, terms: &[String]) -> f64 {
    if terms.is_empty() {
        return 0.0;
    }
    // A bare homepage is rarely the answer to a specific query; its path has no
    // depth and it repeats none of the query in its URL. Deep pages win ties.
    let path_depth = {
        let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
        rest.split(['?', '#'])
            .next()
            .unwrap_or(rest)
            .split('/')
            .skip(1)
            .filter(|segment| !segment.is_empty())
            .count()
    };
    let depth_bonus = if path_depth == 0 { 0.0 } else { 0.35 };
    // Percent-decode so CJK paths (ja.wikipedia.org/wiki/%E5%AF%8C%E5%A3%AB...)
    // match the query's character bigrams; otherwise Japanese gold URLs score 0.
    let decoded_url = percent_encoding::percent_decode_str(url)
        .decode_utf8_lossy()
        .to_lowercase();
    let heading = format!("{decoded_url} {}", title.to_lowercase());
    let heading_hits = terms
        .iter()
        .filter(|term| heading.contains(term.as_str()))
        .count();
    let heading_coverage = heading_hits as f64 / terms.len() as f64;
    // The snippet is what the agent actually reads. A page whose text talks
    // about the query is a better answer than a page that only mentions it in
    // the URL, so blend the body coverage in at a lower weight.
    let body: String = content.chars().take(600).collect::<String>().to_lowercase();
    let body_hits = terms
        .iter()
        .filter(|term| body.contains(term.as_str()))
        .count();
    let body_coverage = body_hits as f64 / terms.len() as f64;
    // An identifier in the query (rfc 9110, oauth 6749, python 3.12) is the most
    // discriminating token there is: when the URL carries it, the page really is
    // the one being asked for.
    let id_bonus = if terms
        .iter()
        .filter(|term| term.chars().any(|c| c.is_ascii_digit()) && term.len() >= 3)
        .any(|term| decoded_url.contains(term.as_str()))
    {
        0.25
    } else {
        0.0
    };
    (0.62 * heading_coverage + 0.30 * body_coverage + depth_bonus + id_bonus).min(1.0)
}

/// Relevance of one result to the query terms, for callers outside this
/// module (the site-scoped second pass picks a site's best page with this).
pub fn relevance_score(result: &SearchResult, terms: &[String]) -> f64 {
    relevance(&result.url, &result.title, &result.content, terms)
}

/// Prepared once per result set. Explicit years do not imply a preference
/// for pages published near today's date.
#[derive(Default)]
pub(super) struct RankingSignals<'a> {
    recent: bool,
    focus: Vec<&'a str>,
    hints: RankingHints,
}

impl<'a> RankingSignals<'a> {
    pub(super) fn new(understanding: Option<&'a QueryUnderstanding>) -> Self {
        let Some(query) = understanding else {
            return Self::default();
        };
        let mut focus = query.important_terms(0.7);
        focus.extend(query.entities.iter().map(String::as_str));
        focus.sort_unstable();
        focus.dedup();
        Self {
            recent: query.freshness == Freshness::Recent,
            focus,
            hints: query.ranking_hints(),
        }
    }
}

/// Title and snippet coverage plus at most 0.2 for focus terms and 0.15
/// each for equivalent concepts and balanced coverage of subquestions.
fn text_match(title: &str, content: &str, terms: &[String], signals: &RankingSignals) -> f64 {
    let title = title.to_lowercase();
    let snippet: String = content.chars().take(600).collect::<String>().to_lowercase();
    let coverage = |term: &str| {
        let heading = if title.contains(term) { 0.7 } else { 0.0 };
        let body = if snippet.contains(term) { 0.3 } else { 0.0 };
        heading + body
    };
    let base = terms.iter().map(|term| coverage(term)).sum::<f64>() / terms.len().max(1) as f64;
    // Match each concept once, including the original spelling (especially
    // two-letter abbreviations omitted by query_terms). Credit the least
    // covered question so repeated evidence for one cannot cover another.
    let hints = &signals.hints;
    let evidence = |term: &str| {
        0.7 * f64::from(contains_concept(&title, term))
            + 0.3 * f64::from(contains_concept(&snippet, term))
    };
    // A focus match on "AI" in "email" would outweigh a real synonym.
    let bonus = signals
        .focus
        .iter()
        .map(|term| {
            if term.len() == 2 && hints.aliases.iter().any(|group| group.contains(term)) {
                evidence(term)
            } else {
                coverage(term)
            }
        })
        .sum::<f64>()
        / signals.focus.len().max(1) as f64;
    let expansion = hints
        .aliases
        .iter()
        .map(|group| group.iter().map(|term| evidence(term)).fold(0.0, f64::max))
        .sum::<f64>()
        / hints.aliases.len().max(1) as f64;
    let balance = hints
        .questions
        .iter()
        .map(|terms| terms.iter().map(|term| evidence(term)).sum::<f64>() / terms.len() as f64)
        .reduce(f64::min)
        .unwrap_or_default();
    base + 0.2 * bonus + 0.15 * expansion + 0.15 * balance
}

/// Agreement of independent sources, in 0.0 ..= 1.0.
///
/// One source is 0.0, two are 0.5, three are 0.67: the value grows with every
/// additional engine but never reaches 1.0, so engine count cannot outweigh
/// the position fusion on its own.
pub(crate) fn consensus(source_count: usize) -> f64 {
    if source_count <= 1 {
        return 0.0;
    }
    (source_count as f64 - 1.0) / source_count as f64
}

/// RRF with k=60, normalized by the maximum sum for this many sources.
/// The consensus term already rewards more votes, so only discount late hits.
fn normalized_rrf(positions: &[u32]) -> f64 {
    if positions.is_empty() {
        return 0.0;
    }
    positions
        .iter()
        .map(|&p| 61.0 / (60.0 + f64::from(p.max(1))))
        .sum::<f64>()
        / positions.len() as f64
}

/// UTC for dates without a zone. Unknown, future and partial dates are neutral.
fn freshness(date: Option<&str>, now: DateTime<Utc>) -> f64 {
    let Some(raw) = date else { return 0.0 };
    let published = DateTime::parse_from_rfc3339(raw)
        .or_else(|_| DateTime::parse_from_rfc2822(raw))
        .map(|date| date.to_utc())
        .or_else(|_| {
            NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S").map(|date| date.and_utc())
        })
        .or_else(|_| {
            NaiveDate::parse_from_str(raw, "%Y-%m-%d")
                .map(|date| date.and_time(chrono::NaiveTime::MIN).and_utc())
        });
    let Ok(date) = published else { return 0.0 };
    if date > now {
        return 0.0;
    }
    // Thirty-day half-life.
    (-((now - date).num_seconds() as f64) / (30.0 * 86400.0)).exp2()
}

/// Four consecutive copies of a word, ignoring case and punctuation.
/// Restrict host checks to a single hyphenated label to spare normal subdomains.
fn stuffed(text: &str) -> bool {
    let mut previous = "";
    let mut run = 0;
    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        run = if word == previous { run + 1 } else { 1 };
        if run >= 4 && word.chars().count() >= 3 {
            return true;
        }
        previous = word;
    }
    false
}

fn spam_penalty(result: &SearchResult) -> f64 {
    let title = result.title.to_lowercase();
    let snippet = result
        .content
        .chars()
        .take(600)
        .collect::<String>()
        .to_lowercase();
    let content = stuffed(&title) || stuffed(&snippet);
    let domain = host_of(&result.url).is_some_and(|host| {
        host.split('.')
            .any(|label| !label.starts_with("xn--") && stuffed(label))
    });
    f64::from(content) + 0.5 * f64::from(domain)
}

/// Weighted contributions before duplicate consolidation. The page factor
/// discounts the first six terms, including adjustments to text coverage.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ScoreBreakdown {
    /// Engine weights fused with the result's position in each engine.
    pub position: f64,
    /// Query-term coverage of the URL, title and snippet.
    pub relevance: f64,
    /// Agreement between independent engines.
    pub agreement: f64,
    /// Query-term, concept and question coverage of the title and snippet.
    pub text_match: f64,
    /// Recency bonus, scaled by `text_match`.
    pub freshness: f64,
    /// Subtracted for repeated-word stuffing.
    pub spam_penalty: f64,
    /// Multiplier for deeper result pages; 1 on the first page.
    pub page_factor: f64,
    /// Canonical-site lift, negative for mirrors.
    pub authority: f64,
    /// Page-language adjustment.
    pub language: f64,
    /// Semantic re-ranking contribution; omitted when 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub embedding: f64,
    /// Lift from the site-scoped second pass; omitted when 0.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub site_promotion: f64,
}

fn is_zero(value: &f64) -> bool {
    *value == 0.0
}

impl ScoreBreakdown {
    pub fn total(&self) -> f64 {
        (self.position + self.relevance + self.agreement + self.text_match + self.freshness
            - self.spam_penalty)
            * self.page_factor
            + self.authority
            + self.language
            + self.embedding
            + self.site_promotion
    }
}

pub(super) fn score_candidate(
    result: &SearchResult,
    position: f64,
    terms: &[String],
    query: &str,
    options: &RankingOptions,
    signals: &RankingSignals,
    now: DateTime<Utc>,
) -> (f64, ScoreBreakdown) {
    let rel = relevance_score(result, terms);
    let bounded = |weight: f64| {
        if (0.0..=1000.0).contains(&weight) {
            weight
        } else {
            0.0
        }
    };
    let relevance = bounded(options.relevance);
    let consensus_weight = bounded(options.consensus);
    let text_weight = bounded(options.text_match);
    let authority_weight = bounded(options.authority);
    let mut score = ScoreBreakdown {
        position: if position.is_finite() { position } else { 0.0 },
        relevance: relevance * rel,
        agreement: 0.0,
        text_match: 0.0,
        freshness: 0.0,
        spam_penalty: 0.0,
        page_factor: 0.5f64.powf(f64::from(result.deep_page)),
        authority: 0.0,
        language: 0.0,
        embedding: 0.0,
        site_promotion: 0.0,
    };
    if consensus_weight > 0.0 {
        score.agreement =
            consensus_weight * consensus(result.engines.len()) * normalized_rrf(&result.positions);
    }
    if text_weight > 0.0 {
        score.text_match = text_weight * text_match(&result.title, &result.content, terms, signals);
        let recency_weight = if signals.recent { 1.0 } else { 0.5 };
        score.freshness =
            recency_weight * score.text_match * freshness(result.published_date.as_deref(), now);
        score.spam_penalty = text_weight * spam_penalty(result);
    }
    if authority_weight > 0.0 {
        score.authority = authority_weight * (authority(query, &result.url) - 0.5);
    }
    let adjustment = page_language_adjustment(query, &result.url);
    let language = wikipedia_language_penalty(query, &result.url)
        + if adjustment > 0.0 {
            adjustment * rel
        } else {
            adjustment
        };
    score.language = relevance * language;
    (rel, score)
}

/// A brand/site the user names in the query, with its canonical hosts.
struct Authority {
    /// Query substrings that name the site (lowercase).
    names: &'static [&'static str],
    /// Hosts that are the real, canonical source.
    canonical: &'static [&'static str],
}

/// Sites people name explicitly in a search query. Naming one is a request for
/// that site's own documentation, not for a mirror or a tutorial about it.
///
/// The list stays small and conservative: each entry is a site whose name is
/// unambiguous enough to act on.
const AUTHORITIES: &[Authority] = &[
    Authority {
        names: &["arxiv"],
        canonical: &["arxiv.org"],
    },
    Authority {
        names: &["mdn"],
        canonical: &["developer.mozilla.org"],
    },
    Authority {
        names: &["python", "python3"],
        canonical: &["docs.python.org", "python.org"],
    },
    Authority {
        names: &["python japan"],
        canonical: &["python.jp", "python.org"],
    },
    Authority {
        names: &["rust", "rustlang"],
        canonical: &["doc.rust-lang.org", "rust-lang.org"],
    },
    Authority {
        names: &["rust japan", "rust-jp"],
        canonical: &["rust-jp.rs", "doc.rust-lang.org"],
    },
    Authority {
        names: &["postgres", "postgresql"],
        canonical: &["postgresql.org"],
    },
    Authority {
        names: &["docker"],
        canonical: &["docs.docker.com", "docker.com"],
    },
    Authority {
        names: &["docker hub", "dockerhub"],
        canonical: &["hub.docker.com"],
    },
    Authority {
        names: &["linux", "kernel"],
        canonical: &["docs.kernel.org", "kernel.org"],
    },
    Authority {
        names: &["numpy"],
        canonical: &["numpy.org"],
    },
    Authority {
        names: &["react"],
        canonical: &["react.dev", "reactjs.org", "ja.react.dev"],
    },
    Authority {
        names: &["npm"],
        canonical: &["npmjs.com"],
    },
    Authority {
        names: &["crates", "crates.io"],
        canonical: &["crates.io", "docs.rs"],
    },
    Authority {
        names: &["wikipedia"],
        canonical: &["wikipedia.org"],
    },
    Authority {
        names: &["kubernetes", "k8s"],
        canonical: &["kubernetes.io"],
    },
    Authority {
        names: &["git"],
        canonical: &["git-scm.com"],
    },
    Authority {
        names: &["nginx"],
        canonical: &["nginx.org", "docs.nginx.com"],
    },
    Authority {
        names: &["fastapi"],
        canonical: &["fastapi.tiangolo.com"],
    },
    Authority {
        names: &["django"],
        canonical: &["docs.djangoproject.com", "djangoproject.com"],
    },
    Authority {
        names: &["flask"],
        canonical: &["flask.palletsprojects.com"],
    },
    Authority {
        names: &["rfc"],
        canonical: &["rfc-editor.org", "ietf.org"],
    },
    Authority {
        names: &["json schema"],
        canonical: &["json-schema.org"],
    },
    Authority {
        names: &["oauth"],
        canonical: &["rfc-editor.org", "oauth.net"],
    },
    Authority {
        names: &["man page", "man7"],
        canonical: &["man7.org", "linux.die.net"],
    },
    Authority {
        names: &["tokio"],
        canonical: &["tokio.rs"],
    },
    Authority {
        names: &["serde"],
        canonical: &["serde.rs", "crates.io", "docs.rs"],
    },
    Authority {
        names: &["sqlite"],
        canonical: &["sqlite.org"],
    },
    Authority {
        names: &["redis"],
        canonical: &["redis.io"],
    },
    Authority {
        names: &["golang"],
        canonical: &["go.dev", "pkg.go.dev"],
    },
    Authority {
        names: &["nodejs", "node.js"],
        canonical: &["nodejs.org"],
    },
    Authority {
        names: &["typescript"],
        canonical: &["typescriptlang.org"],
    },
    Authority {
        names: &["tailwind"],
        canonical: &["tailwindcss.com"],
    },
    Authority {
        names: &["vite"],
        canonical: &["vitejs.dev", "vite.dev"],
    },
    Authority {
        names: &["pytorch"],
        canonical: &["pytorch.org"],
    },
    Authority {
        names: &["tensorflow"],
        canonical: &["tensorflow.org"],
    },
    Authority {
        names: &["huggingface", "hugging face"],
        canonical: &["huggingface.co"],
    },
    Authority {
        names: &["aws", "ec2"],
        canonical: &["docs.aws.amazon.com", "aws.amazon.com"],
    },
    Authority {
        names: &["google cloud", "gcp"],
        canonical: &["cloud.google.com"],
    },
    Authority {
        names: &["cppreference"],
        canonical: &["en.cppreference.com", "cppreference.com"],
    },
    Authority {
        names: &["arch wiki", "archlinux"],
        canonical: &["wiki.archlinux.org", "archlinux.org"],
    },
    Authority {
        names: &["whatwg"],
        canonical: &["whatwg.org"],
    },
    Authority {
        names: &["jquery"],
        canonical: &["jquery.com"],
    },
    Authority {
        names: &["気象庁"],
        canonical: &["jma.go.jp"],
    },
    Authority {
        names: &["国立国会図書館"],
        canonical: &["ndlsearch.ndl.go.jp", "ndl.go.jp"],
    },
    Authority {
        names: &["gotokyo"],
        canonical: &["gotokyo.org"],
    },
    Authority {
        names: &["jr東日本", "jreast"],
        canonical: &["jreast.co.jp"],
    },
    Authority {
        names: &["e-gov", "法令"],
        canonical: &["elaws.e-gov.go.jp", "e-gov.go.jp"],
    },
];

/// Hosts that host a stale copy of another site's documentation. They are
/// mirrors of the original and must never outrank it.
const MIRRORS: &[&str] = &[
    "docker-docs.uclv.cu",
    "docker-docs.netlify.app",
    "docs.docker.com.cn",
    "postgrespro.com",
    "readthedocs.org",
    "gitmemory.com",
    "devdocs.io",
    "manpages.ubuntu.com",
];

/// Penalty for a Wikipedia edition that does not match the query language.
///
/// A Czech or Gan Wikipedia article is almost never the answer to an English,
/// Japanese or Korean query; those editions only add noise to the merged
/// results.
pub(crate) fn wikipedia_language_penalty(query: &str, url: &str) -> f64 {
    let Some(host) = host_of(url) else { return 0.0 };
    let Some(subdomain) = host.strip_suffix(".wikipedia.org") else {
        return 0.0;
    };
    if subdomain.contains('.') {
        return 0.0; // e.g. zh-min-nan.wikipedia.org counts as its own lang
    }
    let matches = match query_language(query) {
        "ja" => matches!(subdomain, "ja"),
        "ko" => matches!(subdomain, "ko"),
        _ => matches!(subdomain, "en" | "simple"),
    };
    if matches { 0.0 } else { -0.45 }
}

/// Language codes that documentation sites put in their URLs.
const PAGE_LANGUAGES: &[&str] = &[
    "ar", "cs", "de", "en", "es", "fa", "fr", "he", "hu", "id", "it", "ja", "ko", "nl", "pl", "pt",
    "ru", "sv", "th", "tr", "uk", "vi", "zh",
];

/// The language a URL marks its page as being in, if any: a leading path
/// segment (`/ja/`, `/ja-jp/`, `/zh_CN/`), a `translations/<lang>` segment, or
/// a language subdomain (`ja.react.dev`). Wikipedia is handled on its own.
pub fn page_language(url: &str) -> Option<&'static str> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host.ends_with(".wikipedia.org") {
        return None;
    }
    let code = |segment: &str| -> Option<&'static str> {
        let lower = segment.to_ascii_lowercase();
        let (language, region) = match lower.split_once(['-', '_']) {
            Some((language, region)) => (language.to_string(), Some(region.to_string())),
            None => (lower, None),
        };
        // A region or script is short ("jp", "hans"); anything longer is a word.
        if region
            .as_ref()
            .is_some_and(|region| !(2..=4).contains(&region.len()))
        {
            return None;
        }
        PAGE_LANGUAGES
            .iter()
            .find(|known| **known == language)
            .copied()
    };
    let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    if let Some(found) = segments.first().and_then(|segment| code(segment)) {
        return Some(found);
    }
    if let Some(index) = segments
        .iter()
        .position(|segment| *segment == "translations")
    {
        if let Some(found) = segments.get(index + 1).and_then(|segment| code(segment)) {
            return Some(found);
        }
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() >= 3 {
        // "id." and "it." are more often services than languages.
        if let Some(found) = code(labels[0]).filter(|code| !matches!(*code, "id" | "it")) {
            return Some(found);
        }
    }
    None
}

/// Score adjustment for a page whose URL names its language: a page in the
/// query's language is lifted a little, one in a third language pushed down.
/// English pages are neutral (the usual fallback for documentation).
pub(crate) fn page_language_adjustment(query: &str, url: &str) -> f64 {
    let Some(language) = page_language(url) else {
        return 0.0;
    };
    let wanted = query_language(query);
    if language == wanted {
        if wanted == "en" { 0.0 } else { 0.3 }
    } else if language == "en" {
        0.0
    } else {
        -0.45
    }
}

/// Match a canonical host.
///
/// Most sites run separate services on subdomains (\`users.rust-lang.org\` is the
/// forum, not the documentation), so only the bare host and its \`www.\` variant
/// match. Wikipedia is the exception: it is partitioned by language and every
/// edition is genuinely the same encyclopaedia.
fn canonical_matches(host: &str, domain: &str) -> bool {
    if host == domain || host == format!("www.{domain}") {
        return true;
    }
    if host.strip_prefix("www.") == Some(domain) {
        return true;
    }
    const WHOLE_SITE: &[&str] = &["wikipedia.org"];
    WHOLE_SITE
        .iter()
        .any(|site| domain == *site && domain_matches(host, site))
}

/// The canonical host the query asks for, when it names a known site.
///
/// \`"python dict get method"\` -> \`Some("docs.python.org")\`. Used to run a
/// site-scoped second pass when the site's own page did not surface.
pub fn canonical_host_for_query(query: &str) -> Option<&'static str> {
    let lower = query.to_lowercase();
    let (_, preferred) = named_canonical(&lower)?;
    Some(preferred)
}

fn named_canonical(lower: &str) -> Option<(&'static Authority, &'static str)> {
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric() && c != '.' && c != '-')
        .collect();
    let mut matched: Option<(&Authority, usize)> = None;
    for authority in AUTHORITIES {
        // A short name only matches a whole word. A longer name can occur in a compound.
        let length = authority
            .names
            .iter()
            .filter(|name| {
                words.contains(name) || (name.chars().count() >= 6 && lower.contains(*name))
            })
            .map(|name| name.chars().count())
            .max();
        if let Some(length) = length
            && matched.is_none_or(|(_, best)| length > best)
        {
            matched = Some((authority, length));
        }
    }
    let (authority, _) = matched?;
    let preferred = authority
        .canonical
        .iter()
        .copied()
        .max_by_key(|domain| canonical_host_score(lower, domain))?;
    Some((authority, preferred))
}

fn canonical_host_score(lower: &str, domain: &str) -> (usize, usize) {
    let labels = domain.rsplit('.');
    let count = labels.clone().count();
    let matching = labels
        .skip(2)
        .filter(|label| {
            lower
                .split(|c: char| !c.is_alphanumeric())
                .any(|word| word == *label)
        })
        .count();
    (matching, count)
}

/// How authoritative a result is for this query, in 0.0 ..= 1.0.
///
/// A named site's canonical hosts score 1.0, its mirror copies score 0.0 and
/// everything else sits in the middle. This is what separates "the official
/// page" from "a tutorial that quotes it".
pub(crate) fn authority(query: &str, url: &str) -> f64 {
    let lower = query.to_lowercase();
    let host = match host_of(url) {
        Some(host) => host,
        None => return 0.5,
    };
    let is_mirror = || MIRRORS.iter().any(|domain| domain_matches(&host, domain));
    let Some((authority, preferred)) = named_canonical(&lower) else {
        return if is_mirror() { 0.2 } else { 0.5 };
    };
    if canonical_matches(&host, preferred) {
        return 1.0;
    }
    if let Some(score) = authority
        .canonical
        .iter()
        .filter(|domain| canonical_matches(&host, domain))
        .map(|domain| canonical_host_score(&lower, domain))
        .max()
    {
        return if score == canonical_host_score(&lower, preferred) {
            1.0
        } else {
            0.85
        };
    }
    if is_mirror() { 0.0 } else { 0.4 }
}

/// Moves results beyond `max_per_host` per site behind the rest, dropping none.
///
/// Both groups keep rank order. `0` disables the pass; results without a host
/// and those on `exempt` (or its subdomains) are never deferred.
pub fn diversify_by_host(
    results: Vec<SearchResult>,
    max_per_host: usize,
    exempt: Option<&str>,
) -> Vec<SearchResult> {
    if max_per_host == 0 || results.len() <= max_per_host {
        return results;
    }
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut kept = Vec::with_capacity(results.len());
    let mut deferred = Vec::new();
    for result in results {
        let host = content_host(&result.url);
        if host.is_empty() || exempt.is_some_and(|site| domain_matches(&host, site)) {
            kept.push(result);
            continue;
        }
        let count = counts.entry(host).or_insert(0);
        *count += 1;
        if *count <= max_per_host {
            kept.push(result);
        } else {
            deferred.push(result);
        }
    }
    kept.append(&mut deferred);
    kept
}

/// Applies [`diversify_by_host`] unless the query asks for one specific site.
pub(crate) fn diversify_for_query(
    results: Vec<SearchResult>,
    max_per_host: usize,
    query: &str,
    understanding: &QueryUnderstanding,
) -> Vec<SearchResult> {
    if understanding.intent == SearchIntent::Navigational {
        return results;
    }
    diversify_by_host(results, max_per_host, canonical_host_for_query(query))
}

pub(crate) fn order_results(results: &[SearchResult]) -> Vec<SearchResult> {
    let mut sorted: Vec<SearchResult> = results.to_vec();
    sorted.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    const MAX_COUNT: i32 = 8;
    const MAX_DISTANCE: usize = 20;

    // 並べ替えはまず添字だけで行う。同一カテゴリの挿入は `Vec::insert` の
    // memmove を伴い、SearchResult を直接動かすとエンジンが返す件数の2乗に
    // 比例するメモリ帯域を使う。usize の並べ替えなら同じ回数でも定数分の
    // 1/30 ほどで済み、最後に一度だけ実体を並べ替えられる。
    let mut grouped: Vec<usize> = Vec::with_capacity(sorted.len());
    let mut positions: HashMap<String, GroupState> = HashMap::new();

    for (sequence, result) in sorted.iter().enumerate() {
        let category = format!(
            "{}:{}:{}",
            result.category,
            result.template.as_str(),
            if result.thumbnail.is_some() || result.img_src.is_some() {
                "img"
            } else {
                ""
            }
        );
        let group = positions.get(&category).copied();
        match group {
            Some(state)
                if state.count > 0 && grouped.len().saturating_sub(state.index) < MAX_DISTANCE =>
            {
                let index = state.index;
                grouped.insert(index, sequence);
                for state in positions.values_mut() {
                    if state.index >= index {
                        state.index += 1;
                    }
                }
                if let Some(state) = positions.get_mut(&category) {
                    state.count -= 1;
                }
            }
            _ => {
                grouped.push(sequence);
                positions.insert(
                    category,
                    GroupState {
                        index: grouped.len(),
                        count: MAX_COUNT,
                    },
                );
            }
        }
    }

    // `grouped` は 0..sorted.len() の順列なので、各実体は一度だけ取り出せる。
    let mut slots: Vec<Option<SearchResult>> = sorted.into_iter().map(Some).collect();
    grouped
        .into_iter()
        .map(|index| slots[index].take().expect("each result is placed once"))
        .collect()
}

#[derive(Debug, Clone, Copy)]
struct GroupState {
    index: usize,
    count: i32,
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::ResultContainer;
    use crate::engine::EngineItem;

    #[test]
    fn reciprocal_ranks_discount_late_votes_without_counting_sources_twice() {
        assert_eq!(normalized_rrf(&[]), 0.0);
        assert_eq!(normalized_rrf(&[1, 1]), 1.0);
        assert_eq!(normalized_rrf(&[1, 62]), 0.75);
        assert_eq!(normalized_rrf(&[62, 1]), 0.75);
        assert!(normalized_rrf(&[5, 5]) > normalized_rrf(&[6, 6]));
    }

    #[test]
    fn freshness_decays_and_rejects_unknown_or_future_dates() {
        let now = "2026-05-01T00:00:00Z".parse().unwrap();
        for raw in [
            "2026-05-01",
            "2026-05-01T00:00:00",
            "2026-05-01T09:00:00+09:00",
            "Fri, 01 May 2026 00:00:00 GMT",
        ] {
            assert_eq!(freshness(Some(raw), now), 1.0, "{raw}");
        }
        assert_eq!(freshness(Some("2026-04-01"), now), 0.5);
        for raw in [
            None,
            Some("2026"),
            Some("2026-02-30"),
            Some("2026-05-01T00:00:01Z"),
        ] {
            assert_eq!(freshness(raw, now), 0.0);
        }
    }

    #[test]
    fn freshness_rewards_only_matching_text() {
        let now = "2026-05-01T00:00:00Z".parse().unwrap();
        let options = RankingOptions {
            text_match: 1.0,
            ..Default::default()
        };
        let mut hit = SearchResult::new("https://a.test", "runtime");
        hit.published_date = Some("2026-05-01".into());
        let score = |query| {
            score_candidate(
                &hit,
                1.0,
                &query_terms(query),
                query,
                &options,
                &RankingSignals::default(),
                now,
            )
            .1
        };
        assert_eq!(score("runtime").freshness, 0.35);
        assert_eq!(score("other").freshness, 0.0);
    }

    #[test]
    fn recent_intent_doubles_recency_and_exact_phrases_earn_extra_credit() {
        let now = "2026-05-01T00:00:00Z".parse().unwrap();
        let options = RankingOptions {
            text_match: 1.0,
            ..Default::default()
        };
        let text = r#"latest "rust release""#;
        let understanding = QueryUnderstanding::analyze(text);
        let signals = RankingSignals::new(Some(&understanding));
        let score = |title: &str, signals: &RankingSignals| {
            let mut hit = SearchResult::new("https://a.test", title);
            hit.published_date = Some("2026-05-01".into());
            score_candidate(&hit, 1.0, &query_terms(text), text, &options, signals, now).1
        };
        let exact = score("rust release", &signals);
        let split = score("release of rust", &signals);
        assert!(exact.text_match > split.text_match);
        assert!(exact.freshness > 0.0);
        let ordinary = RankingSignals {
            recent: false,
            ..signals
        };
        assert_eq!(
            exact.freshness,
            2.0 * score("rust release", &ordinary).freshness
        );
    }

    #[test]
    fn stuffing_is_bounded_and_requires_repeated_whole_words() {
        let mut hit = SearchResult::new(
            "https://a.test/free-free-free-free",
            "free free free software",
        );
        assert_eq!(spam_penalty(&hit), 0.0);
        hit.title = "Free! FREE-free free".into();
        assert_eq!(spam_penalty(&hit), 1.0);
        hit.url = "https://free-free-free-free.test/".into();
        assert_eq!(spam_penalty(&hit), 1.5);
        hit.title.clear();
        assert_eq!(spam_penalty(&hit), 0.5);
        hit.content = "無料版 ".repeat(10);
        assert_eq!(spam_penalty(&hit), 1.5);
    }

    #[test]
    fn quality_breaks_ties_across_hosts_only_when_enabled() {
        let rank = |text_match| {
            let mut container = ResultContainer::new();
            for host in ["spam", "clean", "other"] {
                let title = match host {
                    "spam" => "rust rust rust rust",
                    "clean" => "rust tutorial",
                    _ => "rust reference",
                };
                container.extend(
                    host,
                    1.0,
                    vec![EngineItem::Result(SearchResult::new(
                        format!("https://{host}.test/"),
                        title,
                    ))],
                );
            }
            container.close_with(
                |_| 1.0,
                &query_terms("rust"),
                "rust",
                &RankingOptions {
                    text_match,
                    ..Default::default()
                },
            );
            container
                .ordered()
                .iter()
                .map(|r| r.engines[0].clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(rank(0.0), ["spam", "clean", "other"]);
        assert_eq!(rank(0.1), ["clean", "other", "spam"]);
    }

    #[test]
    fn explanations_follow_merged_votes_and_stay_out_of_json() {
        let mut container = ResultContainer::new();
        let item = || EngineItem::Result(SearchResult::new("https://example.test/", "runtime"));
        container.extend("a", 1.0, vec![item(), item()]);
        let other = EngineItem::Result(SearchResult::new("https://other.test/", "other"));
        container.extend("b", 1.0, vec![other, item()]);
        let mut reports = Vec::new();
        container.close_with_explanations(
            |_| 1.0,
            &query_terms("runtime"),
            "runtime",
            &RankingOptions {
                consensus: 1.0,
                text_match: 1.0,
                ..Default::default()
            },
            |hit, score| {
                assert_eq!(hit.score, score.total());
                reports.push(score);
            },
        );
        assert_eq!(reports.len(), 2);
        let score = reports[0];
        assert_eq!(score.position, 3.0);
        assert_eq!(score.agreement, 0.5 * (1.0 + 61.0 / 62.0) / 2.0);
        assert_eq!(score.text_match, 0.7);
        let hit = &container.ordered()[0];
        assert_eq!(hit.score, score.position + score.agreement + 0.7);
        let json = serde_json::to_value(hit).unwrap();
        assert!(json.get("agreement").is_none());
        assert!(json.get("breakdown").is_none());
    }

    fn urls(results: &[SearchResult]) -> Vec<&str> {
        results.iter().map(|result| result.url.as_str()).collect()
    }

    fn pages(urls: &[&str]) -> Vec<SearchResult> {
        urls.iter()
            .map(|url| SearchResult::new(*url, "page"))
            .collect()
    }

    #[test]
    fn diversity_defers_excess_pages_in_rank_order_without_dropping_any() {
        let ranked = [
            "https://a.test/1",
            "https://www.a.test/2",
            "https://m.a.test/3",
            "https://b.test/1",
            "https://a.test/4",
            "https://c.test/1",
        ];
        assert_eq!(
            urls(&diversify_by_host(pages(&ranked), 2, None)),
            [
                "https://a.test/1",
                "https://www.a.test/2",
                "https://b.test/1",
                "https://c.test/1",
                "https://m.a.test/3",
                "https://a.test/4",
            ],
            "www and mobile hosts share one allowance"
        );
        assert_eq!(
            urls(&diversify_by_host(pages(&ranked), 1, None)),
            [
                "https://a.test/1",
                "https://b.test/1",
                "https://c.test/1",
                "https://www.a.test/2",
                "https://m.a.test/3",
                "https://a.test/4",
            ]
        );
    }

    #[test]
    fn diversity_leaves_the_order_alone_when_there_is_nothing_to_spread() {
        let single = ["https://a.test/1", "https://a.test/2", "https://a.test/3"];
        assert_eq!(urls(&diversify_by_host(pages(&single), 1, None)), single);
        let mixed = ["https://a.test/1", "https://a.test/2", "https://b.test/1"];
        assert_eq!(urls(&diversify_by_host(pages(&mixed), 0, None)), mixed);
        assert_eq!(urls(&diversify_by_host(pages(&mixed), 2, None)), mixed);
        assert!(diversify_by_host(Vec::new(), 1, None).is_empty());
        // Separate subdomains are separate sites; hostless rows are never moved.
        let hosts = [
            "https://docs.a.test/1",
            "https://blog.a.test/1",
            "keyvalue:1",
            "keyvalue:2",
        ];
        assert_eq!(urls(&diversify_by_host(pages(&hosts), 1, None)), hosts);
    }

    #[test]
    fn diversity_exempts_the_named_site_and_navigational_queries() {
        let ranked = [
            "https://docs.python.org/1",
            "https://docs.python.org/2",
            "https://blog.test/1",
            "https://blog.test/2",
            "https://other.test/1",
        ];
        let order = |query: &str| {
            let understanding = QueryUnderstanding::analyze(query);
            urls(&diversify_for_query(
                pages(&ranked),
                1,
                query,
                &understanding,
            ))
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
        };
        assert_eq!(
            order("python dict get"),
            [
                "https://docs.python.org/1",
                "https://docs.python.org/2",
                "https://blog.test/1",
                "https://other.test/1",
                "https://blog.test/2",
            ]
        );
        assert_eq!(order("blog.test"), ranked, "a named host is navigational");
        assert_eq!(order("dict get")[1], "https://blog.test/1");
        // Every language edition belongs to the exempt encyclopedia.
        let wiki = [
            "https://ja.wikipedia.org/1",
            "https://ja.wikipedia.org/2",
            "https://a.test/1",
        ];
        assert_eq!(
            urls(&diversify_by_host(pages(&wiki), 1, Some("wikipedia.org"))),
            wiki
        );
    }

    #[test]
    fn breakdowns_omit_passes_that_did_not_run() {
        let mut score = ScoreBreakdown {
            position: 1.0,
            relevance: 2.0,
            agreement: 0.5,
            text_match: 0.25,
            freshness: 0.0,
            spam_penalty: 0.25,
            page_factor: 0.5,
            authority: -1.0,
            language: 0.5,
            embedding: 0.0,
            site_promotion: 0.0,
        };
        assert_eq!(score.total(), 1.25);
        let json = serde_json::to_value(score).unwrap();
        assert_eq!(json.as_object().unwrap().len(), 9);
        assert_eq!(
            serde_json::from_value::<ScoreBreakdown>(json).unwrap(),
            score
        );
        score.embedding = 0.75;
        score.site_promotion = 2.0;
        assert_eq!(score.total(), 4.0);
        let json = serde_json::to_value(score).unwrap();
        assert_eq!(json["embedding"], 0.75);
        assert_eq!(json["site_promotion"], 2.0);
    }

    #[test]
    fn order_results_keeps_one_category_together() {
        // Upstream get_ordered_results: results of one category are spread with
        // at most eight neighbours between them, and nothing is dropped.
        let mut results = Vec::new();
        for index in 0..4 {
            let mut image = SearchResult::new(format!("https://img.example.com/{index}"), "img");
            image.category = "images".into();
            image.template = super::super::Template::Images;
            image.score = 1.0;
            results.push(image);
            let mut web = SearchResult::new(format!("https://web.example.com/{index}"), "web");
            web.category = "general".into();
            web.score = 10.0 - index as f64;
            results.push(web);
        }
        let ordered = order_results(&results);
        assert_eq!(ordered.len(), results.len());
        // The higher scored web results keep their order at the front ...
        assert_eq!(
            ordered[..4]
                .iter()
                .map(|r| r.url.as_str())
                .collect::<Vec<_>>(),
            [
                "https://web.example.com/0",
                "https://web.example.com/1",
                "https://web.example.com/2",
                "https://web.example.com/3",
            ]
        );
        // ... and the lower scored image group follows as one block.
        assert!(
            ordered[4..]
                .iter()
                .all(|r| r.url.contains("img.example.com"))
        );
    }

    #[test]
    fn page_languages_are_read_from_urls() {
        assert_eq!(
            page_language("https://docs.python.org/ja/3/library/"),
            Some("ja")
        );
        assert_eq!(
            page_language("https://developer.mozilla.org/en-US/docs/Web"),
            Some("en")
        );
        assert_eq!(
            page_language("https://learn.microsoft.com/ja-jp/azure/"),
            Some("ja")
        );
        assert_eq!(page_language("https://ja.react.dev/learn"), Some("ja"));
        assert_eq!(
            page_language("https://www.kernel.org/doc/html/latest/translations/zh_CN/index.html"),
            Some("zh")
        );
        assert_eq!(page_language("https://docs.python.org/3/library/"), None);
        assert_eq!(page_language("https://example.org/de-facto-standard"), None);
        assert_eq!(page_language("https://id.atlassian.com/login"), None);
        assert_eq!(page_language("https://ja.wikipedia.org/wiki/X"), None);
    }

    #[test]
    fn pages_in_the_query_language_are_preferred() {
        let ja = "https://developer.mozilla.org/ja/docs/Web/JavaScript";
        let en = "https://developer.mozilla.org/en-US/docs/Web/JavaScript";
        let fr = "https://developer.mozilla.org/fr/docs/Web/JavaScript";
        assert!(page_language_adjustment("mdn javascript 入門", ja) > 0.0);
        assert_eq!(page_language_adjustment("mdn javascript 入門", en), 0.0);
        assert!(page_language_adjustment("mdn javascript intro", ja) < 0.0);
        assert!(page_language_adjustment("mdn javascript intro", fr) < 0.0);
        assert_eq!(page_language_adjustment("mdn javascript intro", en), 0.0);
        // Korean query: /ko/ pages lift, English stays neutral, others sink
        let ko = "https://developer.mozilla.org/ko/docs/Web/JavaScript";
        assert!(page_language_adjustment("mdn javascript 입문", ko) > 0.0);
        assert_eq!(page_language_adjustment("mdn javascript 입문", en), 0.0);
        assert!(page_language_adjustment("mdn javascript 입문", ja) < 0.0);
    }

    #[test]
    fn canonical_subsites_do_not_lend_authority_to_neighbours() {
        // docs.rust-lang.org is exact: the forum next door is not "the docs"
        assert_eq!(
            authority("rust traits", "https://doc.rust-lang.org/book/"),
            1.0
        );
        assert!(authority("rust traits", "https://users.rust-lang.org/t/x") < 1.0);
        // a whole-site canonical still covers its subdomains
        assert_eq!(
            authority("numpy indexing", "https://numpy.org/doc/stable/"),
            1.0
        );
        assert_eq!(
            authority("wikipedia tokyo", "https://ja.wikipedia.org/wiki/東京"),
            1.0
        );
    }

    #[test]
    fn wrong_language_wikipedia_is_penalised() {
        // English query: en/simple fine, cs/gan are noise
        assert_eq!(
            wikipedia_language_penalty("tokyo wikipedia", "https://en.wikipedia.org/wiki/Tokyo"),
            0.0
        );
        assert!(
            wikipedia_language_penalty("tokyo wikipedia", "https://cs.wikipedia.org/wiki/Tokyo")
                < 0.0
        );
        assert!(
            wikipedia_language_penalty("tokyo wikipedia", "https://gan.wikipedia.org/wiki/Tokyo")
                < 0.0
        );
        // Japanese query: ja fine, en is noise
        assert_eq!(
            wikipedia_language_penalty("富士山 wikipedia", "https://ja.wikipedia.org/wiki/富士山"),
            0.0
        );
        assert!(
            wikipedia_language_penalty(
                "富士山 wikipedia",
                "https://en.wikipedia.org/wiki/Mount_Fuji"
            ) < 0.0
        );
        // Korean query: ko fine, en and ja are noise
        assert_eq!(
            wikipedia_language_penalty("서울 wikipedia", "https://ko.wikipedia.org/wiki/서울"),
            0.0
        );
        assert!(
            wikipedia_language_penalty("서울 wikipedia", "https://en.wikipedia.org/wiki/Seoul")
                < 0.0
        );
        assert!(
            wikipedia_language_penalty("서울 wikipedia", "https://ja.wikipedia.org/wiki/ソウル")
                < 0.0
        );
        // non-wikipedia hosts are untouched
        assert_eq!(
            wikipedia_language_penalty("tokyo", "https://tokyo.rs/"),
            0.0
        );
    }

    #[test]
    fn canonical_host_for_query_finds_the_named_site() {
        assert_eq!(
            canonical_host_for_query("python dict get method"),
            Some("docs.python.org")
        );
        assert_eq!(
            canonical_host_for_query("rust traits"),
            Some("doc.rust-lang.org")
        );
        assert_eq!(
            canonical_host_for_query("docker compose reference"),
            Some("docs.docker.com")
        );
        assert_eq!(canonical_host_for_query("some random topic"), None);
    }

    #[test]
    fn named_site_exemption_follows_the_longest_authority_match() {
        let query = "docker hub";
        let hub = "https://hub.docker.com";
        let docs = "https://docs.docker.com";
        assert_eq!(canonical_host_for_query(query), Some("hub.docker.com"));
        assert_eq!(authority(query, hub), 1.0);
        assert!(authority(query, docs) < 1.0);
        let urls = [
            format!("{hub}/one"),
            format!("{hub}/two"),
            format!("{docs}/one"),
            format!("{docs}/two"),
            "https://example.org/".into(),
        ];
        let results = urls.iter().map(|url| SearchResult::new(url, url)).collect();
        let ranked = diversify_by_host(results, 1, canonical_host_for_query(query));
        assert_eq!(
            ranked.iter().map(|result| &result.url).collect::<Vec<_>>(),
            [&urls[0], &urls[1], &urls[2], &urls[4], &urls[3]]
        );
    }

    #[test]
    fn host_allowances_distinguish_ipv6_and_normalize_dns_dots() {
        let urls = [
            "https://[2001:db8::1]/a",
            "https://[2001:db8::1]:8080/b",
            "https://[2001:db8::2]/a",
            "https://example.org./a",
            "https://EXAMPLE.ORG/b",
            "https://example.net/a",
        ];
        let results = urls
            .iter()
            .map(|url| SearchResult::new(*url, *url))
            .collect();
        let ranked = diversify_by_host(results, 1, None);
        assert_eq!(
            ranked
                .iter()
                .map(|result| result.url.as_str())
                .collect::<Vec<_>>(),
            [urls[0], urls[2], urls[3], urls[5], urls[1], urls[4]]
        );
    }

    #[test]
    fn non_finite_ranking_inputs_yield_numeric_breakdown_fields() {
        let result = SearchResult::new("https://example.org/rust", "rust");
        for weight in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e18] {
            let options = RankingOptions {
                relevance: weight,
                authority: weight,
                consensus: weight,
                text_match: weight,
            };
            let (_, breakdown) = score_candidate(
                &result,
                f64::INFINITY,
                &query_terms("rust"),
                "rust",
                &options,
                &RankingSignals::default(),
                Utc::now(),
            );
            assert_eq!(breakdown.total(), 0.0);
            let json = serde_json::to_value(breakdown).unwrap();
            assert!(
                json.as_object()
                    .unwrap()
                    .values()
                    .all(|field| field.is_number())
            );
        }
    }

    #[test]
    fn alias_credit_is_capped_per_concept_and_obeys_snippet_limit() {
        let query = QueryUnderstanding::analyze("ai");
        let signals = RankingSignals::new(Some(&query));
        let score = |title, body| text_match(title, body, &[], &signals);
        assert_eq!(score("Email", "html"), 0.0);
        assert_eq!(score("人工知能", ""), score("人工知能 인공지능", ""));
        assert_eq!(score("", "Artificial intelligence"), 0.15 * 0.3);
        assert_eq!(score("", &format!("{} AI", "x".repeat(600))), 0.0);
    }

    #[test]
    fn title_and_snippet_matches_are_counted_separately_from_the_url() {
        let terms = query_terms("async runtime tutorial");
        let signals = RankingSignals::default();
        let titled = text_match(
            "Async runtime tutorial",
            "how to use the runtime",
            &terms,
            &signals,
        );
        let snippet_only = text_match(
            "Some page",
            "an async runtime tutorial for beginners",
            &terms,
            &signals,
        );
        let missing = text_match("Unrelated", "nothing here", &terms, &signals);
        assert!(titled > snippet_only, "{titled} vs {snippet_only}");
        assert!(snippet_only > missing);
        assert_eq!(missing, 0.0);
        assert_eq!(text_match("anything", "anything", &[], &signals), 0.0);
    }

    #[test]
    fn consensus_grows_with_the_number_of_sources() {
        assert_eq!(consensus(0), 0.0);
        assert_eq!(consensus(1), 0.0);
        assert_eq!(consensus(2), 0.5);
        assert!(consensus(3) > consensus(2));
        assert!(consensus(10) < 1.0, "it never reaches one");
    }

    #[test]
    fn identifiers_in_the_query_boost_the_matching_url() {
        let terms = query_terms("http semantics rfc 9110");
        let exact = relevance(
            "https://www.rfc-editor.org/rfc/rfc9110",
            "RFC 9110: HTTP Semantics",
            "",
            &terms,
        );
        let other = relevance(
            "https://www.rfc-editor.org/rfc/rfc2616",
            "RFC 2616: HTTP/1.1",
            "",
            &terms,
        );
        assert!(exact > other, "{exact} should beat {other}");
    }

    #[test]
    fn the_canonical_host_follows_the_query_wording() {
        // "docker hub" asks for the hub, "docker run reference" for the docs
        assert_eq!(
            authority("docker hub", "https://hub.docker.com/_/nginx"),
            1.0
        );
        assert!(authority("docker hub", "https://docs.docker.com/engine/") < 1.0);
        assert_eq!(
            authority("docker run reference", "https://docs.docker.com/reference/"),
            1.0
        );
        assert!(authority("docker run reference", "https://hub.docker.com/_/nginx") < 1.0);
    }

    #[test]
    fn authority_lifts_canonical_and_demotes_mirrors() {
        // naming arxiv: the canonical host wins, wikipedia loses
        assert_eq!(
            authority(
                "attention is all you need arxiv",
                "https://arxiv.org/abs/1706.03762"
            ),
            1.0
        );
        assert!(
            authority(
                "attention is all you need arxiv",
                "https://en.wikipedia.org/wiki/Attention"
            ) < 0.5
        );
        // naming docker: official docs win, a mirror is pushed to the floor
        assert_eq!(
            authority(
                "docker compose file reference",
                "https://docs.docker.com/reference/compose-file/"
            ),
            1.0
        );
        assert_eq!(
            authority(
                "docker compose file reference",
                "https://docker-docs.uclv.cu/compose/compose-file/"
            ),
            0.0
        );
        // a named site in the list is lifted to its canonical host
        assert_eq!(authority("tokio async runtime", "https://tokio.rs/"), 1.0);
        // no listed site named: everything sits in the middle
        assert_eq!(authority("some random topic", "https://example.com/"), 0.5);
        // a mirror of an unnamed site is still demoted
        assert_eq!(authority("some docs", "https://docker-docs.uclv.cu/x"), 0.2);
    }
}
