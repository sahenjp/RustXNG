//! Source independence evaluation.
//!
//! Sources are clustered when they are NOT independent: same registrable
//! domain, shared normalized canonical URL (or `merged_sources` overlap), or
//! near-duplicate body text (4-gram shingle Dice >= 0.75, which catches
//! wire-service reprints across different domains). Union-Find keeps the
//! clustering transitive and deterministic.

use std::collections::HashMap;
use std::net::IpAddr;

use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

use crate::evidence::{SourceDocument, UnionFind, bounded_documents};

/// Why a group of sources was clustered together.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClusterReason {
    SameDomain,
    SharedCanonical,
    NearDuplicateContent,
    MergedSyndication,
}

/// One cluster of non-independent sources.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct SourceCluster {
    pub cluster_id: usize,
    pub canonical_host: String,
    pub member_source_ids: Vec<String>,
    pub reason: ClusterReason,
}

/// Result of [`evaluate_independence`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, JsonSchema)]
pub struct IndependenceReport {
    /// Sources analyzed, at most [`crate::evidence::MAX_DOCUMENTS`].
    pub total_sources: usize,
    pub independent_clusters: usize,
    /// `independent_clusters / total_sources` (1.0 when there are no sources).
    pub independence_ratio: f64,
    pub clusters: Vec<SourceCluster>,
}

/// Dice coefficient threshold above which two bodies count as near-duplicates.
const NEAR_DUPLICATE_DICE: f64 = 0.75;
/// Shingle size (in chars) over the normalized body text.
const SHINGLE_SIZE: usize = 4;
/// Normalized chars shingled per body, which also caps its shingle count.
const SHINGLE_TEXT_LIMIT: usize = 20_000;
/// Syndication entries checked per document.
const MAX_MERGED_SOURCES: usize = 64;

/// Groups non-independent sources into clusters via Union-Find. Only the
/// first [`crate::evidence::MAX_DOCUMENTS`] documents are analyzed.
pub fn evaluate_independence(docs: &[SourceDocument]) -> IndependenceReport {
    let docs = bounded_documents(docs);
    let n = docs.len();
    let mut uf = UnionFind::new(n);
    // Pairwise link reasons, kept so each cluster can report why it formed.
    let mut reason: Vec<Vec<Option<ClusterReason>>> = vec![vec![None; n]; n];

    let registrable: Vec<String> = docs
        .iter()
        .map(|doc| {
            url::Url::parse(&doc.url)
                .ok()
                .and_then(|url| url.host_str().map(registrable_domain))
                .unwrap_or_default()
        })
        .collect();
    let canonical: Vec<String> = docs.iter().map(canonical_key).collect();

    for i in 0..n {
        for j in (i + 1)..n {
            let link = if !registrable[i].is_empty() && registrable[i] == registrable[j] {
                Some(ClusterReason::SameDomain)
            } else if !canonical[i].is_empty() && canonical[i] == canonical[j] {
                Some(ClusterReason::SharedCanonical)
            } else if merged_sources_overlap(&docs[i], &docs[j]) {
                Some(ClusterReason::MergedSyndication)
            } else {
                None
            };
            if let Some(r) = link {
                uf.union(i, j);
                reason[i][j] = Some(r);
                reason[j][i] = Some(r);
            }
        }
    }

    // Near-duplicate content across different domains (syndicated reprints).
    let shingles: Vec<Vec<u128>> = docs.iter().map(|doc| shingles(&doc.text)).collect();
    for i in 0..n {
        for j in (i + 1)..n {
            if uf.find(i) == uf.find(j) {
                continue;
            }
            if near_duplicate(&shingles[i], &shingles[j]) {
                uf.union(i, j);
                reason[i][j] = Some(ClusterReason::NearDuplicateContent);
                reason[j][i] = Some(ClusterReason::NearDuplicateContent);
            }
        }
    }

    // Group member indices by root, ordered by smallest member index so the
    // report is deterministic.
    let mut groups: HashMap<usize, Vec<usize>> = HashMap::new();
    for i in 0..n {
        groups.entry(uf.find(i)).or_default().push(i);
    }
    let mut ordered: Vec<Vec<usize>> = groups.into_values().collect();
    ordered.sort_by_key(|members| members[0]);

    let clusters: Vec<SourceCluster> = ordered
        .iter()
        .enumerate()
        .map(|(cluster_id, members)| {
            let mut links: Vec<ClusterReason> = Vec::new();
            for &i in members {
                for &j in members {
                    if let Some(link) = reason[i][j] {
                        links.push(link);
                    }
                }
            }
            let reason = links
                .into_iter()
                .max_by_key(|link| reason_rank(*link))
                .unwrap_or(ClusterReason::SameDomain);
            SourceCluster {
                cluster_id,
                canonical_host: registrable[members[0]].clone(),
                member_source_ids: members.iter().map(|&i| docs[i].id.clone()).collect(),
                reason,
            }
        })
        .collect();

    let independent_clusters = clusters.len();
    let independence_ratio = if n == 0 {
        1.0
    } else {
        independent_clusters as f64 / n as f64
    };
    IndependenceReport {
        total_sources: n,
        independent_clusters,
        independence_ratio,
        clusters,
    }
}

