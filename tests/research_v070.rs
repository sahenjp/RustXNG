//! End-to-end tests of the research API: a fake engine and a few fixture
//! sites on loopback, read through the normal checked page reader.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::Query;
use axum::http::{HeaderMap, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tower::ServiceExt;

use rustxng::aggregator::Searcher;
use rustxng::evidence::{VerificationStatus, verify_quote};
use rustxng::fetch::PageReader;
use rustxng::mcp::PayloadTokenizer;
use rustxng::research::{
    CancelHandle, EventSink, ResearchEvent, ResearchRequest, ResearchStatus, execute,
};
use rustxng::settings::{EngineConfig, LimiterSettings, Profile, SearchMode, Settings};
use rustxng::web::{AppState, router};

const HOSTS: [&str; 5] = [
    "alpha.example",
    "beta.example",
    "gamma.example",
    "slow.example",
    "sitemap.example",
];
const QUESTION: &str = "rust ownership and pinning";

/// The fixture server: engine, sites and an LLM on one loopback port.
struct Fixture {
    address: SocketAddr,
    /// `host path` of every page request, robots.txt excluded.
    pages: Arc<Mutex<Vec<String>>>,
    queries: Arc<Mutex<Vec<String>>>,
    llm_requests: Arc<AtomicUsize>,
    /// Every request of any kind, robots.txt included.
    requests: Arc<AtomicUsize>,
}

fn html(head: &str, body: &str) -> Response {
    let page =
        format!("<html><head>{head}</head><body><nav>Menu</nav><main>{body}</main></body></html>");
    ([(header::CONTENT_TYPE, "text/html")], page).into_response()
}

fn hit(url: String, title: &str, snippet: &str) -> Value {
    json!({"url": url, "title": [{"value": title}], "extract": [{"value": snippet}]})
}

fn search_results(query: &str, port: u16) -> Value {
    let alpha = hit(
        format!("http://alpha.example:{port}/guide/ownership"),
        "Ownership guide",
        "Rust ownership rules.",
    );
    if query.starts_with("nofollow") {
        return json!([hit(
            format!("http://beta.example:{port}/nofollow"),
            "Pinning",
            "Pinning and nofollow.",
        )]);
    }
    if query.starts_with("textless") {
        return json!([hit(
            format!("http://beta.example:{port}/textless"),
            "Textless structured page",
            "Textless search snippet.",
        )]);
    }
    if query.starts_with("sitemap deadline") {
        return json!([hit(
            format!("http://sitemap.example:{port}/map-seed"),
            "Pinning",
            "Pinning in rust.",
        )]);
    }
    if query.contains("slow") {
        return json!([
            hit(
                format!("http://slow.example:{port}/slow"),
                "Slow page",
                "Slow snippet about rust.",
            ),
            alpha,
        ]);
    }
    if query.contains("private") {
        return json!([hit(
            format!("http://127.0.0.1:{port}/secret"),
            "Internal",
            "Private snippet about rust.",
        )]);
    }
    if query == "rust pinning" {
        return json!([hit(
            format!("http://gamma.example:{port}/pinning"),
            "Pinning",
            "Pinning in rust.",
        )]);
    }
    json!([
        // The same page as the first alpha hit of other queries.
        hit(
            format!("http://alpha.example:{port}/guide/ownership?utm_source=feed"),
            "Ownership guide",
            "Rust ownership rules.",
        ),
        hit(
            format!("http://beta.example:{port}/borrowing"),
            "Borrowing",
            "Rust ownership and borrowing.",
        ),
    ])
}

async fn page(host: &str, path: &str, port: u16) -> Response {
    match (host, path) {
        ("alpha.example", "/robots.txt") => format!(
            "User-agent: *\nDisallow: /private/\nSitemap: http://alpha.example:{port}/sitemap.xml\n"
        )
        .into_response(),
        ("sitemap.example", "/robots.txt") => format!(
            "User-agent: *\nAllow: /\nSitemap: http://sitemap.example:{port}/slow-sitemap.xml\nSitemap: http://sitemap.example:{port}/fast-sitemap.xml\n"
        )
        .into_response(),
        (_, "/robots.txt") => "User-agent: *\nAllow: /\n".into_response(),
        ("sitemap.example", "/fast-sitemap.xml") => (
            [(header::CONTENT_TYPE, "application/xml")],
            format!(
                r#"<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9"><url><loc>http://sitemap.example:{port}/pinning-retained</loc></url></urlset>"#
            ),
        )
            .into_response(),
        ("sitemap.example", "/slow-sitemap.xml") => {
            tokio::time::sleep(Duration::from_secs(30)).await;
            StatusCode::GATEWAY_TIMEOUT.into_response()
        }
        ("beta.example", "/nofollow") => html(
            "<title>Pinning</title>",
            "<p>Pinning and nofollow.</p>\
             <a href='/pinning-hidden' rel='nofollow'>Pinning hidden</a>\
             <a href='/pinning-allowed'>Pinning allowed</a>",
        ),
        ("beta.example", "/textless") => (
            [(header::CONTENT_TYPE, "text/html")],
            r#"<html><head><script type="application/ld+json">
            {"@type":"TechArticle","name":"Structured only"}</script></head><body></body></html>"#,
        )
            .into_response(),
        ("alpha.example", "/sitemap.xml") => {
            let urls: String = [
                format!("http://alpha.example:{port}/about"),
                format!("http://alpha.example:{port}/guide/pinning-in-rust"),
                format!("http://alpha.example:{port}/private/pinning-notes"),
                format!("http://beta.example:{port}/pinning-elsewhere"),
            ]
            .iter()
            .map(|url| format!("<url><loc>{url}</loc></url>"))
            .collect();
            (
                [(header::CONTENT_TYPE, "application/xml")],
                format!(
                    "<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">{urls}</urlset>"
                ),
            )
                .into_response()
        }
        ("alpha.example", "/guide/ownership") => html(
            r#"<title>Ownership guide</title>
               <meta property="article:published_time" content="2024-03-14T09:26:53Z">
               <meta property="article:modified_time" content="2024-06-01">
               <script type="application/ld+json">
               {"@type":"TechArticle","name":"Ownership guide","author":{"name":"Ada"}}</script>"#,
            "<h1>Ownership</h1><p>Rust ownership gives every value exactly one owner.</p>\
             <p>The rust ownership model was stabilized in 2015.</p>",
        ),
        ("alpha.example", "/guide/pinning-in-rust") => html(
            "<title>Pinning in Rust</title>",
            "<p>Pinning guarantees that a rust value never moves again.</p>",
        ),
        ("beta.example", "/borrowing") => html(
            "<title>Borrowing</title>",
            "<p>Rust ownership lets code borrow a value without taking it.</p>\
             <table><tr><th>Form</th><th>Mutable</th></tr>\
             <tr><td>shared</td><td>no</td></tr></table>",
        ),
        ("sitemap.example", "/map-seed") => html(
            "<title>Pinning</title>",
            "<p>Sitemap deadline pinning reference.</p>",
        ),
        ("gamma.example", "/pinning") => html(
            "<title>Pinning</title>",
            "<p>Pinning interacts with ownership through the Pin wrapper.</p>",
        ),
        ("slow.example", "/slow") => {
            tokio::time::sleep(Duration::from_secs(30)).await;
            html("", "<p>Too late.</p>")
        }
        _ => (
            [(header::CONTENT_TYPE, "text/html")],
            "<p>PRIVATE_SENTINEL about rust and pinning</p>",
        )
            .into_response(),
    }
}

impl Fixture {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let port = address.port();
        let pages = Arc::new(Mutex::new(Vec::new()));
        let queries = Arc::new(Mutex::new(Vec::new()));
        let llm_requests = Arc::new(AtomicUsize::new(0));
        let seen_llm = llm_requests.clone();
        let requests = Arc::new(AtomicUsize::new(0));
        let seen_requests = requests.clone();
        let (seen_pages, seen_queries) = (pages.clone(), queries.clone());
        let app = Router::new()
            .route(
                "/api/v1/search/",
                axum::routing::get(
                    move |Query(params): Query<std::collections::HashMap<String, String>>| {
                        let query = params.get("s").cloned().unwrap_or_default();
                        seen_queries.lock().unwrap().push(query.clone());
                        async move { axum::Json(search_results(&query, port)) }
                    },
                ),
            )
            .route(
                "/chat/completions",
                axum::routing::post(move |axum::Json(body): axum::Json<Value>| async move {
                    seen_llm.fetch_add(1, Ordering::Relaxed);
                    let planning = body["messages"][0]["content"]
                        .as_str()
                        .unwrap()
                        .starts_with("You plan");
                    let content = if planning {
                        "[\"rust ownership\"]"
                    } else {
                        "Rust ownership gives every value one owner [1]. Cats purr loudly [7]."
                    };
                    axum::Json(json!({"choices": [{"message": {"content": content}}]}))
                }),
            )
            .fallback(move |headers: HeaderMap, uri: Uri| {
                let host = headers[header::HOST].to_str().unwrap();
                let host = host.split(':').next().unwrap().to_string();
                if uri.path() != "/robots.txt" {
                    let seen = format!("{host} {}", uri.path());
                    seen_pages.lock().unwrap().push(seen);
                }
                async move { page(&host, uri.path(), port).await }
            })
            .layer(axum::middleware::map_request(
                move |request: Request<Body>| {
                    seen_requests.fetch_add(1, Ordering::Relaxed);
                    async move { request }
                },
            ));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            address,
            pages,
            queries,
            llm_requests,
            requests,
        }
    }

    fn settings(&self) -> Settings {
        let mut settings = Settings::defaults();
        settings.search.wikipedia_index_path = String::new();
        settings.search.local_index_path = String::new();
        settings.search.site_scoped_retry = false;
        settings.search.autocomplete = "none".into();
        settings.server.secret_key = "test".into();
        let mut engine = EngineConfig::new("mwmbl", "mwmbl", "mwm", &["general"]);
        engine.base_url = Some(format!("http://{}/api/v1", self.address));
        settings.engines = vec![engine];
        settings
    }

    fn enable_llm(&self, settings: &mut Settings) {
        settings.research.enabled = true;
        settings.research.base_url = format!("http://{}", self.address);
        settings.research.api_key = "test-key".into();
    }

    fn searcher(&self, settings: Settings) -> Searcher {
        let overrides = HOSTS.map(|host| (host.to_string(), self.address));
        let mut searcher = Searcher::new(settings).unwrap();
        searcher.page_reader =
            PageReader::new(&searcher.settings.outgoing, &overrides).expect("page reader");
        searcher
    }

    fn app_with(&self, settings: Settings) -> Router {
        router(AppState::new(self.searcher(settings)))
    }

    fn app(&self) -> Router {
        self.app_with(self.settings())
    }

    fn pages(&self) -> Vec<String> {
        self.pages.lock().unwrap().clone()
    }
}

