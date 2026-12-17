//! End-to-end tests of the agent-facing outputs: chunks, evidence and exact
//! token budgets over HTTP and MCP. A fake engine and its result pages share
//! one loopback port; nothing leaves the test process.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use http_body_util::BodyExt;
use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt as _};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use rustxng::aggregator::Searcher;
use rustxng::evidence::{VerificationStatus, verify_quote};
use rustxng::fetch::PageReader;
use rustxng::mcp::McpServer;
use rustxng::settings::{EngineConfig, SearchMode, Settings};
use rustxng::web::{AppState, router};

const ENCODINGS: [&str; 2] = ["cl100k_base", "o200k_base"];
/// Independent sites behind the fake engine's results.
const SITES: usize = 6;
const PARAGRAPH: &str = "Rust ownership gives every value exactly one owner. \
     所有権はメモリ安全性を保証します。 The \"borrow checker\" enforces it at compile time.";

fn article(site: usize) -> String {
    let sections: String = (0..12)
        .map(|section| {
            format!(
                "<h2>Section {section}</h2><p>Site {site}, part {section}. {PARAGRAPH}</p>\
                 <p>Pinning is part {section} of the story. {PARAGRAPH}</p>"
            )
        })
        .collect();
    let links: String = (0..40)
        .map(|link| format!("<a href=\"/linked/{link}\">link {link}</a> "))
        .collect();
    format!(
        "<html lang=\"en\"><head><title>Ownership {site}</title>\
         <meta name=\"description\" content=\"About ownership.\"></head><body><main>\
         <h1>Ownership</h1>{sections}{links}</main></body></html>"
    )
}

/// Prose around a fenced block long enough that a tight budget cuts inside it.
fn manual() -> String {
    let code: String = (0..120)
        .map(|line| format!("let value_{line} = compute({line}); // 所有権 {line}\n"))
        .collect();
    format!(
        "<html><head><title>Manual</title></head><body><main><h1>Manual</h1>\
         <p>{PARAGRAPH}</p><pre><code class=\"language-rust\">{code}</code></pre>\
         <h2>After</h2><p>{PARAGRAPH}</p></main></body></html>"
    )
}

struct Fixture {
    address: SocketAddr,
    slow_reads: Arc<AtomicUsize>,
}

