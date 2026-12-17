//! Integration tests for `rustxng::client`: a loopback axum stub of the
//! JSON API (`docs/openapi.yaml`) records every request and answers typed
//! fixtures, including chunked `text/event-stream` frames. Nothing leaves
//! the test process.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

use rustxng::aggregator::Searcher;
use rustxng::client::{
    ClientError, CrawlQuery, ExtractQuery, Freshness, MAX_EVENT_BYTES, MapQuery, ResearchQuery,
    RustXngClient, ScrapeBatchRequest, ScrapeQuery, SearchQuery,
};
use rustxng::localindex::{LocalIndex, Page};
use rustxng::settings::{Profile, Settings};
use rustxng::web::AppState;

/// One request the stub recorded, with the headers the client defaults sent.
#[derive(Debug, Clone)]
struct Seen {
    method: &'static str,
    path: &'static str,
    query: HashMap<String, String>,
    body: Value,
    authorization: Option<String>,
    user_agent: Option<String>,
    custom: Option<String>,
}

/// Shared stub state: readiness toggle plus the recorded requests.
#[derive(Clone, Default)]
struct Stub {
    ready: Arc<AtomicBool>,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Stub {
    fn record(
        &self,
        method: &'static str,
        path: &'static str,
        query: &HashMap<String, String>,
        body: Value,
        headers: &HeaderMap,
    ) {
        self.seen.lock().unwrap().push(Seen {
            method,
            path,
            query: query.clone(),
            body,
            authorization: headers
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
            user_agent: headers
                .get(header::USER_AGENT)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
            custom: headers
                .get("x-custom")
                .and_then(|value| value.to_str().ok())
                .map(str::to_string),
        });
    }

    fn last(&self) -> Seen {
        self.seen.lock().unwrap().last().unwrap().clone()
    }
}

async fn healthz() -> &'static str {
    "OK"
}

async fn readyz(State(stub): State<Stub>) -> Response {
    if stub.ready.load(Ordering::SeqCst) {
        (
            StatusCode::OK,
            Json(json!({
                "ready": true, "engines": 3, "local_index": true, "reasons": []
            })),
        )
            .into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "ready": false,
                "engines": 0,
                "local_index": false,
                "reasons": ["no search engines configured"]
            })),
        )
            .into_response()
    }
}

/// `GET /search`: a fixture in the `upstream_json` shape. The raw query
/// params ride back under `_params` so tests can read them through the
/// client's `extra` map.
async fn search(
    State(stub): State<Stub>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    stub.record("GET", "/search", &params, Value::Null, &headers);
    let q = params.get("q").cloned().unwrap_or_default();
    if q == "bad" {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "q is invalid", "error_kind": "validation"})),
        )
            .into_response();
    }
    let mut result = json!({
        "url": "https://example.com/a",
        "title": "Example",
        "content": "snippet",
        "engine": "stub",
        "engines": ["stub"],
        "positions": [1],
        "score": 2.5,
        "category": "general",
        "img_src": "",
        "thumbnail": "",
        "author": "",
        "priority": "",
        "metadata": "",
        "template": "default.html",
        "brand_new_field": {"nested": true}
    });
    if params.get("explain").is_some_and(|value| value == "1") {
        result["score_breakdown"] = json!({
            "position": 1.0, "relevance": 0.5, "agreement": 0.2, "text_match": 0.4,
            "freshness": 0.0, "spam_penalty": 0.0, "page_factor": 1.0,
            "authority": 0.1, "language": 0.0, "embedding": 0.0, "site_promotion": 0.0
        });
    }
    let mut body = json!({
        "query": q,
        "number_of_results": 1,
        "results": [result],
        "answers": [{"answer": "42"}],
        "corrections": [],
        "infoboxes": [],
        "suggestions": ["example query"],
        "unresponsive_engines": [["stub", "timeout"]],
        "suspended_engines": [{"engine": "stub", "reason": "too many errors", "seconds_remaining": 30}],
        "query_understanding": {
            "normalized": q,
            "language": "en",
            "intent": "informational",
            "intent_confidence": 2,
            "freshness": {"year": 2026},
            "terms": [{"text": "example", "weight": 0.9, "is_entity": false}],
            "entities": ["example"]
        }
    });
    body["_params"] = json!(params);
    Json(body).into_response()
}

