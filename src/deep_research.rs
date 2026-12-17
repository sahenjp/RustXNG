//! Compatibility entry points of the original deep research module; the
//! implementation lives in [`crate::research`].

use std::time::Duration;

use crate::aggregator::Searcher;
use crate::mcp::PayloadTokenizer;
use crate::research::{CancelToken, EventSink, MAX_REQUESTS, ResearchOptions, execute};

pub use crate::research::planner::LLMClient;
pub use crate::research::{ResearchReport, ResearchSource};

#[cfg(test)]
use crate::research::planner::{fallback_queries, parse_string_array};

impl Searcher {
    /// Runs a single-stage research pass for one question.
    ///
    /// The run is bounded by `research.deadline` and returns what it gathered
    /// when that expires.
    pub async fn research(
        &self,
        question: &str,
        max_queries: usize,
        max_sources: usize,
    ) -> ResearchReport {
        let options = ResearchOptions {
            question: question.to_string(),
            queries: None,
            max_queries: max_queries.max(1),
            max_sources: max_sources.max(1),
            depth: 1,
            timeout: Duration::from_secs(self.settings.research.deadline.max(1)),
            max_requests: MAX_REQUESTS.max(max_queries.saturating_add(max_sources)),
            tokenizer: PayloadTokenizer::Cl100kBase,
            max_tokens: None,
            include_evidence: false,
        };
        execute(self, &options, CancelToken::never(), EventSink::none()).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{EngineConfig, Settings};

    #[test]
    fn parses_json_array_from_llm_reply() {
        let items = parse_string_array("[\"rust async\", \"tokio runtime\"]", 5);
        assert_eq!(
            items,
            vec!["rust async".to_string(), "tokio runtime".to_string()]
        );
    }

    #[test]
    fn parses_array_wrapped_in_prose_and_fences() {
        let text = "Here you go:\n```json\n[\"a\", \"b\"]\n```";
        let items = parse_string_array(text, 5);
        assert_eq!(items, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn parses_entries_containing_commas() {
        let items = parse_string_array(
            "[\"Paris, Texas population\", \"Austin, Texas weather\"]",
            5,
        );
        assert_eq!(
            items,
            vec![
                "Paris, Texas population".to_string(),
                "Austin, Texas weather".to_string()
            ]
        );
    }

    #[test]
    fn parses_escaped_quotes_in_entries() {
        let items = parse_string_array("[\"Paris, Texas population\", \"a\\\"b\"]", 5);
        assert_eq!(
            items,
            vec!["Paris, Texas population".to_string(), "a\"b".to_string()]
        );
    }

    #[test]
    fn rejects_invalid_json() {
        let items = parse_string_array("[rust async, tokio runtime]", 3);
        assert!(items.is_empty());
    }

    #[test]
    fn rejects_a_reply_without_an_array() {
        let items = parse_string_array("just some prose", 3);
        assert!(items.is_empty());
    }

    /// An LLM at `base_url`, which also backs the one engine: an engine-free
    /// instance never calls its LLM.
    fn llm_settings(base_url: String) -> Settings {
        let mut settings = Settings::defaults();
        let mut engine = EngineConfig::new("mwmbl", "mwmbl", "mwm", &["general"]);
        engine.base_url = Some(base_url.clone());
        settings.engines = vec![engine];
        settings.search.local_index_path.clear();
        settings.search.wikipedia_index_path.clear();
        settings.research.enabled = true;
        settings.research.base_url = base_url;
        settings.research.api_key = "test-key".into();
        settings
    }

    #[tokio::test]
    async fn invalid_plans_fall_back_to_the_original_question() {
        use axum::{Json, Router, routing::post};

        for reply in [
            "[rust async, tokio runtime]",
            "just some prose",
            "[]",
            r#"["", "  "]"#,
        ] {
            let app = Router::new().route(
                "/chat/completions",
                post(move || async move {
                    Json(serde_json::json!({
                        "choices": [{"message": {"content": reply}}]
                    }))
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let searcher = Searcher::new(llm_settings(base_url)).unwrap();

            let report = searcher.research("Rust ownership", 3, 5).await;
            server.abort();

            assert_eq!(
                report.queries,
                [
                    "Rust ownership",
                    "Rust ownership overview",
                    "Rust ownership best practices"
                ],
                "{reply}"
            );
            assert_eq!(report.report.as_deref(), Some(reply));
            assert!(report.llm_used);
        }
    }

    #[tokio::test]
    async fn failed_llm_calls_do_not_count_as_used() {
        let app = axum::Router::new().route(
            "/chat/completions",
            axum::routing::post(|| async {
                (
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(serde_json::json!({"error": {"message": "failed"}})),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let report = Searcher::new(llm_settings(base_url))
            .unwrap()
            .research("Rust", 2, 5)
            .await;
        server.abort();
        assert!(!report.llm_used);
        assert!(report.report.is_none());
        // Two searches plus the failed planning and synthesis calls.
        assert_eq!(report.budget_usage.requests_used, 4);
    }

    #[test]
    fn fallback_queries_use_the_question_script() {
        assert_eq!(
            fallback_queries("검색", 4),
            ["검색", "검색 개요", "검색 모범 사례", "검색 예시"]
        );
        assert_eq!(
            fallback_queries("検索", 4),
            ["検索", "検索 概要", "検索 ベストプラクティス", "検索 例"]
        );
        assert_eq!(fallback_queries("かな", 2), ["かな", "かな 概要"]);
    }

    #[test]
    fn fallback_queries_expand_the_question() {
        let queries = fallback_queries("rust async", 5);
        assert!(queries.len() >= 2);
        assert_eq!(queries[0], "rust async");
        assert!(queries.iter().any(|q| q.contains("overview")));
    }

    #[test]
    fn fallback_queries_respect_max() {
        let queries = fallback_queries("q", 2);
        assert!(queries.len() <= 2);
    }
}