impl Fixture {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let port = address.port();
        let slow_reads = Arc::new(AtomicUsize::new(0));
        let reads = slow_reads.clone();
        let hits: Vec<Value> = (0..SITES)
            .map(|site| {
                json!({
                    "url": format!("http://site{site}.example:{port}/article"),
                    "title": [{"value": format!("Ownership {site}")}],
                    "extract": [{"value": format!("Snippet {site}. {PARAGRAPH}")}],
                })
            })
            .collect();
        let slow = vec![json!({
            "url": format!("http://site0.example:{port}/slow"),
            "title": [{"value": "Slow"}],
            "extract": [{"value": "Slow ownership page."}],
        })];
        let named = |path: &str| {
            vec![json!({
                "url": format!("http://site0.example:{port}/{path}"),
                "title": [{"value": path}],
                "extract": [{"value": format!("The {path} page.")}],
            })]
        };
        let (moved, manual_hit) = (named("moved"), named("manual"));
        let html = |body: String| ([(header::CONTENT_TYPE, "text/html")], body).into_response();
        let app = Router::new()
            .route(
                "/api/v1/search/",
                get(move |uri: axum::http::Uri| {
                    let query = uri.query().unwrap_or_default().to_string();
                    let hits = match query.as_str() {
                        query if query.contains("slow") => slow,
                        query if query.contains("moved") => moved,
                        query if query.contains("manual") => manual_hit,
                        _ => hits,
                    };
                    async move {
                        if query.contains("stalled") {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                        }
                        axum::Json(hits)
                    }
                }),
            )
            .route("/robots.txt", get(|| async { "User-agent: *\nAllow: /\n" }))
            .route(
                "/article",
                get(move |headers: axum::http::HeaderMap| {
                    let host = headers[header::HOST].to_str().unwrap_or_default();
                    let site = host.as_bytes()[4] - b'0';
                    async move { html(article(site.into())) }
                }),
            )
            .route("/manual", get(move || async move { html(manual()) }))
            .route(
                "/moved",
                get(|| async { axum::response::Redirect::temporary("/article") }),
            )
            .route(
                "/no-store",
                get(|| async {
                    (
                        [
                            (header::CONTENT_TYPE, "text/html"),
                            (header::CACHE_CONTROL, "no-store"),
                        ],
                        "<main><p>Never cached.</p></main>",
                    )
                }),
            )
            .route(
                "/site",
                get(move || async move {
                    let links: String = (0..6)
                        .map(|page| format!("<a href=\"/linked/{page}\">page {page}</a> "))
                        .collect();
                    html(format!(
                        "<html><body><main>{links}<h1>Seed</h1><p>{PARAGRAPH}</p></main></body></html>"
                    ))
                }),
            )
            .route(
                "/linked/{page}",
                get(move || async move { html(article(1)) }),
            )
            .route(
                "/slow",
                get(move || {
                    reads.fetch_add(1, Ordering::SeqCst);
                    async {
                        tokio::time::sleep(Duration::from_secs(30)).await;
                        "late"
                    }
                }),
            );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            address,
            slow_reads,
        }
    }

    /// Waits until `count` requests reached the slow page.
    async fn slow_reads_reach(&self, count: usize) {
        let reached = async {
            while self.slow_reads.load(Ordering::SeqCst) < count {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), reached)
            .await
            .expect("the slow page was never requested");
    }

    fn url(&self, site: usize, path: &str) -> String {
        format!("http://site{site}.example:{}{path}", self.address.port())
    }

    fn settings(&self) -> Settings {
        let mut settings = Settings::defaults();
        settings.search.wikipedia_index_path = String::new();
        settings.search.local_index_path = String::new();
        settings.search.site_scoped_retry = false;
        settings.search.autocomplete = "none".into();
        settings.search.embedding_url.clear();
        settings.server.secret_key = "test".into();
        let mut engine = EngineConfig::new("mwmbl", "mwmbl", "mwm", &["general"]);
        engine.base_url = Some(format!("http://{}/api/v1", self.address));
        settings.engines = vec![engine];
        settings
    }

    fn overrides(&self) -> Vec<(String, SocketAddr)> {
        (0..SITES)
            .map(|site| (format!("site{site}.example"), self.address))
            .collect()
    }

    fn searcher(&self, settings: Settings) -> Searcher {
        let mut searcher = Searcher::new(settings).unwrap();
        searcher.page_reader =
            PageReader::new(&searcher.settings.outgoing, &self.overrides()).unwrap();
        searcher
    }

    fn app(&self) -> Router {
        router(AppState::new(self.searcher(self.settings())))
    }

    async fn mcp(&self, settings: Settings) -> RunningService<RoleClient, ()> {
        self.mcp_session(&Arc::new(self.searcher(settings))).await
    }

    async fn mcp_session(&self, searcher: &Arc<Searcher>) -> RunningService<RoleClient, ()> {
        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let server = McpServer::with_page_overrides(searcher.clone(), &self.overrides()).unwrap();
        tokio::spawn(async move {
            let running = server.serve(server_transport).await.expect("server");
            let _ = running.waiting().await;
        });
        ().serve(client_transport).await.expect("client")
    }
}

fn uri(path: &str, pairs: &[(&str, &str)]) -> String {
    let mut query = url::form_urlencoded::Serializer::new(String::new());
    query.extend_pairs(pairs);
    format!("{path}?{}", query.finish())
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, String) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn get_text(app: &Router, uri: &str) -> (StatusCode, String) {
    send(app, Request::get(uri).body(Body::empty()).unwrap()).await
}

async fn get_json(app: &Router, uri: &str) -> Value {
    let (status, body) = get_text(app, uri).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {body}");
    serde_json::from_str(&body).unwrap()
}

async fn post_scrape(app: &Router, body: &Value) -> (StatusCode, String) {
    let request = Request::post("/scrape")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    send(app, request).await
}

fn tokens(encoding: &str, text: &str) -> usize {
    tiktoken::get_encoding(encoding).unwrap().count(text)
}

fn array<'a>(value: &'a Value, name: &str) -> &'a Vec<Value> {
    value[name]
        .as_array()
        .unwrap_or_else(|| panic!("{name} is no array in {value}"))
}

fn chars(text: &str, start: &Value, end: &Value) -> String {
    let (start, end) = (
        start.as_u64().unwrap() as usize,
        end.as_u64().unwrap() as usize,
    );
    text.chars().skip(start).take(end - start).collect()
}

fn assert_timestamp(value: &Value) {
    let text = value.as_str().unwrap_or_else(|| panic!("no timestamp"));
    chrono::DateTime::parse_from_rfc3339(text).unwrap();
}

/// Every chunk is an exact, exactly counted slice of the returned Markdown.
fn assert_chunks_slice_markdown(page: &Value, encoding: &str) {
    let markdown = page["markdown"].as_str().unwrap();
    let chunks = array(page, "chunks");
    assert!(!chunks.is_empty(), "{page}");
    for chunk in chunks {
        let text = chunk["text"].as_str().unwrap();
        assert_eq!(
            text,
            chars(markdown, &chunk["char_start"], &chunk["char_end"]),
            "{page}"
        );
        assert_eq!(chunk["token_count"], tokens(encoding, text));
    }
}