/// Cluster reasons ordered from most to least "structural"; the first one
/// found inside a cluster is reported as the cluster's reason.
fn reason_rank(reason: ClusterReason) -> u8 {
    match reason {
        ClusterReason::SameDomain => 3,
        ClusterReason::SharedCanonical => 2,
        ClusterReason::MergedSyndication => 1,
        ClusterReason::NearDuplicateContent => 0,
    }
}

/// The registrable domain of a host: the last label, or the last two labels
/// when the public suffix is a known two-part suffix such as `co.jp` or
/// `com.au`. `www.example.com` and `en.example.com` both map to
/// `example.com`. Case, a trailing root dot and IDNA spelling are normalized;
/// IP literals are returned whole, without IPv6 brackets.
pub fn registrable_domain(host: &str) -> String {
    let host = host.trim();
    let literal = host.parse::<IpAddr>().map(|ip| match ip {
        IpAddr::V4(ip) => url::Host::Ipv4(ip),
        IpAddr::V6(ip) => url::Host::Ipv6(ip),
    });
    let host = match literal.or_else(|_| url::Host::parse(host)) {
        Ok(url::Host::Domain(domain)) => domain,
        Ok(url::Host::Ipv4(ip)) => return ip.to_string(),
        Ok(url::Host::Ipv6(ip)) => return ip.to_canonical().to_string(),
        Err(_) => host.to_lowercase(),
    };
    let labels: Vec<&str> = host.split('.').filter(|label| !label.is_empty()).collect();
    if labels.len() <= 2 {
        return labels.join(".");
    }
    let last_two = format!("{}.{}", labels[labels.len() - 2], labels[labels.len() - 1]);
    if labels.len() >= 3 && TWO_PART_SUFFIXES.binary_search(&last_two.as_str()).is_ok() {
        labels[labels.len() - 3..].join(".")
    } else {
        labels[labels.len() - 2..].join(".")
    }
}

/// Comparison key of a document's canonical URL, falling back to its own URL.
/// Relative canonicals resolve against the document, as browsers do.
fn canonical_key(doc: &SourceDocument) -> String {
    let declared = doc.canonical_url.as_deref().unwrap_or("").trim();
    if declared.is_empty() {
        return normalize_canonical(&doc.url);
    }
    match url::Url::parse(&doc.url).and_then(|base| base.join(declared)) {
        Ok(resolved) => normalize_canonical(resolved.as_str()),
        Err(_) => normalize_canonical(declared),
    }
}

/// Normalizes a URL for canonical comparison: lowercase scheme/host, default
/// port and root dot dropped, query, fragment and trailing slash removed.
fn normalize_canonical(raw: &str) -> String {
    let Ok(url) = url::Url::parse(raw) else {
        return raw.trim().trim_end_matches('/').to_lowercase();
    };
    let host = url.host_str().unwrap_or("").trim_end_matches('.');
    let mut out = format!("{}://{}", url.scheme(), host.to_lowercase());
    if let Some(port) = url.port() {
        out.push_str(&format!(":{port}"));
    }
    out.push_str(url.path().trim_end_matches('/'));
    out
}

