//! Research API: staged multi-query search, page reading, extraction and
//! site mapping under shared time, request and token budgets.
//!
//! Every stage is deterministic and works without an LLM. A configured LLM
//! only adds query planning and a synthesised report with `[n]` citations.
//!
//! - Depth 1 searches several queries and reads the top pages as text.
//! - Depth 2 adds structured extraction and follow-up queries.
//! - Depth 3 adds site maps and a few same-origin pages of the top sites.
//!
//! A spent budget or a cancellation never discards work: the report carries
//! available results with its `status` and `stop_reason`.

pub mod budget;
pub mod executor;
pub mod planner;
pub mod stream;

use std::time::Duration;

use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

pub(crate) use budget::report_json;
pub use budget::{CancelHandle, CancelToken, ResearchBudget, StopReason};
pub use executor::execute;
pub(crate) use executor::execute_with_progress;
pub use stream::{EventSink, ResearchEvent, ResearchStream, StageState};

use crate::evidence::{CitationCheck, EvidenceBundle};
use crate::mcp::PayloadTokenizer;
use crate::query::MAX_QUERY_CHARS;
use crate::settings::{MAX_RESEARCH_DEADLINE, ResearchSettings};

pub const MAX_QUERIES: usize = 10;
pub const MAX_SOURCES: usize = 50;
pub const MAX_DEPTH: u8 = 3;
/// Ceiling, and default, of `max_requests`.
pub const MAX_REQUESTS: usize = 60;
/// Smallest accepted `max_tokens`: an empty report envelope needs this much.
pub const MIN_TOKENS: usize = 256;
pub const MAX_TOKENS: usize = 64_000;

/// How far a research run got.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ResearchStatus {
    #[default]
    Complete,
    /// A budget cut the run or its output short; see `stop_reason`.
    Partial,
    Cancelled,
}

/// One source gathered during research.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ResearchSource {
    pub url: String,
    pub title: String,
    /// Page text or the search snippet if the page had no readable body.
    pub content: String,
    /// Which sub-query produced this source.
    pub query: String,
    /// Id used by `evidence`: `s1` is the source cited as `[1]`.
    #[serde(default)]
    pub source_id: String,
    /// The stage that discovered the source (1-3).
    #[serde(default)]
    pub stage: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
    /// When the page itself was read; absent for a snippet-only source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<String>,
}

/// What a run spent against its budgets.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BudgetUsage {
    pub elapsed_ms: u64,
    /// Searches, page reads, site maps and LLM calls started. Internal engine
    /// fan-out, redirects and robots.txt or sitemap fetches share that charge.
    pub requests_used: usize,
    pub max_requests: usize,
    /// Tokens of this report serialised as compact JSON.
    pub tokens_used: usize,
    pub max_tokens: Option<usize>,
    pub budget_exhausted: bool,
}

/// The result of a research run.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct ResearchReport {
    pub question: String,
    /// Sub-queries that were searched, follow-ups included.
    pub queries: Vec<String>,
    /// Deduplicated sources, best first.
    pub sources: Vec<ResearchSource>,
    /// Markdown synthesis with [n] citations, when available.
    pub report: Option<String>,
    /// Whether an LLM was used for planning / synthesis.
    pub llm_used: bool,
    pub elapsed_ms: u64,
    #[serde(default)]
    pub status: ResearchStatus,
    /// Whether a budget or a cancellation left something out.
    #[serde(default)]
    pub truncated: bool,
    /// `timeout`, `request_budget`, `token_budget` or `cancelled`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub depth: u8,
    #[serde(default)]
    pub stages_completed: u8,
    #[serde(default)]
    pub budget_usage: BudgetUsage,
    /// Structured records of the read pages (depth 2 and up).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extracted_records: Vec<serde_json::Value>,
    /// URLs the top sites declare, most relevant first (depth 3).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mapped_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<EvidenceBundle>,
    /// Checks of the `[n]` citations in `report`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub citation_checks: Vec<CitationCheck>,
}

/// Whether a run timed out before gathering anything, which is an error
/// rather than a partial report.
pub(crate) fn timed_out_empty(report: &ResearchReport, has_progress: bool) -> bool {
    !has_progress && report.stop_reason.as_deref() == Some(StopReason::Timeout.as_str())
}

/// Wire format of a streamed run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum StreamFormat {
    Sse,
    Ndjson,
}

impl StreamFormat {
    pub fn parse(value: &str) -> Result<Self, String> {
        match value.trim().to_ascii_lowercase().as_str() {
            "sse" => Ok(Self::Sse),
            "ndjson" => Ok(Self::Ndjson),
            _ => Err("stream_format must be sse or ndjson".into()),
        }
    }
}

/// A research request as callers send it; omitted limits use the settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default)]
pub struct ResearchRequest {
    pub question: String,
    /// Search these queries instead of planning them.
    pub queries: Option<Vec<String>>,
    /// First-stage queries, clamped to 1-10.
    pub max_queries: Option<usize>,
    /// Sources in the report, clamped to 1-50.
    pub max_sources: Option<usize>,
    /// 1 (default), 2 or 3.
    pub depth: Option<u8>,
    /// Clamped to the server's `research.deadline`.
    pub timeout_secs: Option<u64>,
    /// Clamped to 1-60.
    pub max_requests: Option<usize>,
    /// Bound of the serialised report, 256-64000.
    pub max_tokens: Option<usize>,
    /// `cl100k_base` (default) or `o200k_base`.
    pub tokenizer: Option<String>,
    /// Defaults to true at depth 2 and up.
    pub include_evidence: Option<bool>,
    pub stream: bool,
    /// Setting a format also turns streaming on.
    pub stream_format: Option<StreamFormat>,
}