#[tokio::test]
async fn budget_cuts_keep_chunk_offsets_inside_the_returned_markdown() {
    let fixture = Fixture::start().await;
    let app = fixture.app();
    let client = fixture.mcp(fixture.settings()).await;
    call(&client, "search", json!({"query": "manual"})).await;
    for path in ["/manual", "/article"] {
        let url = fixture.url(0, path);
        for encoding in ENCODINGS {
            for max_tokens in [512, 700, 1_000, 1_500] {
                let max = max_tokens.to_string();
                let budget = [("max_tokens", max.as_str()), ("tokenizer", encoding)];
                let scrape = [("url", url.as_str()), ("formats", "markdown,chunks")];
                let crawl = [("url", url.as_str()), ("include_chunks", "1")];
                for (uri, crawled) in [
                    (uri("/scrape", &[scrape, budget].concat()), false),
                    (uri("/crawl", &[crawl, budget].concat()), true),
                ] {
                    let (status, body) = get_text(&app, &uri).await;
                    assert_eq!(status, StatusCode::OK, "{body}");
                    assert!(tokens(encoding, &body) <= max_tokens, "{body}");
                    let answer: Value = serde_json::from_str(&body).unwrap();
                    assert_eq!(answer["truncated_by_budget"], true, "{uri}");
                    let page = if crawled {
                        &answer["pages"][0]
                    } else {
                        &answer
                    };
                    assert_chunks_slice_markdown(page, encoding);
                }
            }
        }
    }
    let args = json!({
        "url": fixture.url(0, "/manual"), "formats": "markdown,chunks",
        "max_tokens": 512, "tokenizer": "cl100k_base",
    });
    let page = call(&client, "scrape_page", args).await;
    let page = structured(&page);
    assert!(tokens("cl100k_base", &page.to_string()) <= 512);
    assert!(page["markdown"].as_str().unwrap().contains("```"), "{page}");
    assert_chunks_slice_markdown(page, "cl100k_base");
}

#[tokio::test]
async fn scrape_chunks_cover_the_returned_markdown_exactly() {
    let fixture = Fixture::start().await;
    let url = fixture.url(0, "/article");
    let pairs = [
        ("url", url.as_str()),
        ("formats", "markdown,chunks"),
        ("chunk_tokens", "64"),
        ("chunk_overlap", "0"),
        ("tokenizer", "o200k_base"),
    ];
    let page = get_json(&fixture.app(), &uri("/scrape", &pairs)).await;
    assert_timestamp(&page["fetched_at"]);
    assert!(page.get("truncated_by_budget").is_none());
    let markdown = page["markdown"].as_str().unwrap();
    let chunks = array(&page, "chunks");
    assert!(chunks.len() > 3);
    for chunk in chunks {
        let text = chunk["text"].as_str().unwrap();
        assert_eq!(
            text,
            chars(markdown, &chunk["char_start"], &chunk["char_end"])
        );
        assert_eq!(chunk["token_count"], tokens("o200k_base", text));
    }
    let section = json!(["Ownership", "Section 1"]);
    assert!(chunks.iter().any(|chunk| chunk["heading_path"] == section));

    // Chunks alone do not bring the Markdown back with them.
    let only = uri("/scrape", &[("url", &url), ("formats", "chunks")]);
    let only = get_json(&fixture.app(), &only).await;
    assert!(only.get("markdown").is_none());
    assert!(!array(&only, "chunks").is_empty());

    let plain = get_json(&fixture.app(), &uri("/scrape", &[("url", &url)])).await;
    assert!(plain.get("chunks").is_none());
}