fn get(uri: &str) -> Request<Body> {
    Request::builder().uri(uri).body(Body::empty()).unwrap()
}

fn post(body: &Value) -> Request<Body> {
    Request::post("/research")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, String) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn send_json(app: &Router, request: Request<Body>) -> Value {
    let (status, body) = send(app, request).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    serde_json::from_str(&body).unwrap()
}

fn urls(report: &Value) -> Vec<String> {
    report["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|source| {
            let url = url::Url::parse(source["url"].as_str().unwrap()).unwrap();
            format!("{}{}", url.host_str().unwrap(), url.path())
        })
        .collect()
}

#[tokio::test]
async fn a_plain_get_keeps_the_original_contract() {
    let fixture = Fixture::start().await;
    let report = send_json(&fixture.app(), get("/research?q=rust&max_queries=2")).await;

    assert_eq!(report["question"], "rust");
    assert_eq!(report["queries"], json!(["rust", "rust overview"]));
    assert_eq!(report["llm_used"], false);
    assert!(report["report"].is_null());
    assert!(report["elapsed_ms"].is_u64());
    assert_eq!(
        urls(&report),
        ["alpha.example/guide/ownership", "beta.example/borrowing"],
        "one page found by two queries is one source"
    );
    let content = report["sources"][0]["content"].as_str().unwrap();
    assert!(content.contains("exactly one owner"), "{content}");

    assert_eq!(report["status"], "complete");
    assert_eq!(report["truncated"], false);
    assert_eq!(report["depth"], 1);
    assert_eq!(report["stages_completed"], 1);
    assert_eq!(report["budget_usage"]["requests_used"], 4);
    assert_eq!(report["budget_usage"]["budget_exhausted"], false);
    for absent in [
        "stop_reason",
        "evidence",
        "extracted_records",
        "mapped_urls",
        "citation_checks",
    ] {
        assert!(report.get(absent).is_none(), "{absent}");
    }
}