async fn scrape(
    State(stub): State<Stub>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    stub.record("GET", "/scrape", &params, Value::Null, &headers);
    let url = params.get("url").cloned().unwrap_or_default();
    if url.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "url is required and must be an absolute http(s) URL",
                "error_kind": "validation"
            })),
        )
            .into_response();
    }
    if url.contains("rate") {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            [(header::RETRY_AFTER, "30")],
            Json(json!({"error": "rate limited", "error_kind": "validation"})),
        )
            .into_response();
    }
    let mut body = json!({
        "url": url,
        "status": "ok",
        "elapsed_ms": 12,
        "truncated": false,
        "title": "Example page",
        "description": "An example",
        "canonical": "https://example.com/a",
        "language": "en",
        "etag": "\"abc\"",
        "digest": "sha256:0123456789abcdef",
        "markdown": "# Example",
        "links": ["https://example.com/b"],
        "records": [{"id": null, "fields": {"name": "Example"}, "source": "jsonld", "path": "$.name"}],
        "fingerprint": "0123456789abcdef",
        "redirects": 1,
        "future_scrape_field": 7
    });
    body["_params"] = json!(params);
    Json(body).into_response()
}

async fn scrape_batch(
    State(stub): State<Stub>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    stub.record("POST", "/scrape", &HashMap::new(), body.clone(), &headers);
    let urls = body
        .get("urls")
        .and_then(|urls| urls.as_array())
        .cloned()
        .unwrap_or_default();
    if urls.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "urls is required", "error_kind": "validation"})),
        )
            .into_response();
    }
    let results: Vec<Value> = urls
        .iter()
        .map(|url| json!({"url": url, "status": "ok", "elapsed_ms": 3, "truncated": false, "markdown": "# page"}))
        .collect();
    Json(json!({"results": results, "elapsed_ms": 9, "_body": body})).into_response()
}

async fn crawl(
    State(stub): State<Stub>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    stub.record("GET", "/crawl", &params, Value::Null, &headers);
    let url = params.get("url").cloned().unwrap_or_default();
    if url.contains("slow") {
        return (
            StatusCode::GATEWAY_TIMEOUT,
            Json(json!({"error": "the crawl did not finish within 90s", "error_kind": "timeout"})),
        )
            .into_response();
    }
    let mut body = json!({
        "seed": url,
        "pages": [{
            "url": url,
            "depth": 0,
            "status": "ok",
            "truncated": false,
            "elapsed_ms": 5,
            "title": "Seed",
            "markdown": "# Seed",
            "fingerprint": "aabbccddeeff0011",
            "links": ["https://example.com/b"],
            "records": []
        }],
        "truncated": false,
        "elapsed_ms": 5,
        "errors": []
    });
    body["_params"] = json!(params);
    Json(body).into_response()
}

async fn map(
    State(stub): State<Stub>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    stub.record("GET", "/map", &params, Value::Null, &headers);
    let url = params.get("url").cloned().unwrap_or_default();
    let mut body = json!({
        "seed": url,
        "origin": "https://example.com",
        "used_sitemap": true,
        "truncated": false,
        "urls": [{
            "url": "https://example.com/a",
            "depth": 1,
            "source": "robots_sitemap",
            "lastmod": "2026-01-01"
        }],
        "errors": [],
        "elapsed_ms": 4
    });
    body["_params"] = json!(params);
    Json(body).into_response()
}

async fn extract(
    State(stub): State<Stub>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    stub.record("GET", "/extract", &params, Value::Null, &headers);
    let url = params.get("url").cloned().unwrap_or_default();
    let mut body = json!({
        "url": url,
        "records": [{
            "id": "r1",
            "fields": {"price": "10"},
            "source": "table",
            "path": "row 2"
        }],
        "truncated": false,
        "elapsed_ms": 6
    });
    body["_params"] = json!(params);
    Json(body).into_response()
}

/// The research report fixture, echoing the request under `_echo`.
fn report_body(q: &str, echo: Value) -> Value {
    json!({
        "question": q,
        "queries": [q, format!("{q} overview")],
        "sources": [{
            "url": "https://example.com/a",
            "title": "Example",
            "content": "text",
            "query": q
        }],
        "report": null,
        "llm_used": false,
        "elapsed_ms": 42,
        "_echo": echo
    })
}

/// A `text/event-stream` body whose frames are split mid-line and
/// mid-event, so the client must buffer across chunk boundaries.
fn sse_response() -> Response {
    let frames = [
        "event: queries\nda",
        "ta: [\"a\", \"b\"]\n\nevent: source\ndata: {\"url\": \"https://e",
        ".com/x\"}\nda",
        "ta: {\"title\": \"E\"}\n\nda",
        "ta: done\n\nevent: done\ndata: {\"report\": \"fi",
        "nal\"}\n\n",
    ];
    let chunks = frames
        .iter()
        .map(|frame| Ok::<_, std::io::Error>(Bytes::from(*frame)))
        .collect::<Vec<_>>();
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream; charset=utf-8")
        .body(Body::from_stream(futures::stream::iter(chunks)))
        .unwrap()
}