/// A validated request with every limit resolved.
#[derive(Debug, Clone)]
pub struct ResearchOptions {
    pub question: String,
    pub queries: Option<Vec<String>>,
    pub max_queries: usize,
    pub max_sources: usize,
    pub depth: u8,
    pub timeout: Duration,
    pub max_requests: usize,
    pub tokenizer: PayloadTokenizer,
    pub max_tokens: Option<usize>,
    pub include_evidence: bool,
}

impl ResearchRequest {
    /// Validates the request and applies the configured defaults and caps.
    pub fn resolve(&self, settings: &ResearchSettings) -> Result<ResearchOptions, String> {
        if self.question.trim().is_empty() {
            return Err("missing question".into());
        }
        check_query_length(&self.question)?;
        let depth = self.depth.unwrap_or(1);
        if !(1..=MAX_DEPTH).contains(&depth) {
            return Err(format!("depth must be between 1 and {MAX_DEPTH}"));
        }
        let max_queries = self
            .max_queries
            .unwrap_or(settings.max_queries)
            .clamp(1, MAX_QUERIES);
        let queries = match &self.queries {
            Some(queries) => {
                for query in queries {
                    check_query_length(query)?;
                }
                Some(planner::distinct_queries(queries.clone(), max_queries))
                    .filter(|queries| !queries.is_empty())
            }
            None => None,
        };
        let tokenizer = match self.tokenizer.as_deref().map(str::trim) {
            None | Some("" | "cl100k_base") => PayloadTokenizer::Cl100kBase,
            Some("o200k_base") => PayloadTokenizer::O200kBase,
            Some(_) => return Err("tokenizer must be cl100k_base or o200k_base".into()),
        };
        if let Some(max_tokens) = self.max_tokens
            && !(MIN_TOKENS..=MAX_TOKENS).contains(&max_tokens)
        {
            return Err(format!(
                "max_tokens must be between {MIN_TOKENS} and {MAX_TOKENS}"
            ));
        }
        let deadline = settings.deadline.clamp(1, MAX_RESEARCH_DEADLINE);
        Ok(ResearchOptions {
            question: self.question.clone(),
            queries,
            max_queries,
            max_sources: self
                .max_sources
                .unwrap_or(settings.max_sources)
                .clamp(1, MAX_SOURCES),
            depth,
            timeout: Duration::from_secs(self.timeout_secs.unwrap_or(deadline).clamp(1, deadline)),
            max_requests: self
                .max_requests
                .unwrap_or(MAX_REQUESTS)
                .clamp(1, MAX_REQUESTS),
            tokenizer,
            max_tokens: self.max_tokens,
            include_evidence: self.include_evidence.unwrap_or(depth >= 2),
        })
    }
}

pub(crate) fn check_query_length(text: &str) -> Result<(), String> {
    if text.chars().nth(MAX_QUERY_CHARS).is_some() {
        return Err(format!(
            "query is too long: the limit is {MAX_QUERY_CHARS} characters"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(request: ResearchRequest) -> Result<ResearchOptions, String> {
        ResearchRequest {
            question: "rust".into(),
            ..request
        }
        .resolve(&ResearchSettings::default())
    }

    #[test]
    fn limits_are_clamped_to_the_server_bounds() {
        let options = resolve(ResearchRequest {
            max_queries: Some(99),
            max_sources: Some(0),
            timeout_secs: Some(9_999),
            max_requests: Some(9_999),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(options.max_queries, MAX_QUERIES);
        assert_eq!(options.max_sources, 1);
        assert_eq!(options.timeout, Duration::from_secs(120));
        assert_eq!(options.max_requests, MAX_REQUESTS);
    }

    #[test]
    fn evidence_defaults_follow_the_depth() {
        let evidence = |depth, include_evidence| {
            resolve(ResearchRequest {
                depth: Some(depth),
                include_evidence,
                ..Default::default()
            })
            .unwrap()
            .include_evidence
        };
        assert!(!evidence(1, None));
        assert!(evidence(1, Some(true)));
        assert!(evidence(2, None));
        assert!(!evidence(3, Some(false)));
    }

    #[test]
    fn invalid_values_are_rejected() {
        let invalid = [
            ResearchRequest {
                depth: Some(0),
                ..Default::default()
            },
            ResearchRequest {
                depth: Some(9),
                ..Default::default()
            },
            ResearchRequest {
                tokenizer: Some("gpt".into()),
                ..Default::default()
            },
            ResearchRequest {
                max_tokens: Some(MIN_TOKENS - 1),
                ..Default::default()
            },
            ResearchRequest {
                queries: Some(vec!["x".repeat(MAX_QUERY_CHARS + 1)]),
                ..Default::default()
            },
        ];
        for request in invalid {
            assert!(resolve(request.clone()).is_err(), "{request:?}");
        }
    }

    #[test]
    fn caller_queries_are_deduplicated_and_capped() {
        let options = resolve(ResearchRequest {
            queries: Some(["a", " ", "A ", "b", "c"].map(String::from).to_vec()),
            max_queries: Some(2),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(options.queries.unwrap(), ["a", "b"]);
    }

    #[test]
    fn a_timeout_uses_progress_before_trimming() {
        let report = ResearchReport {
            stop_reason: Some("timeout".into()),
            stages_completed: 2,
            ..ResearchReport::default()
        };
        assert!(timed_out_empty(&report, false));
        assert!(!timed_out_empty(&report, true));
    }
}