#[tokio::test]
async fn depth_two_reads_extracts_follows_up_and_grounds_evidence() {
    let fixture = Fixture::start().await;
    let request = json!({"question": QUESTION, "max_queries": 1, "depth": 2});
    let report = send_json(&fixture.app(), post(&request)).await;

    assert_eq!(report["status"], "complete", "{report:#}");
    assert_eq!(report["stages_completed"], 2);
    assert_eq!(
        report["queries"],
        json!([QUESTION, "rust pinning"]),
        "the follow-up targets the term no source covered"
    );
    assert!(urls(&report).contains(&"gamma.example/pinning".to_string()));
    assert!(report.get("mapped_urls").is_none());

    let records = report["extracted_records"].as_array().unwrap();
    let jsonld = records.iter().find(|r| r["source"] == "jsonld").unwrap();
    assert_eq!(jsonld["fields"]["author.name"], "Ada");
    assert!(jsonld["url"].as_str().unwrap().contains("alpha.example"));
    let table = records.iter().find(|r| r["source"] == "table").unwrap();
    assert_eq!(table["fields"]["Form"], "shared");

    let sources = report["sources"].as_array().unwrap();
    let alpha = sources
        .iter()
        .find(|s| s["url"].as_str().unwrap().contains("alpha.example"))
        .unwrap();
    assert_eq!(alpha["published"], "2024-03-14T09:26:53Z");
    assert!(alpha["fetched_at"].is_string());

    let evidence = &report["evidence"];
    assert_eq!(evidence["independence"]["independent_clusters"], 3);
    let quotes = evidence["quotes"].as_array().unwrap();
    assert!(!quotes.is_empty());
    for quote in quotes {
        assert_eq!(quote["verified"], true);
        let source = sources
            .iter()
            .find(|s| s["source_id"] == quote["source_id"])
            .expect("a quote names a reported source");
        let check = verify_quote(
            quote["quote"].as_str().unwrap(),
            source["content"].as_str().unwrap(),
        );
        assert_eq!(check.status, VerificationStatus::ExactMatch);
    }
    let grounded = evidence["sources"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["source_id"] == alpha["source_id"])
        .unwrap();
    let timestamps = &grounded["timestamps"];
    assert_eq!(timestamps["published_at"], "2024-03-14T09:26:53Z");
    assert_eq!(timestamps["modified_at"], "2024-06-01T00:00:00Z");
    assert_eq!(timestamps["fetched_at"], alpha["fetched_at"]);
}