async fn research_get(
    State(stub): State<Stub>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    stub.record("GET", "/research", &params, Value::Null, &headers);
    let q = params.get("q").cloned().unwrap_or_default();
    if q == "slow" {
        return (
            StatusCode::GATEWAY_TIMEOUT,
            Json(json!({"error": "research did not finish within 120s", "error_kind": "timeout"})),
        )
            .into_response();
    }
    // `q=plain` simulates a server without streaming: plain JSON even when
    // the client asked for a stream.
    if params.get("stream").is_some_and(|value| value == "1") && q != "plain" {
        return sse_response();
    }
    Json(report_body(&q, json!(params))).into_response()
}

async fn research_post(
    State(stub): State<Stub>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    stub.record("POST", "/research", &HashMap::new(), body.clone(), &headers);
    let Some(question) = body["question"].as_str().map(str::to_string) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "missing question"})),
        )
            .into_response();
    };
    if body
        .get("stream")
        .and_then(|stream| stream.as_bool())
        .unwrap_or(false)
    {
        return sse_response();
    }
    Json(report_body(&question, body)).into_response()
}

fn app(stub: Stub) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/search", get(search))
        .route("/scrape", get(scrape).post(scrape_batch))
        .route("/crawl", get(crawl))
        .route("/map", get(map))
        .route("/extract", get(extract))
        .route("/research", get(research_get).post(research_post))
        .with_state(stub)
}

/// Serves the stub on an ephemeral loopback port and returns its base URL.
async fn spawn(stub: Stub) -> String {
    spawn_app(app(stub)).await
}