/// Whether the `merged_sources` (syndication chain) of two documents
/// reference each other.
fn merged_sources_overlap(a: &SourceDocument, b: &SourceDocument) -> bool {
    references(a, b) || references(b, a)
}

/// Whether a `merged_sources` entry of `from` names `to`. Entries are a URL,
/// a document id, or `title | URL`. Whole values are compared, because a
/// substring test links every document with a short id or an empty URL.
fn references(from: &SourceDocument, to: &SourceDocument) -> bool {
    from.merged_sources
        .iter()
        .take(MAX_MERGED_SOURCES)
        .any(|entry| {
            let target = entry.rsplit_once(" | ").map_or(entry.as_str(), |(_, u)| u);
            let target = target.trim();
            !target.is_empty() && (target == to.id || same_url(target, &to.url))
        })
}

/// URL equality ignoring the fragment.
fn same_url(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(mut a), Ok(mut b)) => {
            a.set_fragment(None);
            b.set_fragment(None);
            a == b
        }
        _ => a == b.trim(),
    }
}

/// Sorted, distinct 4-grams of the normalized (lowercased, alphanumeric-only)
/// text, each packed losslessly into an integer.
fn shingles(text: &str) -> Vec<u128> {
    let chars: Vec<char> = text
        .chars()
        .flat_map(char::to_lowercase)
        .filter(|c| c.is_alphanumeric())
        .take(SHINGLE_TEXT_LIMIT)
        .collect();
    if chars.is_empty() {
        return Vec::new();
    }
    // A `char` needs 21 bits, so four of them fit.
    let pack = |window: &[char]| {
        window
            .iter()
            .fold(0u128, |key, c| (key << 21) | u128::from(u32::from(*c)))
    };
    let mut shingles: Vec<u128> = chars
        .windows(SHINGLE_SIZE.min(chars.len()))
        .map(pack)
        .collect();
    shingles.sort_unstable();
    shingles.dedup();
    shingles
}

/// Whether the Dice coefficient of two sorted shingle sets reaches
/// [`NEAR_DUPLICATE_DICE`]; never for an empty set.
fn near_duplicate(a: &[u128], b: &[u128]) -> bool {
    let total = (a.len() + b.len()) as f64;
    let dice = |shared: usize| 2.0 * shared as f64 / total;
    if a.is_empty() || b.is_empty() || dice(a.len().min(b.len())) < NEAR_DUPLICATE_DICE {
        return false;
    }
    let (mut i, mut j, mut shared) = (0, 0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                shared += 1;
                i += 1;
                j += 1;
            }
        }
    }
    dice(shared) >= NEAR_DUPLICATE_DICE
}

/// Common two-part public suffixes (keep sorted for binary_search). Without
/// this list `news.example.co.jp` would wrongly collapse to `co.jp`.
const TWO_PART_SUFFIXES: &[&str] = &[
    "ac.cn", "ac.il", "ac.jp", "ac.kr", "ac.th", "ac.uk", "ac.za", "co.il", "co.in", "co.jp",
    "co.kr", "co.nz", "co.th", "co.uk", "co.za", "com.ar", "com.au", "com.br", "com.cn", "com.co",
    "com.eg", "com.hk", "com.mx", "com.my", "com.ph", "com.pk", "com.pl", "com.ru", "com.sa",
    "com.sg", "com.tr", "com.tw", "com.ua", "com.vn", "edu.au", "edu.cn", "edu.tw", "firm.in",
    "gen.in", "go.jp", "gov.au", "gov.br", "gov.cn", "gov.in", "gov.ru", "gov.uk", "in.th",
    "ne.jp", "net.au", "net.br", "net.cn", "net.in", "net.ru", "net.tw", "net.uk", "net.vn",
    "or.id", "or.jp", "or.kr", "or.th", "org.au", "org.br", "org.cn", "org.in", "org.ru", "org.tw",
    "org.uk", "org.vn", "web.id",
];