#[tokio::test]
async fn depth_three_maps_sites_and_crawls_within_their_rules() {
    let fixture = Fixture::start().await;
    let request = json!({"question": QUESTION, "max_queries": 1, "depth": 3});
    let report = send_json(&fixture.app(), post(&request)).await;

    assert_eq!(report["status"], "complete", "{report:#}");
    assert_eq!(report["stages_completed"], 3);
    let mapped = report["mapped_urls"].as_array().unwrap();
    assert!(
        mapped
            .iter()
            .any(|url| url.as_str().unwrap().ends_with("/about"))
    );
    assert!(
        mapped
            .iter()
            .all(|url| !url.as_str().unwrap().contains("pinning-elsewhere")),
        "a map stays on its origin"
    );

    let sources = report["sources"].as_array().unwrap();
    let crawled: Vec<&Value> = sources.iter().filter(|s| s["stage"] == 3).collect();
    assert_eq!(crawled.len(), 1, "{crawled:#?}");
    assert!(
        crawled[0]["url"]
            .as_str()
            .unwrap()
            .ends_with("/guide/pinning-in-rust")
    );
    assert!(
        crawled[0]["content"]
            .as_str()
            .unwrap()
            .contains("never moves")
    );
    let pages = fixture.pages();
    assert!(
        !pages.iter().any(|page| page.contains("/private/")),
        "{pages:?}"
    );
    assert!(
        !pages.iter().any(|page| page.contains("/about")),
        "{pages:?}"
    );
}

#[tokio::test]
async fn stage_three_fallback_only_follows_crawlable_links() {
    let fixture = Fixture::start().await;
    let report = send_json(
        &fixture.app(),
        get("/research?q=nofollow+pinning&depth=3&max_queries=1"),
    )
    .await;
    assert_eq!(report["stages_completed"], 3);
    assert!(
        urls(&report)
            .iter()
            .any(|url| url.ends_with("/pinning-allowed"))
    );
    assert!(
        fixture
            .pages()
            .iter()
            .all(|page| !page.contains("/pinning-hidden"))
    );
    assert!(
        report["mapped_urls"]
            .as_array()
            .unwrap()
            .iter()
            .all(|url| !url.as_str().unwrap().ends_with("/pinning-hidden"))
    );
}