#[tokio::test]
async fn scrape_bodies_obey_exact_token_budgets() {
    let fixture = Fixture::start().await;
    let app = fixture.app();
    let url = fixture.url(0, "/article");
    for encoding in ENCODINGS {
        for max_tokens in [256, 512, 2_000] {
            let max = max_tokens.to_string();
            let pairs = [
                ("url", url.as_str()),
                ("formats", "markdown,chunks,links,raw"),
                ("max_chars", "20000"),
                ("max_tokens", &max),
                ("tokenizer", encoding),
            ];
            let (status, body) = get_text(&app, &uri("/scrape", &pairs)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let used = tokens(encoding, &body);
            assert!(used <= max_tokens, "{used} > {max_tokens}: {body}");
            let page: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(page["url"], url);
            assert_eq!(page["truncated"], true);
            assert_eq!(page["truncated_by_budget"], true);
        }
        let pairs = [
            ("url", url.as_str()),
            ("formats", "markdown,chunks"),
            ("max_tokens", "512"),
            ("tokenizer", encoding),
        ];
        let (_, body) = get_text(&app, &uri("/scrape", &pairs)).await;
        assert!(tokens(encoding, &body) <= 512);
        // The budget is spent, not merely respected.
        assert!(tokens(encoding, &body) > 400, "{body}");
        let page: Value = serde_json::from_str(&body).unwrap();
        assert_timestamp(&page["fetched_at"]);
        assert!(!page["markdown"].as_str().unwrap().is_empty());
        let chunks = array(&page, "chunks");
        assert_eq!(chunks[0]["char_start"], 0);
        for chunk in chunks {
            let text = chunk["text"].as_str().unwrap();
            let span = chunk["char_end"].as_u64().unwrap() - chunk["char_start"].as_u64().unwrap();
            assert_eq!(span as usize, text.chars().count());
            assert_eq!(chunk["token_count"], tokens(encoding, text));
            assert_eq!(chunk["heading_path"][0], "Ownership");
        }
    }
    let roomy = uri("/scrape", &[("url", &url), ("max_tokens", "64000")]);
    let roomy = get_json(&app, &roomy).await;
    assert!(roomy.get("truncated_by_budget").is_none());
}

#[tokio::test]
async fn a_scrape_batch_shares_one_budget() {
    let fixture = Fixture::start().await;
    let app = fixture.app();
    let urls: Vec<String> = (0..SITES).map(|s| fixture.url(s, "/article")).collect();
    for max_tokens in [256, 1_500] {
        let request = json!({
            "urls": urls, "formats": ["markdown", "chunks"], "max_tokens": max_tokens,
        });
        let (status, body) = post_scrape(&app, &request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(tokens("cl100k_base", &body) <= max_tokens, "{body}");
        let report: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(report["truncated_by_budget"], true);
        let results = array(&report, "results");
        assert_eq!(results[0]["url"], urls[0]);
        assert!(!results[0]["markdown"].as_str().unwrap().is_empty());
    }
}

#[tokio::test]
async fn invalid_budgets_are_bad_requests_everywhere() {
    let fixture = Fixture::start().await;
    let app = fixture.app();
    let url = fixture.url(0, "/article");
    let invalid = [
        ("max_tokens", "255"),
        ("max_tokens", "64001"),
        ("max_tokens", "-1"),
        ("max_tokens", "many"),
        ("tokenizer", "gpt"),
    ];
    for pair in invalid {
        for uri in [
            uri("/scrape", &[("url", &url), pair]),
            uri("/crawl", &[("url", &url), pair]),
            uri("/search", &[("q", "rust"), ("format", "json"), pair]),
        ] {
            let (status, body) = get_text(&app, &uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
            let body: Value = serde_json::from_str(&body).unwrap();
            assert!(body["error"].is_string(), "{uri}");
        }
    }
    for field in [
        json!({"max_tokens": 255}),
        json!({"max_tokens": -1}),
        json!({"max_tokens": "many"}),
        json!({"tokenizer": "gpt"}),
    ] {
        let mut request = field.clone();
        request["urls"] = json!([url]);
        let (status, body) = post_scrape(&app, &request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{field}: {body}");
    }
}

#[tokio::test]
async fn fetched_at_is_the_age_of_a_cached_page() {
    let fixture = Fixture::start().await;
    let app = fixture.app();
    let read = async |path: &str| {
        let url = fixture.url(0, path);
        let page = get_json(&app, &uri("/scrape", &[("url", &url)])).await;
        page["fetched_at"].as_str().unwrap().to_string()
    };
    let cached = read("/article").await;
    let uncached = read("/no-store").await;
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert_eq!(read("/article").await, cached);
    assert!(read("/no-store").await > uncached);
}

#[tokio::test]
async fn crawl_returns_chunks_within_one_budget() {
    let fixture = Fixture::start().await;
    let app = fixture.app();
    let seed = fixture.url(0, "/site");
    let full = get_json(
        &app,
        &uri("/crawl", &[("url", &seed), ("include_chunks", "1")]),
    )
    .await;
    let pages = array(&full, "pages");
    assert_eq!(pages.len(), 7);
    for page in pages {
        assert_timestamp(&page["fetched_at"]);
        let markdown = page["markdown"].as_str().unwrap();
        for chunk in array(page, "chunks") {
            let span = chars(markdown, &chunk["char_start"], &chunk["char_end"]);
            assert_eq!(chunk["text"], span);
        }
    }
    let plain = get_json(&app, &uri("/crawl", &[("url", &seed)])).await;
    assert!(plain["pages"][0].get("chunks").is_none());
    assert!(plain.get("truncated_by_budget").is_none());

    for max_tokens in [256, 1_024, 4_000] {
        let max = max_tokens.to_string();
        let pairs = [
            ("url", seed.as_str()),
            ("include_chunks", "1"),
            ("include_links", "1"),
            ("max_tokens", &max),
        ];
        let (status, body) = get_text(&app, &uri("/crawl", &pairs)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(tokens("cl100k_base", &body) <= max_tokens, "{body}");
        let report: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(report["truncated"], true);
        assert_eq!(report["truncated_by_budget"], true);
        let page = &array(&report, "pages")[0];
        assert_timestamp(&page["fetched_at"]);
        assert!(
            !array(page, "chunks")[0]["text"]
                .as_str()
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn search_evidence_is_opt_in_and_verifiable() {
    let fixture = Fixture::start().await;
    let app = fixture.app();
    let base = [("q", "rust ownership"), ("format", "json")];
    let plain = get_json(&app, &uri("/search", &base)).await;
    let mut keys: Vec<&String> = plain.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "answers",
            "corrections",
            "infoboxes",
            "query",
            "results",
            "suggestions",
            "unresponsive_engines"
        ]
    );
    let off = [base[0], base[1], ("include_evidence", "0")];
    assert_eq!(get_json(&app, &uri("/search", &off)).await, plain);

    let on = [base[0], base[1], ("include_evidence", "1")];
    let mut grounded = get_json(&app, &uri("/search", &on)).await;
    let evidence = grounded
        .as_object_mut()
        .unwrap()
        .remove("evidence")
        .unwrap();
    assert_eq!(grounded, plain, "evidence is purely additive");
    assert_eq!(evidence["query"], "rust ownership");
    assert_eq!(evidence["independence"]["total_sources"], SITES);
    let results = array(&plain, "results");
    let quotes = array(&evidence, "quotes");
    assert!(!quotes.is_empty());
    for quote in quotes {
        assert_eq!(quote["verified"], true);
        assert_timestamp(&quote["timestamps"]["fetched_at"]);
        let result = results
            .iter()
            .find(|result| result["url"] == quote["source_url"])
            .expect("quotes cite returned results");
        let content = result["content"].as_str().unwrap();
        assert_eq!(
            quote["quote"],
            chars(content, &quote["char_start"], &quote["char_end"])
        );
    }
}

#[tokio::test]
async fn search_rejects_an_unknown_include_evidence_spelling() {
    let fixture = Fixture::start().await;
    let app = fixture.app();
    let search = |value: &str| {
        let pairs = [
            ("q", "rust"),
            ("format", "json"),
            ("include_evidence", value),
        ];
        uri("/search", &pairs)
    };
    for value in ["tru", "2", "y", "enabled"] {
        let (status, body) = get_text(&app, &search(value)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}: {body}");
        assert!(body.contains("include_evidence"), "{body}");
    }
    for (value, included) in [
        ("1", true),
        ("true", true),
        ("yes", true),
        ("on", true),
        ("0", false),
        ("false", false),
        ("no", false),
        ("off", false),
        ("", false),
    ] {
        let answer = get_json(&app, &search(value)).await;
        assert_eq!(answer.get("evidence").is_some(), included, "{value:?}");
    }
}

#[tokio::test]
async fn search_json_obeys_exact_token_budgets() {
    let fixture = Fixture::start().await;
    let app = fixture.app();
    for encoding in ENCODINGS {
        for max_tokens in [256, 512, 1_024, 3_000] {
            for extra in ["full", "include_evidence", "include_raw_content", "explain"] {
                let max = max_tokens.to_string();
                let pairs = [
                    ("q", "rust ownership"),
                    ("format", "json"),
                    ("max_tokens", &max),
                    ("tokenizer", encoding),
                    (extra, "1"),
                ];
                let (status, body) = get_text(&app, &uri("/search", &pairs)).await;
                assert_eq!(status, StatusCode::OK, "{body}");
                let used = tokens(encoding, &body);
                assert!(used <= max_tokens, "{extra}: {used} > {max_tokens}");
                let answer: Value = serde_json::from_str(&body).unwrap();
                assert_eq!(answer["query"], "rust ownership");
                assert!(
                    !array(&answer, "results").is_empty(),
                    "{extra} {max_tokens}: {body}"
                );
            }
        }
    }
}

#[tokio::test]
async fn budgeted_search_evidence_matches_the_returned_results() {
    let fixture = Fixture::start().await;
    let pairs = [
        ("q", "rust ownership"),
        ("format", "json"),
        ("include_evidence", "1"),
        ("include_raw_content", "1"),
        ("max_tokens", "1024"),
    ];
    let (status, body) = get_text(&fixture.app(), &uri("/search", &pairs)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(tokens("cl100k_base", &body) <= 1_024, "{body}");
    let answer: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(answer["truncated_by_budget"], true);
    let results = array(&answer, "results");
    let evidence = &answer["evidence"];
    assert_eq!(array(evidence, "sources").len(), results.len());
    assert_eq!(evidence["independence"]["total_sources"], results.len());
    let quotes = array(evidence, "quotes");
    assert!(!quotes.is_empty());
    for quote in quotes {
        assert_eq!(quote["verified"], true);
        let cited = |result: &Value| result["url"] == quote["source_url"];
        assert!(results.iter().any(cited), "{quote}");
    }
}

#[tokio::test]
async fn budgeted_evidence_only_quotes_text_that_is_returned() {
    let fixture = Fixture::start().await;
    let app = fixture.app();
    for encoding in ENCODINGS {
        for max_tokens in [600, 1_024, 2_000, 3_000, 6_000, 12_000] {
            let max = max_tokens.to_string();
            let pairs = [
                ("q", "rust ownership"),
                ("format", "json"),
                ("include_raw_content", "1"),
                ("include_evidence", "1"),
                ("max_tokens", &max),
                ("tokenizer", encoding),
            ];
            let (status, body) = get_text(&app, &uri("/search", &pairs)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert!(tokens(encoding, &body) <= max_tokens, "{body}");
            let answer: Value = serde_json::from_str(&body).unwrap();
            let results = array(&answer, "results");
            let evidence = &answer["evidence"];
            let text = |claim: &Value| {
                let cited = |result: &&Value| result["url"] == claim["source_url"];
                let result = results.iter().find(cited).expect("a returned source");
                let text = result.get("raw_content").unwrap_or(&result["content"]);
                text.as_str().unwrap().to_string()
            };
            let quotes = array(evidence, "quotes");
            assert!(!quotes.is_empty(), "{encoding} {max_tokens}: {body}");
            for quote in quotes {
                assert_eq!(quote["verified"], true);
                let cited = chars(&text(quote), &quote["char_start"], &quote["char_end"]);
                assert_eq!(quote["quote"], cited, "{encoding} {max_tokens}");
            }
        }
    }
}

#[tokio::test]
async fn a_query_larger_than_the_budget_is_refused() {
    let fixture = Fixture::start().await;
    let query = "所有権😀".repeat(400);
    let pairs = [
        ("q", query.as_str()),
        ("format", "json"),
        ("max_tokens", "256"),
    ];
    let (status, body) = get_text(&fixture.app(), &uri("/search", &pairs)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("max_tokens is too small"), "{body}");
}

async fn call(client: &RunningService<RoleClient, ()>, tool: &str, args: Value) -> CallToolResult {
    let Value::Object(arguments) = args else {
        panic!("arguments must be an object")
    };
    client
        .call_tool(CallToolRequestParams::new(tool.to_string()).with_arguments(arguments))
        .await
        .expect("tool call")
}

fn structured(result: &CallToolResult) -> &Value {
    assert_ne!(result.is_error, Some(true), "{result:?}");
    result.structured_content.as_ref().expect("structured")
}

#[tokio::test]
async fn mcp_scrape_page_returns_chunks_within_its_budget() {
    let fixture = Fixture::start().await;
    let client = fixture.mcp(fixture.settings()).await;
    call(&client, "search", json!({"query": "rust ownership"})).await;
    let url = fixture.url(0, "/article");
    let whole = call(
        &client,
        "scrape_page",
        json!({"url": url, "formats": "markdown,chunks"}),
    )
    .await;
    let whole = structured(&whole);
    assert_timestamp(&whole["fetched_at"]);
    assert!(whole.get("token_budget").is_none());
    assert!(!array(whole, "chunks").is_empty());
    for encoding in ENCODINGS {
        let args = json!({
            "url": url, "formats": "markdown,chunks,links", "max_chars": 20_000,
            "tokenizer": encoding, "max_tokens": 600,
        });
        let cut = call(&client, "scrape_page", args).await;
        let cut = structured(&cut);
        assert!(tokens(encoding, &cut.to_string()) <= 600, "{cut}");
        assert_eq!(cut["truncated_by_budget"], true);
        assert_eq!(cut["token_budget"]["max_tokens"], 600);
        assert!(!array(cut, "chunks").is_empty());
        assert!(cut["note"].as_str().unwrap().contains("untrusted"));
    }
    for args in [
        json!({"url": url, "max_tokens": 100}),
        json!({"url": url, "tokenizer": "gpt"}),
    ] {
        let refused = call(&client, "scrape_page", args).await;
        assert_eq!(refused.is_error, Some(true));
    }
}

#[tokio::test]
async fn mcp_read_page_grounds_its_passages() {
    let fixture = Fixture::start().await;
    let client = fixture.mcp(fixture.settings()).await;
    call(&client, "search", json!({"query": "rust ownership"})).await;
    let url = fixture.url(0, "/article");
    let args = json!({
        "url": url, "query": "pinning story", "max_chars": 20_000,
        "max_payload_chars": 64_000, "max_payload_bytes": 128_000,
    });
    let page = call(&client, "read_page", args).await;
    let page = structured(&page);
    assert!(!array(page, "passages").is_empty());
    let text = page["text"].as_str().unwrap();
    let grounded = array(page, "grounded_passages");
    assert_eq!(grounded.len(), 3, "{page}");
    let mut paragraphs = Vec::new();
    for passage in grounded {
        let quote = passage["quote"].as_str().unwrap();
        assert!(quote.starts_with("Pinning is part"), "{quote}");
        assert_eq!(passage["source_url"], url);
        assert_eq!(passage["verified"], true);
        assert_eq!(
            quote,
            chars(text, &passage["char_start"], &passage["char_end"])
        );
        assert_eq!(
            verify_quote(quote, text).status,
            VerificationStatus::ExactMatch
        );
        assert_timestamp(&passage["timestamps"]["fetched_at"]);
        paragraphs.push(passage["paragraph_id"].as_str().unwrap());
    }
    paragraphs.dedup();
    assert_eq!(paragraphs.len(), 3, "each passage names its own paragraph");

    let plain = call(&client, "read_page", json!({"url": url})).await;
    assert!(structured(&plain).get("grounded_passages").is_none());

    // Grounding is dropped before the page text is.
    let tight = json!({
        "url": url, "query": "pinning story",
        "tokenizer": "cl100k_base", "max_payload_tokens": 256,
    });
    let tight = call(&client, "read_page", tight).await;
    let tight = structured(&tight);
    assert!(tokens("cl100k_base", &tight.to_string()) <= 256);
    assert!(tight.get("grounded_passages").is_none());
    assert_eq!(tight["truncated"], true);
}

#[tokio::test]
async fn mcp_research_reports_fit_their_exact_budget() {
    let fixture = Fixture::start().await;
    let client = fixture.mcp(fixture.settings()).await;
    let question = "rust ownership";
    let report = call(&client, "research", json!({"query": question})).await;
    let report = structured(&report);
    assert_eq!(report["question"], question);
    assert_eq!(report["depth"], 1);
    assert_eq!(report["budget_usage"]["max_tokens"], 16_000);
    assert!(array(report, "queries").len() <= 3);
    let sources = array(report, "sources");
    assert!(!sources.is_empty() && sources.len() <= 8);
    assert_timestamp(&sources[0]["fetched_at"]);

    for encoding in ENCODINGS {
        for max_tokens in [256, 900, 3_000, 6_000] {
            let args = json!({
                "query": question, "depth": 2, "max_queries": 1, "max_sources": 4,
                "tokenizer": encoding, "max_tokens": max_tokens,
            });
            let result = call(&client, "research", args).await;
            let report = structured(&result);
            let used = tokens(encoding, &report.to_string());
            assert!(used <= max_tokens, "{used} > {max_tokens}");
            assert_eq!(report["budget_usage"]["tokens_used"], used, "{report}");
            let Some(evidence) = report.get("evidence") else {
                continue;
            };
            let sources = array(report, "sources");
            assert_eq!(array(evidence, "sources").len(), sources.len());
            for quote in array(evidence, "quotes") {
                let source = sources
                    .iter()
                    .find(|source| source["source_id"] == quote["source_id"])
                    .expect("a quoted source is kept");
                let content = source["content"].as_str().unwrap();
                let span = chars(content, &quote["char_start"], &quote["char_end"]);
                assert_eq!(quote["quote"], span);
            }
        }
    }
    for args in [
        json!({"query": "  "}),
        json!({"query": question, "depth": 0}),
        json!({"query": question, "depth": 4}),
        json!({"query": question, "max_queries": 11}),
        json!({"query": question, "max_sources": 21}),
        json!({"query": question, "max_tokens": 255}),
        json!({"query": question, "tokenizer": "gpt"}),
    ] {
        let refused = call(&client, "research", args.clone()).await;
        assert_eq!(refused.is_error, Some(true), "{args}");
    }
}

#[tokio::test]
async fn mcp_research_stays_local_on_a_local_only_instance() {
    let fixture = Fixture::start().await;
    let mut settings = fixture.settings();
    settings.search.mode = Some(SearchMode::LocalOnly);
    let client = fixture.mcp(settings).await;
    let args = json!({"query": "slow ownership", "depth": 3});
    let report = call(&client, "research", args).await;
    assert_eq!(structured(&report)["sources"], json!([]));
    assert_eq!(fixture.slow_reads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn mcp_research_slots_are_shared_between_sessions() {
    let fixture = Fixture::start().await;
    let mut settings = fixture.settings();
    settings.research.max_concurrency = 1;
    settings.research.deadline = 2;
    let searcher = Arc::new(fixture.searcher(settings));
    let first = fixture.mcp_session(&searcher).await;
    let second = fixture.mcp_session(&searcher).await;
    let slow = json!({"query": "slow ownership", "max_queries": 1});
    let running = call(&first, "research", slow);
    let refused = async {
        fixture.slow_reads_reach(1).await;
        call(&second, "research", json!({"query": "rust"})).await
    };
    let (finished, refused) = tokio::join!(running, refused);
    assert_eq!(refused.is_error, Some(true));
    let reason = serde_json::to_string(&refused.content).unwrap();
    assert!(reason.contains("too many concurrent"), "{reason}");
    assert_eq!(structured(&finished)["stop_reason"], "timeout");
    let freed = call(&second, "research", json!({"query": "rust"})).await;
    assert_eq!(structured(&freed)["stop_reason"], Value::Null);
}

#[tokio::test]
async fn research_slots_are_shared_between_http_and_mcp() {
    let fixture = Fixture::start().await;
    let mut settings = fixture.settings();
    settings.research.max_concurrency = 1;
    settings.research.deadline = 2;
    let state = AppState::new(fixture.searcher(settings));
    let client = fixture.mcp_session(&state.searcher).await;
    let app = router(state);
    let slow_uri = uri(
        "/research",
        &[("q", "slow ownership"), ("max_queries", "1")],
    );
    let fast_uri = uri("/research", &[("q", "rust"), ("max_queries", "1")]);

    let (held, refused) = tokio::join!(get_text(&app, &slow_uri), async {
        fixture.slow_reads_reach(1).await;
        call(&client, "research", json!({"query": "rust"})).await
    });
    assert_eq!(held.0, StatusCode::OK, "{}", held.1);
    assert_eq!(refused.is_error, Some(true));
    let reason = serde_json::to_string(&refused.content).unwrap();
    assert!(reason.contains("too many concurrent"), "{reason}");

    let slow = json!({"query": "slow ownership", "max_queries": 1});
    let (held, refused) = tokio::join!(call(&client, "research", slow), async {
        fixture.slow_reads_reach(2).await;
        get_text(&app, &fast_uri).await
    });
    structured(&held);
    assert_eq!(refused.0, StatusCode::TOO_MANY_REQUESTS, "{}", refused.1);

    // Both transports give their permit back.
    assert_eq!(get_text(&app, &fast_uri).await.0, StatusCode::OK);
    structured(&call(&client, "research", json!({"query": "rust"})).await);
}

#[tokio::test]
async fn http_and_mcp_research_agree_on_what_an_empty_timeout_is() {
    let fixture = Fixture::start().await;
    let mut settings = fixture.settings();
    settings.research.deadline = 1;
    settings.outgoing.request_timeout = 10.0;
    let state = AppState::new(fixture.searcher(settings));
    let client = fixture.mcp_session(&state.searcher).await;
    let app = router(state);

    let query = "stalled ownership";
    let pairs = [("q", query), ("max_queries", "1")];
    let (status, body) = get_text(&app, &uri("/research", &pairs)).await;
    assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{body}");
    let args = json!({"query": query, "max_queries": 1});
    let empty = call(&client, "research", args).await;
    assert_eq!(empty.is_error, Some(true), "{empty:?}");

    // The budget trims every source away, but the run did find some.
    let query = format!("slow {}", "ownership ".repeat(150));
    let pairs = [
        ("q", query.as_str()),
        ("max_queries", "1"),
        ("max_tokens", "256"),
    ];
    let partial = get_json(&app, &uri("/research", &pairs)).await;
    let args = json!({"query": query, "max_queries": 1, "max_tokens": 256});
    let trimmed = call(&client, "research", args).await;
    for report in [&partial, structured(&trimmed)] {
        assert_eq!(report["stop_reason"], "timeout", "{report}");
        assert_eq!(report["stages_completed"], 0, "{report}");
        assert_eq!(report["sources"], json!([]), "{report}");
    }
}

#[tokio::test]
async fn mcp_read_page_refuses_an_oversized_query() {
    let fixture = Fixture::start().await;
    let client = fixture.mcp(fixture.settings()).await;
    call(&client, "search", json!({"query": "rust ownership"})).await;
    let url = fixture.url(0, "/article");
    let read = async |length: usize| {
        let args = json!({"url": url, "query": "語".repeat(length)});
        call(&client, "read_page", args).await
    };
    let refused = read(2_049).await;
    assert_eq!(refused.is_error, Some(true));
    let reason = serde_json::to_string(&refused.content).unwrap();
    assert!(reason.contains("query is too long"), "{reason}");
    structured(&read(2_048).await);
}

#[tokio::test]
async fn mcp_read_page_reports_when_a_cached_redirect_was_fetched() {
    let fixture = Fixture::start().await;
    let client = fixture.mcp(fixture.settings()).await;
    call(&client, "search", json!({"query": "moved"})).await;
    let args = json!({"url": fixture.url(0, "/moved"), "query": "pinning story"});
    let read = async || {
        let page = call(&client, "read_page", args.clone()).await;
        let passage = array(structured(&page), "grounded_passages")[0].clone();
        passage["timestamps"]["fetched_at"].clone()
    };
    let first = read().await;
    assert_timestamp(&first);
    tokio::time::sleep(Duration::from_millis(1_100)).await;
    assert_eq!(read().await, first);
}