async fn spawn_app(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// Serves `/research` as an event stream made of exactly these chunks.
async fn spawn_sse(chunks: Vec<Bytes>) -> String {
    let handler = move || {
        let chunks: Vec<_> = chunks.iter().cloned().map(Ok::<_, Infallible>).collect();
        async move {
            Response::builder()
                .header(header::CONTENT_TYPE, "text/event-stream")
                .body(Body::from_stream(futures::stream::iter(chunks)))
                .unwrap()
        }
    };
    spawn_app(Router::new().route("/research", get(handler))).await
}

/// Streams the chunks through the client and returns (event, data) pairs.
async fn stream_events(chunks: Vec<Bytes>) -> Result<Vec<(String, String)>, ClientError> {
    let client = RustXngClient::new(spawn_sse(chunks).await)?;
    let events = client.research_stream(&ResearchQuery::default()).await?;
    Ok(events.into_iter().map(|e| (e.event, e.data)).collect())
}

fn event(event: &str, data: &str) -> (String, String) {
    (event.to_string(), data.to_string())
}

#[test]
fn invalid_base_urls_are_rejected() {
    for bad in [
        "not a url",
        "ftp://example.com",
        "example.com",
        "https://example.com/api?token=x",
        "https://example.com/?",
        "https://example.com/#top",
        "https://example.com/api#",
    ] {
        assert!(
            matches!(RustXngClient::new(bad), Err(ClientError::InvalidBaseUrl(_))),
            "{bad}"
        );
    }
    assert!(RustXngClient::new("http://127.0.0.1:29483").is_ok());
    assert!(RustXngClient::new("https://example.com/api").is_ok());
}

#[tokio::test]
async fn healthz_and_readyz() {
    let stub = Stub::default();
    stub.ready.store(true, Ordering::SeqCst);
    let base = spawn(stub.clone()).await;
    let client = RustXngClient::new(&base).unwrap();

    assert!(client.healthz().await.unwrap());
    let ready = client.readyz().await.unwrap();
    assert!(ready.ready);
    assert_eq!(ready.engines, 3);
    assert!(ready.local_index);
    assert!(ready.reasons.is_empty());

    // A 503 still carries the readiness JSON and decodes as ready: false.
    stub.ready.store(false, Ordering::SeqCst);
    let not_ready = client.readyz().await.unwrap();
    assert!(!not_ready.ready);
    assert_eq!(not_ready.reasons, ["no search engines configured"]);
}

#[tokio::test]
async fn search_decodes_response_and_sends_params_and_headers() {
    let stub = Stub::default();
    let base = spawn(stub.clone()).await;
    let client = RustXngClient::builder(&base)
        .timeout(Duration::from_secs(10))
        .bearer_token("secret")
        .user_agent("rustxng-test/0.7")
        .header("x-custom", "yes")
        .build()
        .unwrap();

    let response = client
        .search(&SearchQuery {
            q: "rust async".into(),
            categories: Some(vec!["general".into(), "images".into()]),
            engines: Some(vec!["stub".into()]),
            language: Some("en".into()),
            pageno: Some(2),
            time_range: Some("week".into()),
            safesearch: Some(1),
            explain: Some(true),
            mode: Some("local_first".into()),
            include_evidence: Some(true),
            tokenizer: Some("cl100k_base".into()),
            max_tokens: Some(512),
            include_raw_content: Some(true),
        })
        .await
        .unwrap();

    assert_eq!(response.query, "rust async");
    assert_eq!(response.number_of_results, Some(1));
    let result = &response.results[0];
    assert_eq!(result.url, "https://example.com/a");
    assert_eq!(result.title, "Example");
    assert_eq!(result.score, 2.5);
    assert_eq!(result.positions, vec![1]);
    assert_eq!(result.engines, ["stub"]);
    let breakdown = result.score_breakdown.as_ref().unwrap();
    assert_eq!(breakdown.position, 1.0);
    assert_eq!(breakdown.authority, 0.1);
    // Unknown server fields survive in `extra`.
    assert_eq!(result.extra["brand_new_field"]["nested"], true);
    assert_eq!(response.extra["_params"]["mode"], "local_first");
    assert_eq!(response.answers[0].answer, "42");
    assert_eq!(
        response.unresponsive_engines,
        vec![("stub".to_string(), "timeout".to_string())]
    );
    assert_eq!(response.suspended_engines[0].engine, "stub");
    assert_eq!(response.suspended_engines[0].seconds_remaining, 30);
    let understanding = response.query_understanding.as_ref().unwrap();
    assert_eq!(understanding.intent, "informational");
    assert_eq!(understanding.intent_confidence, 2);
    assert_eq!(understanding.freshness, Freshness::Year { year: 2026 });
    assert_eq!(understanding.terms[0].text, "example");

    let seen = stub.last();
    assert_eq!(seen.method, "GET");
    assert_eq!(seen.path, "/search");
    assert_eq!(seen.query["q"], "rust async");
    assert_eq!(seen.query["format"], "json");
    assert_eq!(seen.query["categories"], "general,images");
    assert_eq!(seen.query["engines"], "stub");
    assert_eq!(seen.query["language"], "en");
    assert_eq!(seen.query["pageno"], "2");
    assert_eq!(seen.query["time_range"], "week");
    assert_eq!(seen.query["safesearch"], "1");
    assert_eq!(seen.query["explain"], "1");
    assert_eq!(seen.query["mode"], "local_first");
    assert_eq!(seen.query["include_evidence"], "1");
    assert_eq!(seen.query["tokenizer"], "cl100k_base");
    assert_eq!(seen.query["max_tokens"], "512");
    assert_eq!(seen.query["include_raw_content"], "1");
    // Builder headers reached the server on the request.
    assert_eq!(seen.authorization.as_deref(), Some("Bearer secret"));
    assert_eq!(seen.user_agent.as_deref(), Some("rustxng-test/0.7"));
    assert_eq!(seen.custom.as_deref(), Some("yes"));
}

#[tokio::test]
async fn search_without_explain_sends_no_flag_and_decodes_no_breakdown() {
    let stub = Stub::default();
    let base = spawn(stub.clone()).await;
    let client = RustXngClient::new(&base).unwrap();

    let response = client
        .search(&SearchQuery {
            q: "plain".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(response.results[0].score_breakdown.is_none());
    let seen = stub.last();
    assert!(!seen.query.contains_key("explain"));
    assert!(!seen.query.contains_key("mode"));
}

#[tokio::test]
async fn scrape_and_scrape_batch() {
    let stub = Stub::default();
    let base = spawn(stub.clone()).await;
    let client = RustXngClient::new(&base).unwrap();

    let result = client
        .scrape(&ScrapeQuery {
            url: "https://example.com/a".into(),
            formats: Some(vec!["markdown".into(), "links".into()]),
            max_chars: Some(100),
            include_fingerprint: Some(true),
            accept_language: Some("ja,en;q=0.8".into()),
            if_modified_since: Some("Wed, 01 Jan 2026 00:00:00 GMT".into()),
            if_none_match: Some("\"abc\"".into()),
        })
        .await
        .unwrap();
    assert_eq!(result.status, "ok");
    assert_eq!(result.title.as_deref(), Some("Example page"));
    assert_eq!(result.redirects, 1);
    assert_eq!(result.markdown.as_deref(), Some("# Example"));
    assert_eq!(
        result.links.as_deref(),
        Some(&["https://example.com/b".to_string()][..])
    );
    let record = &result.records.as_ref().unwrap()[0];
    assert_eq!(record.id, None);
    assert_eq!(record.fields["name"], "Example");
    assert_eq!(record.source, "jsonld");
    assert_eq!(result.fingerprint.as_deref(), Some("0123456789abcdef"));
    assert_eq!(result.extra["future_scrape_field"], 7);

    let seen = stub.last();
    assert_eq!(seen.method, "GET");
    assert_eq!(seen.query["url"], "https://example.com/a");
    assert_eq!(seen.query["formats"], "markdown,links");
    assert_eq!(seen.query["max_chars"], "100");
    assert_eq!(seen.query["include_fingerprint"], "1");
    assert_eq!(seen.query["accept_language"], "ja,en;q=0.8");
    assert_eq!(
        seen.query["if_modified_since"],
        "Wed, 01 Jan 2026 00:00:00 GMT"
    );
    assert_eq!(seen.query["if_none_match"], "\"abc\"");

    let batch = client
        .scrape_batch(&ScrapeBatchRequest {
            urls: vec![
                "https://example.com/a".into(),
                "https://example.com/b".into(),
            ],
            formats: Some(vec!["markdown".into()]),
            max_chars: Some(50),
            include_fingerprint: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(batch.results.len(), 2);
    assert_eq!(batch.results[0].url, "https://example.com/a");
    assert_eq!(batch.results[1].url, "https://example.com/b");
    assert_eq!(batch.results[1].status, "ok");
    assert_eq!(batch.elapsed_ms, 9);

    let seen = stub.last();
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.path, "/scrape");
    assert_eq!(seen.body["urls"].as_array().unwrap().len(), 2);
    assert_eq!(seen.body["formats"], json!(["markdown"]));
    assert_eq!(seen.body["max_chars"], 50);
    assert_eq!(seen.body["include_fingerprint"], true);
}

#[tokio::test]
async fn crawl_map_and_extract() {
    let stub = Stub::default();
    let base = spawn(stub.clone()).await;
    let client = RustXngClient::new(&base).unwrap();

    let crawl = client
        .crawl(&CrawlQuery {
            url: "https://example.com/".into(),
            limit: Some(5),
            depth: Some(2),
            max_chars: Some(500),
            include_links: Some(true),
            include_records: Some(true),
            include_paths: Some(vec!["^/docs".into()]),
            exclude_paths: Some(vec!["/admin".into()]),
            include_sitemap: Some(true),
            accept_language: Some("en".into()),
        })
        .await
        .unwrap();
    assert_eq!(crawl.seed, "https://example.com/");
    assert_eq!(crawl.pages.len(), 1);
    assert_eq!(crawl.pages[0].status, "ok");
    assert_eq!(crawl.pages[0].depth, 0);
    assert_eq!(
        crawl.pages[0].fingerprint.as_deref(),
        Some("aabbccddeeff0011")
    );
    assert!(!crawl.truncated);
    let seen = stub.last();
    assert_eq!(seen.query["limit"], "5");
    assert_eq!(seen.query["depth"], "2");
    assert_eq!(seen.query["max_chars"], "500");
    assert_eq!(seen.query["include_links"], "1");
    assert_eq!(seen.query["include_records"], "1");
    assert_eq!(seen.query["include_paths"], "^/docs");
    assert_eq!(seen.query["exclude_paths"], "/admin");
    assert_eq!(seen.query["include_sitemap"], "1");

    let map = client
        .map(&MapQuery {
            url: "https://example.com/".into(),
            limit: Some(10),
        })
        .await
        .unwrap();
    assert!(map.used_sitemap);
    assert_eq!(map.urls[0].url, "https://example.com/a");
    assert_eq!(map.urls[0].source, "robots_sitemap");
    assert_eq!(map.urls[0].depth, 1);
    assert_eq!(map.urls[0].lastmod.as_deref(), Some("2026-01-01"));
    assert_eq!(stub.last().query["limit"], "10");

    let extract = client
        .extract(&ExtractQuery {
            url: "https://example.com/a".into(),
            limit: Some(3),
            accept_language: Some("en".into()),
        })
        .await
        .unwrap();
    assert_eq!(extract.url, "https://example.com/a");
    assert_eq!(extract.records[0].id.as_deref(), Some("r1"));
    assert_eq!(extract.records[0].fields["price"], "10");
    assert_eq!(extract.records[0].source, "table");
    assert_eq!(extract.records[0].path, "row 2");
    assert_eq!(stub.last().query["accept_language"], "en");
}

#[tokio::test]
async fn research_get_for_basic_and_post_for_extended() {
    let stub = Stub::default();
    let base = spawn(stub.clone()).await;
    let client = RustXngClient::new(&base).unwrap();

    let report = client
        .research(&ResearchQuery {
            q: "rust async".into(),
            max_queries: Some(3),
            max_sources: Some(10),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(report.question, "rust async");
    assert_eq!(report.queries.len(), 2);
    assert_eq!(report.sources[0].url, "https://example.com/a");
    assert_eq!(report.sources[0].query, "rust async");
    assert!(!report.llm_used);
    assert_eq!(report.report, None);
    let seen = stub.last();
    assert_eq!(seen.method, "GET");
    assert_eq!(seen.query["q"], "rust async");
    assert_eq!(seen.query["max_queries"], "3");
    assert_eq!(seen.query["max_sources"], "10");

    let report = client
        .research(&ResearchQuery {
            q: "rust async".into(),
            depth: Some(2),
            queries: Some(vec!["rust async".into(), "tokio runtime".into()]),
            max_requests: Some(20),
            timeout_secs: Some(60),
            max_tokens: Some(4096),
            tokenizer: Some("o200k_base".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(report.question, "rust async");
    let seen = stub.last();
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.path, "/research");
    assert_eq!(seen.body["question"], "rust async");
    assert!(seen.body.get("q").is_none());
    assert_eq!(seen.body["depth"], 2);
    assert_eq!(seen.body["queries"].as_array().unwrap().len(), 2);
    assert_eq!(seen.body["max_requests"], 20);
    assert_eq!(seen.body["timeout_secs"], 60);
    assert_eq!(seen.body["max_tokens"], 4096);
    assert_eq!(seen.body["tokenizer"], "o200k_base");
    assert_eq!(seen.body["stream"], false);
}

/// The real server over a local index, so requests and answers cannot drift
/// from a hand-written stub.
async fn spawn_server(index: &std::path::Path) -> String {
    let writer = LocalIndex::open_for_write(index).unwrap();
    writer
        .add(&Page {
            url: "https://docs.example/ownership",
            title: "Rust ownership",
            body: "Rust ownership gives every value exactly one owner.",
            lang: "en",
            snippet: "Rust ownership gives every value exactly one owner.",
        })
        .unwrap();
    writer.commit().unwrap();
    let mut settings = Settings::load_profile(None, Profile::Clean).unwrap();
    settings.search.local_index_path = index.display().to_string();
    settings.search.wikipedia_index_path = String::new();
    settings.server.secret_key = "test".into();
    let state = AppState::new(Searcher::new(settings).unwrap());
    spawn_app(rustxng::web::router(state)).await
}

#[tokio::test]
async fn research_round_trips_through_the_real_router() {
    let directory = tempfile::tempdir().unwrap();
    let client = RustXngClient::new(spawn_server(directory.path()).await).unwrap();
    let basic = ResearchQuery {
        q: "rust ownership".into(),
        ..Default::default()
    };
    let extended = ResearchQuery {
        depth: Some(2),
        ..basic.clone()
    };

    for (query, depth) in [(&basic, 1), (&extended, 2)] {
        let report = client.research(query).await.unwrap();
        assert_eq!(report.question, "rust ownership");
        assert_eq!(report.sources[0].url, "https://docs.example/ownership");
        assert_eq!(report.extra["depth"], depth);
        assert_eq!(report.extra["status"], "complete");

        let events = client.research_stream(query).await.unwrap();
        let names: Vec<&str> = events.iter().map(|event| event.event.as_str()).collect();
        assert_eq!(names.first(), Some(&"stage"), "{names:?}");
        assert!(names.contains(&"source"), "{names:?}");
        let done = events.last().unwrap();
        assert_eq!(done.event, "done");
        let report = &done.json().unwrap()["report"];
        assert_eq!(report["question"], "rust ownership");
        assert_eq!(report["depth"], depth);
        assert_eq!(
            report["sources"][0]["url"],
            "https://docs.example/ownership"
        );
    }
}

#[tokio::test]
async fn error_statuses_map_to_api_error() {
    let stub = Stub::default();
    let base = spawn(stub.clone()).await;
    let client = RustXngClient::new(&base).unwrap();

    // 400 with the JSON error envelope.
    let err = client
        .search(&SearchQuery {
            q: "bad".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    match err {
        ClientError::Api {
            status,
            message,
            body,
            retry_after,
        } => {
            assert_eq!(status, 400);
            assert_eq!(message, "q is invalid");
            assert!(body.contains("validation"));
            assert_eq!(retry_after, None);
        }
        other => panic!("expected ClientError::Api, got {other:?}"),
    }

    // 400 when the scrape URL is missing.
    let err = client.scrape(&ScrapeQuery::default()).await.unwrap_err();
    assert!(matches!(err, ClientError::Api { status: 400, .. }));

    // 429 carries the numeric Retry-After header.
    let err = client
        .scrape(&ScrapeQuery {
            url: "https://example.com/rate-limited".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    match err {
        ClientError::Api {
            status,
            retry_after,
            message,
            ..
        } => {
            assert_eq!(status, 429);
            assert_eq!(retry_after, Some(30));
            assert_eq!(message, "rate limited");
        }
        other => panic!("expected ClientError::Api, got {other:?}"),
    }

    // 504 on a research deadline.
    let err = client
        .research(&ResearchQuery {
            q: "slow".into(),
            ..Default::default()
        })
        .await
        .unwrap_err();
    match err {
        ClientError::Api {
            status, message, ..
        } => {
            assert_eq!(status, 504);
            assert!(message.contains("did not finish"));
        }
        other => panic!("expected ClientError::Api, got {other:?}"),
    }
}

#[tokio::test]
async fn research_stream_parses_sse_across_chunks_and_falls_back_to_json() {
    let stub = Stub::default();
    let base = spawn(stub.clone()).await;
    let client = RustXngClient::new(&base).unwrap();

    // GET stream: frames arrive split mid-line and mid-event.
    let events = client
        .research_stream(&ResearchQuery {
            q: "rust async".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(events.len(), 4);
    assert_eq!(events[0].event, "queries");
    assert_eq!(events[0].json().unwrap(), json!(["a", "b"]));
    assert_eq!(events[1].event, "source");
    // Multi-line `data:` fields join with `\n`.
    assert_eq!(
        events[1].data,
        "{\"url\": \"https://e.com/x\"}\n{\"title\": \"E\"}"
    );
    assert_eq!(events[2].event, "message");
    assert_eq!(events[2].data, "done");
    assert_eq!(events[3].event, "done");
    assert_eq!(events[3].json().unwrap(), json!({"report": "final"}));
    let seen = stub.last();
    assert_eq!(seen.method, "GET");
    assert_eq!(seen.query["stream"], "1");

    // The incremental callback variant sees the same events.
    let mut via_callback = Vec::new();
    client
        .research_stream_each(
            &ResearchQuery {
                q: "rust async".into(),
                ..Default::default()
            },
            |event| via_callback.push(event),
        )
        .await
        .unwrap();
    assert_eq!(via_callback, events);

    // Extended fields stream over POST with a JSON body.
    let events = client
        .research_stream(&ResearchQuery {
            q: "rust async".into(),
            depth: Some(2),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(events.len(), 4);
    let seen = stub.last();
    assert_eq!(seen.method, "POST");
    assert_eq!(seen.body["question"], "rust async");
    assert!(seen.body.get("q").is_none());
    assert_eq!(seen.body["stream"], true);
    assert_eq!(seen.body["depth"], 2);

    // A server without streaming answers plain JSON: one `done` event.
    let events = client
        .research_stream(&ResearchQuery {
            q: "plain".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].event, "done");
    let report: Value = serde_json::from_str(&events[0].data).unwrap();
    assert_eq!(report["question"], "plain");
}

#[tokio::test]
async fn builder_accepts_a_custom_http_client_and_path_prefix() {
    let stub = Stub::default();
    let base = spawn(stub.clone()).await;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let client = RustXngClient::builder(&base)
        .http_client(http)
        .build()
        .unwrap();
    assert!(client.healthz().await.unwrap());
    assert_eq!(client.base_url().as_str(), format!("{base}/"));

    // A base URL with a path prefix keeps the prefix when joining paths.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let nested = stub.clone();
    tokio::spawn(async move {
        axum::serve(listener, Router::new().nest("/api", app(nested)))
            .await
            .unwrap()
    });
    let client = RustXngClient::new(format!("http://{addr}/api")).unwrap();
    assert!(client.healthz().await.unwrap());
    let response = client
        .search(&SearchQuery {
            q: "hi".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(response.query, "hi");
    assert_eq!(stub.last().path, "/search");
}

#[tokio::test]
async fn redirects_are_never_followed_with_auth_headers() {
    let victim = Stub::default();
    let target = spawn(victim.clone()).await;
    for status in [StatusCode::FOUND, StatusCode::TEMPORARY_REDIRECT] {
        let location = target.clone();
        let redirect = move |uri: axum::http::Uri| async move {
            (status, [(header::LOCATION, format!("{location}{uri}"))])
        };
        let base = spawn_app(Router::new().fallback(redirect)).await;
        let client = RustXngClient::builder(&base)
            .bearer_token("secret")
            .header("x-custom", "api-key")
            .build()
            .unwrap();

        let search = client.search(&SearchQuery::default()).await.unwrap_err();
        let batch = client
            .scrape_batch(&ScrapeBatchRequest::default())
            .await
            .unwrap_err();
        let stream = client
            .research_stream(&ResearchQuery::default())
            .await
            .unwrap_err();
        for err in [search, batch, stream] {
            match err {
                ClientError::Api { status: code, .. } => assert_eq!(code, status.as_u16()),
                other => panic!("expected ClientError::Api, got {other:?}"),
            }
        }
    }
    assert!(victim.seen.lock().unwrap().is_empty());
}

#[test]
fn debug_output_hides_the_bearer_token() {
    let client = RustXngClient::builder("https://example.com")
        .bearer_token("top-secret")
        .build()
        .unwrap();
    assert!(!format!("{client:?}").contains("top-secret"));
}

#[tokio::test]
async fn sse_line_endings_are_equivalent_at_any_chunk_split() {
    let expected = vec![event("queries", "a\nb"), event("message", "c")];
    for eol in ["\n", "\r", "\r\n"] {
        let body = [
            "event: queries",
            "data: a",
            "data: b",
            "",
            "data: c",
            "",
            "",
        ]
        .join(eol);
        for size in [1, 2, 3, body.len()] {
            let chunks = body
                .as_bytes()
                .chunks(size)
                .map(Bytes::copy_from_slice)
                .collect();
            let events = stream_events(chunks).await.unwrap();
            assert_eq!(events, expected, "eol {eol:?}, chunk size {size}");
        }
    }
}

#[tokio::test]
async fn sse_blank_lines_reset_state_and_need_data_to_dispatch() {
    let one = |body: &'static str| vec![Bytes::from_static(body.as_bytes())];

    // An event name without data is dropped and does not leak into the next event.
    let events = stream_events(one("\n\nevent: ping\n\n\ndata: x\n\n\n\n")).await;
    assert_eq!(events.unwrap(), vec![event("message", "x")]);

    // Neither comments nor a dangling event name produce an event at EOF.
    let events = stream_events(one(": hi\n\ndata: x\n\n: bye\nevent: done")).await;
    assert_eq!(events.unwrap(), vec![event("message", "x")]);

    // An empty data line still counts as data.
    let events = stream_events(one("event: done\ndata:\n\n")).await;
    assert_eq!(events.unwrap(), vec![event("done", "")]);

    // A trailing event without its blank line is kept; a BOM is skipped.
    let events = stream_events(one("\u{feff}event: done\ndata: 日本")).await;
    assert_eq!(events.unwrap(), vec![event("done", "日本")]);
}

#[tokio::test]
async fn oversized_sse_events_are_rejected() {
    let mebibyte = Bytes::from(vec![b'x'; 1024 * 1024]);
    let newline = Bytes::from_static(b"\ndata: ");

    let mut endless_line = vec![Bytes::from_static(b"data: ")];
    endless_line.extend(vec![mebibyte.clone(); 5]);
    let mut endless_event = vec![Bytes::from_static(b"data: ")];
    for _ in 0..5 {
        endless_event.extend([mebibyte.clone(), newline.clone()]);
    }
    for chunks in [endless_line, endless_event] {
        let err = stream_events(chunks).await.unwrap_err();
        assert!(matches!(err, ClientError::Stream(_)), "{err:?}");
    }

    // The cap is per event: a longer stream of smaller events is fine.
    let mut many = Vec::new();
    for _ in 0..6 {
        many.extend([
            Bytes::from_static(b"data: "),
            mebibyte.clone(),
            Bytes::from_static(b"\n\n"),
        ]);
    }
    let events = stream_events(many).await.unwrap();
    assert_eq!(events.len(), 6);
    assert!(events.iter().map(|e| e.1.len()).sum::<usize>() > MAX_EVENT_BYTES);
}

#[tokio::test]
async fn response_bodies_are_capped() {
    let stub = Stub::default();
    stub.ready.store(true, Ordering::SeqCst);
    let base = spawn(stub).await;
    let client = RustXngClient::builder(&base)
        .max_response_bytes(16)
        .build()
        .unwrap();
    assert!(client.healthz().await.unwrap());

    let too_large = |err: ClientError| {
        assert!(
            matches!(err, ClientError::ResponseTooLarge { limit: 16 }),
            "{err:?}"
        );
    };
    too_large(client.readyz().await.unwrap_err());
    too_large(client.search(&SearchQuery::default()).await.unwrap_err());
    // Event stream, then the plain JSON fallback.
    for q in ["rust", "plain"] {
        let query = ResearchQuery {
            q: q.into(),
            ..Default::default()
        };
        too_large(client.research_stream(&query).await.unwrap_err());
    }

    // An oversized error body is cut, keeping the status.
    let handler = || async { (StatusCode::BAD_GATEWAY, "x".repeat(3 * 1024 * 1024)) };
    let base = spawn_app(Router::new().route("/search", get(handler))).await;
    let client = RustXngClient::new(base).unwrap();
    match client.search(&SearchQuery::default()).await.unwrap_err() {
        ClientError::Api { status, body, .. } => {
            assert_eq!(status, 502);
            assert_eq!(body.len(), 1024 * 1024);
        }
        other => panic!("expected ClientError::Api, got {other:?}"),
    }
}