#[tokio::test]
async fn stage_three_retains_the_map_when_a_later_sitemap_times_out() {
    let fixture = Fixture::start().await;
    let report = send_json(
        &fixture.app(),
        get("/research?q=sitemap+deadline+pinning&depth=3&max_queries=1&timeout_secs=1"),
    )
    .await;
    assert_eq!(report["status"], "partial", "{report}");
    assert_eq!(report["stop_reason"], "timeout", "{report}");
    assert!(
        fixture
            .pages()
            .iter()
            .any(|page| page.ends_with("/slow-sitemap.xml"))
    );
    assert_eq!(
        report["mapped_urls"],
        json!([format!(
            "http://sitemap.example:{}/pinning-retained",
            fixture.address.port()
        )])
    );
}

#[tokio::test]
async fn textless_pages_keep_structured_records_and_snippets() {
    let fixture = Fixture::start().await;
    let report = send_json(
        &fixture.app(),
        get("/research?q=textless&depth=2&max_queries=1"),
    )
    .await;
    assert_eq!(report["sources"][0]["content"], "Textless search snippet.");
    assert!(report["sources"][0]["fetched_at"].is_string(), "{report}");
    assert_eq!(
        report["extracted_records"][0]["fields"]["name"],
        "Structured only"
    );
}

#[tokio::test]
async fn generated_queries_stay_within_the_search_length_limit() {
    let fixture = Fixture::start().await;
    let question = "x".repeat(2048);
    let report = send_json(
        &fixture.app(),
        post(&json!({"question": question, "max_queries": 2})),
    )
    .await;
    let queries = report["queries"].as_array().unwrap();
    assert_eq!(queries.len(), 2);
    assert_eq!(queries[0], question);
    assert!(
        queries
            .iter()
            .all(|query| query.as_str().unwrap().chars().count() <= 2048)
    );
    let searched = fixture.queries.lock().unwrap();
    assert_eq!(searched.len(), queries.len());
    assert!(searched.iter().all(|query| queries.contains(&json!(query))));
}

#[tokio::test]
async fn caller_queries_replace_planning() {
    let fixture = Fixture::start().await;
    let request = json!({
        "question": "rust",
        "queries": ["rust pinning", "Rust Pinning", "borrow", "dropped"],
        "max_queries": 2,
    });
    let report = send_json(&fixture.app(), post(&request)).await;
    assert_eq!(report["queries"], json!(["rust pinning", "borrow"]));
    let mut searched = fixture.queries.lock().unwrap().clone();
    searched.sort();
    assert_eq!(searched, ["borrow", "rust pinning"]);
}

#[tokio::test]
async fn private_results_are_never_fetched_at_any_depth() {
    let fixture = Fixture::start().await;
    for depth in 1..=3 {
        let request = json!({"question": "rust private", "max_queries": 1, "depth": depth});
        let (status, body) = send(&fixture.app(), post(&request)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body.contains("Private snippet"), "{body}");
        assert!(!body.contains("PRIVATE_SENTINEL"), "{body}");
    }
    let pages = fixture.pages();
    assert!(
        !pages.iter().any(|page| page.contains("/secret")),
        "{pages:?}"
    );
}

/// Runs every depth over a populated index and expects no outbound request.
async fn assert_stays_local(fixture: &Fixture, mut settings: Settings) {
    fixture.enable_llm(&mut settings);
    let directory = tempfile::tempdir().unwrap();
    let index = rustxng::localindex::LocalIndex::open_for_write(directory.path()).unwrap();
    index
        .add(&rustxng::localindex::Page {
            url: &format!("http://alpha.example:{}/local", fixture.address.port()),
            title: QUESTION,
            body: "The local Rust ownership and pinning reference.",
            lang: "en",
            snippet: "Local Rust ownership and pinning.",
        })
        .unwrap();
    index.commit().unwrap();
    settings.search.local_index_path = directory.path().display().to_string();

    let app = fixture.app_with(settings);
    for depth in 1..=3 {
        let request = json!({"question": QUESTION, "depth": depth});
        let report = send_json(&app, post(&request)).await;
        assert_eq!(urls(&report), ["alpha.example/local"], "{report}");
        assert_eq!(report["llm_used"], false, "{report}");
        assert!(report["report"].is_null(), "{report}");
    }
    assert_eq!(fixture.requests.load(Ordering::Relaxed), 0);
}

#[tokio::test]
async fn a_local_only_instance_sends_no_request() {
    let fixture = Fixture::start().await;
    let mut settings = fixture.settings();
    settings.search.mode = Some(SearchMode::LocalOnly);
    assert_stays_local(&fixture, settings).await;
}

#[tokio::test]
async fn an_engine_free_instance_sends_no_request() {
    let fixture = Fixture::start().await;
    let mut settings = Settings::load_profile(None, Profile::Clean).unwrap();
    settings.search.wikipedia_index_path = String::new();
    settings.server.secret_key = "test".into();
    assert_eq!(settings.search.default_mode(), SearchMode::Hybrid);
    assert_stays_local(&fixture, settings).await;
}

#[tokio::test]
async fn a_request_budget_returns_what_was_gathered() {
    let fixture = Fixture::start().await;
    let request = json!({
        "question": QUESTION, "max_queries": 1, "depth": 3, "max_requests": 2,
    });
    let report = send_json(&fixture.app(), post(&request)).await;

    assert_eq!(report["status"], "partial");
    assert_eq!(report["truncated"], true);
    assert_eq!(report["stop_reason"], "request_budget");
    assert_eq!(report["stages_completed"], 1);
    assert_eq!(report["budget_usage"]["requests_used"], 2);
    assert_eq!(report["budget_usage"]["max_requests"], 2);
    assert_eq!(report["budget_usage"]["budget_exhausted"], true);
    assert_eq!(fixture.queries.lock().unwrap().len(), 1);
    assert_eq!(fixture.pages().len(), 1);

    let sources = report["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 2, "the unread source keeps its snippet");
    assert!(sources[0]["fetched_at"].is_string());
    assert!(sources[1].get("fetched_at").is_none());
    assert_eq!(report["evidence"]["sources"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn a_timeout_returns_what_was_gathered() {
    let fixture = Fixture::start().await;
    let started = Instant::now();
    let uri = "/research?q=slow+rust&max_queries=1&depth=2&timeout_secs=1";
    let report = send_json(&fixture.app(), get(uri)).await;
    assert!(started.elapsed() < Duration::from_secs(4));

    assert_eq!(report["status"], "partial");
    assert_eq!(report["stop_reason"], "timeout");
    assert_eq!(report["truncated"], true);
    let sources = report["sources"].as_array().unwrap();
    assert_eq!(sources.len(), 2);
    let content = |host: &str| {
        let source = sources
            .iter()
            .find(|s| s["url"].as_str().unwrap().contains(host))
            .unwrap();
        source["content"].as_str().unwrap().to_string()
    };
    assert_eq!(content("slow.example"), "Slow snippet about rust.");
    assert!(content("alpha.example").contains("exactly one owner"));
    assert!(report["elapsed_ms"].as_u64().unwrap() >= 1000);
}

#[tokio::test]
async fn a_token_budget_bounds_the_served_body() {
    let fixture = Fixture::start().await;
    let app = fixture.app();
    let full = send_json(&app, get("/research?q=rust+ownership&depth=2")).await;
    let full_tokens = full["budget_usage"]["tokens_used"].as_u64().unwrap() as usize;
    for (name, tokenizer) in [
        ("cl100k_base", PayloadTokenizer::Cl100kBase),
        ("o200k_base", PayloadTokenizer::O200kBase),
    ] {
        for max_tokens in [300, 700, 1_000] {
            assert!(max_tokens < full_tokens, "{full_tokens}");
            let uri = format!(
                "/research?q=rust+ownership&depth=2&max_tokens={max_tokens}&tokenizer={name}"
            );
            let (status, body) = send(&app, get(&uri)).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            let tokens = tokenizer.count(&body);
            assert!(tokens <= max_tokens, "{tokens} > {max_tokens}: {body}");
            let report: Value = serde_json::from_str(&body).unwrap();
            assert_eq!(report["budget_usage"]["tokens_used"], tokens);
            assert_eq!(report["budget_usage"]["max_tokens"], max_tokens);
            assert_eq!(report["stop_reason"], "token_budget");
            assert_eq!(report["truncated"], true);
            assert!(urls(&report)[0].starts_with("alpha.example"));
        }
    }
}

#[tokio::test]
async fn cancellation_stops_promptly_with_partial_results() {
    let fixture = Fixture::start().await;
    let searcher = fixture.searcher(fixture.settings());
    let options = ResearchRequest {
        question: "slow rust".into(),
        max_queries: Some(1),
        depth: Some(3),
        ..Default::default()
    }
    .resolve(&searcher.settings.research)
    .unwrap();
    let (handle, token) = CancelHandle::new();
    let (sender, mut events) = mpsc::channel(64);
    let started = Instant::now();
    let run = execute(&searcher, &options, token, EventSink::new(sender));
    let cancel = async {
        while let Some(event) = events.recv().await {
            // One page is in, the slow one still hangs.
            if matches!(event, ResearchEvent::Source { fetched: true, .. }) {
                handle.cancel();
            }
        }
    };
    let (report, ()) = tokio::join!(run, cancel);

    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(report.status, ResearchStatus::Cancelled);
    assert_eq!(report.stop_reason.as_deref(), Some("cancelled"));
    assert!(report.truncated);
    assert!(!report.budget_usage.budget_exhausted);
    assert_eq!(report.stages_completed, 1);
    assert_eq!(report.sources.len(), 2);
    assert!(
        report
            .sources
            .iter()
            .any(|source| source.fetched_at.is_some())
    );
}

/// Parses SSE frames into (event, data) pairs, skipping keep-alives.
fn sse_frames(body: &str) -> Vec<(String, Value)> {
    body.split("\n\n")
        .filter_map(|frame| {
            let field = |name: &str| frame.lines().find_map(|line| line.strip_prefix(name));
            let event = field("event: ")?.to_string();
            Some((event, serde_json::from_str(field("data: ")?).unwrap()))
        })
        .collect()
}

#[tokio::test]
async fn sse_streams_typed_events_and_ends_with_the_report() {
    let fixture = Fixture::start().await;
    let app = fixture.app();
    let uri = "/research?q=rust+ownership&max_queries=1&depth=2";
    let mut by_accept = get(uri);
    let accept = "text/html, text/event-stream;q=0.9".parse().unwrap();
    by_accept.headers_mut().insert(header::ACCEPT, accept);
    let by_body = post(&json!({
        "question": "rust ownership", "max_queries": 1, "depth": 2, "stream": true,
    }));
    for request in [by_accept, get(&format!("{uri}&stream=1")), by_body] {
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/event-stream"
        );
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let frames = sse_frames(std::str::from_utf8(&bytes).unwrap());

        for (event, data) in &frames {
            assert_eq!(data["type"], event.as_str());
        }
        let kinds: Vec<&str> = frames.iter().map(|(event, _)| event.as_str()).collect();
        for kind in ["stage", "query", "source", "evidence"] {
            assert!(kinds.contains(&kind), "{kind} missing: {kinds:?}");
        }
        assert_eq!(kinds[0], "stage");
        assert_eq!(kinds.iter().filter(|kind| **kind == "done").count(), 1);
        let (last, done) = frames.last().unwrap();
        assert_eq!(last, "done");
        assert_eq!(done["report"]["status"], "complete");
        assert_eq!(done["report"]["sources"].as_array().unwrap().len(), 2);
    }
}

#[tokio::test]
async fn ndjson_streams_one_event_per_line() {
    let fixture = Fixture::start().await;
    let app = fixture.app();
    let uri = "/research?q=rust&max_queries=1";
    let mut by_accept = get(uri);
    let accept = "application/x-ndjson".parse().unwrap();
    by_accept.headers_mut().insert(header::ACCEPT, accept);
    for request in [by_accept, get(&format!("{uri}&stream_format=ndjson"))] {
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "application/x-ndjson"
        );
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let events: Vec<Value> = std::str::from_utf8(&bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(events.last().unwrap()["type"], "done");
    }
}

#[tokio::test]
async fn a_dropped_stream_cancels_the_run_and_frees_its_slot() {
    let fixture = Fixture::start().await;
    let mut settings = fixture.settings();
    settings.research.max_concurrency = 1;
    let app = fixture.app_with(settings);

    // A real connection, so the server itself has to notice the disconnect.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let served = app.clone();
    tokio::spawn(async move { axum::serve(listener, served).await.unwrap() });
    let uri = format!("http://{address}/research?q=slow+rust&max_queries=1&stream=1");
    let mut response = reqwest::get(uri).await.unwrap();
    let first = response.chunk().await.unwrap().unwrap();
    assert!(first.starts_with(b"event: stage"));
    // Wait until the slow page holds the run.
    tokio::time::timeout(Duration::from_secs(3), async {
        while !fixture.pages().iter().any(|page| page.contains("/slow")) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("slow page request started");
    let (status, text) = send(&app, get("/research?q=rust")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");

    let dropped = Instant::now();
    drop(response);
    loop {
        let (status, _) = send(&app, get("/research?q=rust&max_queries=1")).await;
        if status == StatusCode::OK {
            break;
        }
        assert!(
            dropped.elapsed() < Duration::from_secs(3),
            "the abandoned run still holds its slot"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn synthesised_citations_are_checked_against_the_sources() {
    let fixture = Fixture::start().await;
    let mut settings = fixture.settings();
    fixture.enable_llm(&mut settings);
    let report = send_json(
        &fixture.app_with(settings),
        get("/research?q=rust+ownership&depth=2"),
    )
    .await;

    assert_eq!(report["llm_used"], true);
    assert_eq!(report["queries"][0], "rust ownership");
    let checks = report["citation_checks"].as_array().unwrap();
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0]["citation"], "[1]");
    assert_eq!(checks[0]["supported"], true);
    assert_eq!(checks[1]["citation"], "[7]");
    assert_eq!(checks[1]["in_range"], false);
}

#[tokio::test]
async fn planning_and_synthesis_share_the_request_budget() {
    let fixture = Fixture::start().await;
    let mut settings = fixture.settings();
    fixture.enable_llm(&mut settings);
    let app = fixture.app_with(settings);
    for (max_requests, llm_requests) in [(4, 1), (5, 2)] {
        fixture.llm_requests.store(0, Ordering::Relaxed);
        let report = send_json(
            &app,
            post(&json!({"question": "rust ownership", "max_requests": max_requests})),
        )
        .await;
        assert_eq!(report["budget_usage"]["requests_used"], max_requests);
        assert_eq!(fixture.llm_requests.load(Ordering::Relaxed), llm_requests);
        assert_eq!(report["report"].is_string(), llm_requests == 2);
    }
}

#[tokio::test]
async fn invalid_input_is_a_json_400() {
    let fixture = Fixture::start().await;
    let app = fixture.app();
    let long = "x".repeat(2049);
    let mut requests = vec![
        get("/research"),
        get("/research?q=%20"),
        get(&format!("/research?q={long}")),
        get("/research?q=rust&depth=0"),
        get("/research?q=rust&depth=9"),
        get("/research?q=rust&depth=deep"),
        get("/research?q=rust&tokenizer=gpt"),
        get("/research?q=rust&max_tokens=1"),
        get("/research?q=rust&stream_format=xml"),
    ];
    for body in [
        json!({}),
        json!({"question": ""}),
        json!({"question": long}),
        json!({"question": "rust", "queries": [long]}),
        json!({"question": "rust", "depth": 0}),
        json!({"question": "rust", "depth": 9}),
        json!({"question": "rust", "depth": "deep"}),
        json!({"question": "rust", "tokenizer": "gpt", "stream": true}),
    ] {
        requests.push(post(&body));
    }
    requests.push(
        Request::post("/research")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{"))
            .unwrap(),
    );
    for request in requests {
        let label = format!("{} {}", request.method(), request.uri());
        let (status, body) = send(&app, request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{label}: {body}");
        let json: Value = serde_json::from_str(&body).unwrap();
        assert!(json["error"].is_string(), "{label}: {body}");
    }
    assert!(fixture.queries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn post_shares_the_rate_limiter() {
    let fixture = Fixture::start().await;
    let mut settings = fixture.settings();
    settings.server.limiter = LimiterSettings::Enabled(true);
    settings.server.limiter_max = 1;
    let app = fixture.app_with(settings);
    let request = json!({"question": "rust", "max_queries": 1});
    send_json(&app, post(&request)).await;
    let (status, body) = send(&app, post(&request)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
}
