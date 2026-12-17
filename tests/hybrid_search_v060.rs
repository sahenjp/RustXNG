// SPDX-License-Identifier: AGPL-3.0-or-later
//! Search modes over a real local index and a loopback engine that counts
//! every request it gets. No external network access.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::Body;
use axum::http::{Request, StatusCode, Uri, header};
use axum::response::IntoResponse;
use axum::{Json, Router};
use http_body_util::BodyExt;
use rmcp::model::{CallToolRequestParams, ErrorCode};
use rmcp::service::{RunningService, ServiceError};
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};
use tower::ServiceExt as _;

use rustxng::aggregator::{SearchRequest, SearchResponse, Searcher};
use rustxng::localindex::{LocalIndex, Page};
use rustxng::mcp::McpServer;
use rustxng::query::Query;
use rustxng::results::SearchResult;
use rustxng::settings::{EngineConfig, SearchMode, Settings};
use rustxng::web::{AppState, router};

/// A loopback server that is the engine and the embeddings endpoint at once.
struct External {
    address: std::net::SocketAddr,
    requests: Arc<AtomicUsize>,
}

impl External {
    async fn start(results: &[(&str, &str)]) -> Self {
        Self::start_with_scoped(results, results).await
    }

    async fn start_with_scoped(results: &[(&str, &str)], scoped: &[(&str, &str)]) -> Self {
        fn payload(results: &[(&str, &str)]) -> Value {
            Value::Array(
                results
                    .iter()
                    .map(|(url, title)| {
                        json!({
                            "url": url,
                            "title": [{"value": title}],
                            "extract": [{"value": "The needle as the web sees it."}],
                        })
                    })
                    .collect(),
            )
        }
        let results = payload(results);
        let scoped = payload(scoped);
        let requests = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&requests);
        let app = Router::new().fallback(move |uri: Uri| {
            counter.fetch_add(1, Ordering::SeqCst);
            let body = match uri.path() {
                "/api/v1/search/" => {
                    let is_scoped =
                        url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes())
                            .any(|(_, value)| value.starts_with("site:"));
                    if is_scoped {
                        scoped.clone()
                    } else {
                        results.clone()
                    }
                }
                _ => json!({"data": []}),
            };
            async move { Json(body).into_response() }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { address, requests }
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }
}

/// Index `matching` pages about the needle next to unrelated pages, which
/// give the matching terms a realistic BM25 weight.
fn build_index(path: &Path, matching: &[&str]) {
    let index = LocalIndex::open_for_write(path).unwrap();
    let add = |url: &str, title: &str, body: &str| {
        index
            .add(&Page {
                url,
                title,
                body,
                lang: "en",
                snippet: "",
            })
            .unwrap();
    };
    for (number, url) in matching.iter().enumerate() {
        let title = format!("Needle chapter {number}");
        add(url, &title, "The needle reference, as kept by needlehub.");
    }
    for number in 0..40 {
        let url = format!("https://filler.example/{number}");
        add(&url, "Haystack", "Only dry straw is described here.");
    }
    index.commit().unwrap();
}

const STRONG: [&str; 6] = [
    "https://docs.example/one",
    "https://docs.example/two",
    "https://docs.example/three",
    "https://docs.example/four",
    "https://docs.example/five",
    "https://docs.example/six",
];

fn settings(external: &External, index: &Path) -> Settings {
    let mut settings = Settings::defaults();
    let base = format!("http://{}/api/v1", external.address);
    // The second engine is only asked when a query names it.
    settings.engines = [("mwmbl", "mwm", "general"), ("needlehub", "nh", "it")]
        .into_iter()
        .map(|(name, shortcut, category)| {
            let mut engine = EngineConfig::new(name, "mwmbl", shortcut, &[category]);
            engine.base_url = Some(base.clone());
            engine.timeout = Some(2.0);
            engine
        })
        .collect();
    settings.search.local_index_path = index.display().to_string();
    settings.search.wikipedia_index_path.clear();
    settings.search.timeout_limit = 2.0;
    settings.search.site_scoped_retry = true;
    settings.search.embedding_url = format!("http://{}", external.address);
    settings.server.secret_key = "test".into();
    settings
}

async fn search(searcher: &Searcher, text: &str, mode: Option<SearchMode>) -> SearchResponse {
    let mut request = SearchRequest::new(Query::parse(text, &searcher.registry, &[]));
    request.mode = mode;
    searcher.search(request).await
}

fn find<'a>(response: &'a SearchResponse, part: &str) -> Vec<&'a SearchResult> {
    response
        .results
        .iter()
        .filter(|result| result.url.contains(part))
        .collect()
}

async fn get_json(app: &Router, uri: &str) -> (StatusCode, Value) {
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&body).unwrap())
}

#[tokio::test]
async fn local_only_sends_no_request_on_an_instance_with_engines() {
    let external = External::start(&[("https://web.example/needle", "Web needle")]).await;
    let directory = tempfile::tempdir().unwrap();
    build_index(directory.path(), &STRONG[..2]);
    let searcher = Searcher::new(settings(&external, directory.path())).unwrap();

    // Plain, naming a routable source, naming a canonical site and an engine bang.
    for text in ["needle", "needlehub needle", "python needle", "!mwm needle"] {
        let mut request = SearchRequest::new(Query::parse(text, &searcher.registry, &[]));
        request.mode = Some(SearchMode::LocalOnly);
        request.include_raw_content = true;
        let response = searcher.search(request).await;
        assert_eq!(response.error, None, "{text}");
        assert_eq!(response.engines, ["local_index"], "{text}");
        assert_eq!(response.search_mode, Some(SearchMode::LocalOnly));
        assert_eq!(response.fallback_used, Some(false));
        for result in &response.results {
            assert_eq!(result.source_family.as_deref(), Some("local"));
            assert_eq!(result.raw_content, None);
            assert_eq!(result.raw_content_status.as_deref(), Some("not_requested"));
        }
    }
    let response = search(&searcher, "needle", Some(SearchMode::LocalOnly)).await;
    assert_eq!(response.results.len(), 2);
    assert_eq!(external.requests(), 0);

    // The same instance does reach the engine without the mode.
    search(&searcher, "needle", None).await;
    assert!(external.requests() > 0);
}

#[tokio::test]
async fn local_only_skips_wikidata_and_network_answerers() {
    use tokio::io::{AsyncBufReadExt, BufReader};

    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let attempted = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed = Arc::clone(&attempted);
    tokio::spawn(async move {
        while let Ok((socket, _)) = proxy.accept().await {
            let mut line = String::new();
            if BufReader::new(socket).read_line(&mut line).await.is_ok() {
                observed.lock().unwrap().push(line);
            }
        }
    });

    let article = "https://en.wikipedia.org/wiki/Python_(programming_language)";
    let external = External::start(&[(article, "Needle chapter 0")]).await;
    let directory = tempfile::tempdir().unwrap();
    build_index(directory.path(), &[article]);

    for mode in [Some(SearchMode::LocalOnly), None] {
        let mut configured = settings(&external, directory.path());
        configured.search.mode = mode;
        configured.search.official_sites = true;
        configured.search.official_sites_wait_ms = 1_000;
        configured.engines[0].name = "wikipedia".into();
        configured
            .outgoing
            .proxies
            .insert("https".into(), proxy_url.clone());
        let searcher = Searcher::new(configured).unwrap();
        let request_mode = if mode.is_some() {
            SearchMode::Hybrid
        } else {
            SearchMode::LocalOnly
        };
        for query in ["needle", "python needle", "weather needle"] {
            let mut request = SearchRequest::new(Query::parse(query, &searcher.registry, &[]));
            request.mode = Some(request_mode);
            request.include_raw_content = true;
            let response = searcher.search(request).await;
            assert_eq!(response.engines, ["local_index"], "{query}");
            assert!(response.answers.is_empty(), "{query}");
            assert!(response.results.iter().all(|result| {
                result.raw_content.is_none()
                    && result.raw_content_status.as_deref() == Some("not_requested")
            }));
        }
        assert_eq!(external.requests(), 0);
        assert!(attempted.lock().unwrap().is_empty());
        if mode.is_none() {
            search(&searcher, "weather needle", Some(SearchMode::Hybrid)).await;
        }
    }
    let attempted = attempted.lock().unwrap();
    assert!(
        attempted
            .iter()
            .any(|line| line.contains("query.wikidata.org:443")),
        "{attempted:?}"
    );
    assert!(
        attempted
            .iter()
            .any(|line| line.contains("geocoding-api.open-meteo.com:443")),
        "{attempted:?}"
    );
}

#[tokio::test]
async fn strict_engine_names_stay_strict_in_local_only() {
    let external = External::start(&[]).await;
    let directory = tempfile::tempdir().unwrap();
    build_index(directory.path(), &STRONG);
    let searcher = Searcher::new(settings(&external, directory.path())).unwrap();
    for (name, accepted) in [("local_index", true), ("mwmbl", false)] {
        let mut request = SearchRequest::new(Query::parse("needle", &searcher.registry, &[]));
        request.mode = Some(SearchMode::LocalOnly);
        request.engines = vec![name.into()];
        request.strict_engines = true;
        let response = searcher.search(request).await;
        assert_eq!(response.error.is_none(), accepted, "{name}");
    }
    assert_eq!(external.requests(), 0);
}

#[tokio::test]
async fn local_first_with_strong_hits_sends_no_request() {
    let external = External::start(&[("https://web.example/needle", "Web needle")]).await;
    let directory = tempfile::tempdir().unwrap();
    build_index(directory.path(), &STRONG);
    let searcher = Searcher::new(settings(&external, directory.path())).unwrap();
    // The second query names a routable source, which must not be asked either.
    for text in ["needle", "needlehub needle"] {
        let response = search(&searcher, text, Some(SearchMode::LocalFirst)).await;
        assert_eq!(response.fallback_used, Some(false));
        assert_eq!(response.engines, ["local_index"]);
        assert_eq!(response.results.len(), STRONG.len());
        assert_eq!(response.timings.len(), 1);
    }
    assert_eq!(external.requests(), 0);
}

#[tokio::test]
async fn local_first_falls_back_and_merges_the_hits_it_already_has() {
    let external = External::start(&[
        (
            "https://www.docs.example/one/?utm_source=web",
            "Needle chapter 0",
        ),
        ("https://web.example/needle", "Web needle"),
    ])
    .await;
    let directory = tempfile::tempdir().unwrap();
    build_index(directory.path(), &STRONG[..2]);
    let searcher = Searcher::new(settings(&external, directory.path())).unwrap();

    let response = search(&searcher, "needle", Some(SearchMode::LocalFirst)).await;
    assert!(external.requests() > 0);
    assert_eq!(response.search_mode, Some(SearchMode::LocalFirst));
    assert_eq!(response.fallback_used, Some(true));
    assert_eq!(response.results.len(), 3, "{:?}", response.results);
    let families = ["docs.example/one", "docs.example/two", "web.example"].map(|part| {
        let found = find(&response, part);
        assert_eq!(found.len(), 1, "{part}");
        found[0].source_family.clone().unwrap()
    });
    assert_eq!(families, ["hybrid", "local", "external"]);

    let before = external.requests();
    let response = search(&searcher, "unindexedword", Some(SearchMode::LocalFirst)).await;
    assert!(external.requests() > before);
    assert_eq!(response.fallback_used, Some(true));
    assert_eq!(find(&response, "web.example").len(), 1);
}

#[tokio::test]
async fn local_first_falls_back_when_cross_host_reprints_distill_to_one_result() {
    let external = External::start(&[("https://web.example/needle", "Independent evidence")]).await;
    let directory = tempfile::tempdir().unwrap();
    let index = LocalIndex::open_for_write(directory.path()).unwrap();
    for number in 0..5 {
        index
            .add(&Page {
                url: &format!("https://publisher{number}.example/needle"),
                title: "Needle reference",
                body: "All five publishers reprinted the same needle reference.",
                lang: "en",
                snippet: "",
            })
            .unwrap();
    }
    index.commit().unwrap();
    let mut configured = settings(&external, directory.path());
    configured.search.local_first_min_score = 0.0;
    configured.search.embedding_url.clear();
    for fuzzy in [false, true] {
        configured.search.dedup_fuzzy = fuzzy;
        let searcher = Searcher::new(configured.clone()).unwrap();
        let before = external.requests();
        let local = search(&searcher, "needle", Some(SearchMode::LocalOnly)).await;
        assert_eq!(local.results.len(), 1);
        assert_eq!(local.results[0].merged_sources.len(), 4);
        let response = search(&searcher, "needle", Some(SearchMode::LocalFirst)).await;
        assert_eq!(response.fallback_used, Some(true));
        assert_eq!(response.results.len(), 2);
        assert!(external.requests() > before);
    }
}

#[tokio::test]
async fn the_maximum_local_first_threshold_works_with_one_index() {
    let external = External::start(&[]).await;
    let directory = tempfile::tempdir().unwrap();
    let urls: Vec<_> = (0..45)
        .map(|number| format!("https://publisher{number}.example/needle"))
        .collect();
    build_index(
        directory.path(),
        &urls.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    let mut configured = settings(&external, directory.path());
    configured.search.local_first_min_results = 40;
    configured.search.local_first_min_score = 0.0;
    configured.search.embedding_url.clear();
    let searcher = Searcher::new(configured).unwrap();
    let first = search(&searcher, "needle", Some(SearchMode::LocalFirst)).await;
    assert_eq!(first.fallback_used, Some(false));
    assert_eq!(first.results.len(), 40);
    assert!(first.paging);
    assert_eq!(external.requests(), 0);

    let mut request = SearchRequest::new(Query::parse("needle", &searcher.registry, &[]));
    request.mode = Some(SearchMode::LocalFirst);
    request.pageno = 2;
    let next = searcher.search(request).await;
    assert_eq!(next.results.len(), 5);
    assert!(!next.paging);
    assert!(next.results.iter().all(|result| {
        first
            .results
            .iter()
            .all(|previous| previous.url != result.url)
    }));
}

#[tokio::test]
async fn site_scoped_retry_adds_external_provenance_to_a_local_result() {
    let url = "https://docs.python.org/3/needle";
    let external = External::start_with_scoped(&[], &[(url, "Needle chapter 0")]).await;
    let directory = tempfile::tempdir().unwrap();
    let index = LocalIndex::open_for_write(directory.path()).unwrap();
    index
        .add(&Page {
            url,
            title: "Needle chapter 0",
            body: "Python needle reference documentation.",
            lang: "en",
            snippet: "",
        })
        .unwrap();
    index.commit().unwrap();
    let mut configured = settings(&external, directory.path());
    configured.search.embedding_url.clear();
    let searcher = Searcher::new(configured).unwrap();

    let response = search(&searcher, "python needle", Some(SearchMode::Hybrid)).await;
    let found = find(&response, "docs.python.org/3/needle");
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].engines, ["local_index", "mwmbl"]);
    assert_eq!(found[0].positions.len(), found[0].engines.len());
    assert_eq!(found[0].source_family.as_deref(), Some("hybrid"));
    assert_eq!(external.requests(), 2);
}

#[tokio::test]
async fn local_first_falls_back_when_hits_are_many_but_weak() {
    let external = External::start(&[("https://web.example/needle", "Web needle")]).await;
    let directory = tempfile::tempdir().unwrap();
    build_index(directory.path(), &STRONG);
    let mut settings = settings(&external, directory.path());
    settings.search.mode = Some(SearchMode::LocalFirst);
    settings.search.local_first_min_score = 1000.0;
    let searcher = Searcher::new(settings).unwrap();
    let response = search(&searcher, "needle", None).await;
    assert_eq!(response.fallback_used, Some(true));
    assert!(external.requests() > 0);
}

#[tokio::test]
async fn hybrid_merges_duplicates_times_the_index_and_applies_its_weight() {
    let external = External::start(&[
        (
            "http://www.docs.example/one/?utm_source=web",
            "Needle chapter 0",
        ),
        ("https://web.example/needle", "Web needle"),
    ])
    .await;
    let directory = tempfile::tempdir().unwrap();
    build_index(directory.path(), &STRONG[..2]);

    let mut scores = Vec::new();
    for weight in [1.0, 10.0] {
        let mut settings = settings(&external, directory.path());
        settings.search.local_index_weight = weight;
        let searcher = Searcher::new(settings).unwrap();
        let response = search(&searcher, "needle", Some(SearchMode::Hybrid)).await;
        let shared = find(&response, "docs.example/one");
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].engines, ["mwmbl", "local_index"]);
        assert_eq!(shared[0].source_family.as_deref(), Some("hybrid"));
        let timing = response
            .timings
            .iter()
            .find(|timing| timing.engine == "local_index")
            .expect("index timing");
        assert!(timing.total > 0.0);
        scores.push((
            find(&response, "docs.example/two")[0].score,
            find(&response, "web.example")[0].score,
        ));
    }
    assert!(scores[1].0 > scores[0].0, "{scores:?}");
    assert_eq!(scores[1].1, scores[0].1, "external scores do not move");
}

#[tokio::test]
async fn external_only_leaves_the_index_out_unless_it_is_named() {
    let external = External::start(&[("https://web.example/needle", "Web needle")]).await;
    let directory = tempfile::tempdir().unwrap();
    build_index(directory.path(), &STRONG);
    let searcher = Searcher::new(settings(&external, directory.path())).unwrap();
    let response = search(&searcher, "needle", Some(SearchMode::ExternalOnly)).await;
    assert_eq!(response.engines, ["mwmbl"]);
    let before = external.requests();
    let named = search(
        &searcher,
        "!local_index needle",
        Some(SearchMode::ExternalOnly),
    )
    .await;
    assert_eq!(named.engines, ["local_index"]);
    assert_eq!(external.requests(), before);
}

#[tokio::test]
async fn a_request_cannot_widen_a_local_only_instance() {
    let external = External::start(&[("https://web.example/needle", "Web needle")]).await;
    let directory = tempfile::tempdir().unwrap();
    build_index(directory.path(), &STRONG);
    let mut configured = settings(&external, directory.path());
    configured.search.mode = Some(SearchMode::LocalOnly);
    let mut clean = settings(&external, directory.path());
    clean.engines.clear();
    for settings in [configured, clean] {
        let searcher = Searcher::new(settings).unwrap();
        let app = router(AppState::new(searcher));
        for mode in SearchMode::ALL {
            for engines in ["", "&engines=mwmbl"] {
                let uri = format!(
                    "/search?q=needle&format=json&include_raw_content=1&mode={mode}{engines}"
                );
                let (status, body) = get_json(&app, &uri).await;
                assert_eq!(status, StatusCode::OK, "{uri}: {body}");
                assert_eq!(body["search_mode"], "local_only", "{uri}");
                assert_eq!(body["results"][0]["source_family"], "local", "{uri}");
            }
        }
    }
    assert_eq!(external.requests(), 0);
}

#[tokio::test]
async fn http_validates_the_mode_and_keeps_the_default_body_unchanged() {
    let external = External::start(&[("https://web.example/needle", "Web needle")]).await;
    let directory = tempfile::tempdir().unwrap();
    build_index(directory.path(), &STRONG[..1]);
    let searcher = Searcher::new(settings(&external, directory.path())).unwrap();
    let app = router(AppState::new(searcher));

    let (status, body) = get_json(&app, "/search?q=needle&format=json&mode=bogus").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body["error"].as_str().unwrap().contains("bogus"), "{body}");
    assert_eq!(external.requests(), 0);

    for uri in [
        "/search?q=needle&format=json",
        "/search?q=needle&format=json&mode=",
    ] {
        let (status, body) = get_json(&app, uri).await;
        assert_eq!(status, StatusCode::OK);
        assert!(body.get("search_mode").is_none(), "{body}");
        assert!(body.get("fallback_used").is_none(), "{body}");
        for result in body["results"].as_array().unwrap() {
            let local = result["engine"] == "local_index";
            assert_eq!(result.get("source_family").is_some(), local, "{result}");
        }
    }

    let uri = "/search?q=needle&format=json&full=1&mode=local_first";
    let (_, body) = get_json(&app, uri).await;
    assert_eq!(body["search_mode"], "local_first");
    assert_eq!(body["fallback_used"], true);
    let timings = body["timings"].as_array().unwrap();
    assert!(timings.iter().any(|entry| entry["engine"] == "local_index"));
}

#[tokio::test]
async fn html_paging_links_keep_the_mode() {
    let external = External::start(&[]).await;
    let directory = tempfile::tempdir().unwrap();
    let urls: Vec<String> = (0..25)
        .map(|number| format!("https://docs.example/{number}"))
        .collect();
    let urls: Vec<&str> = urls.iter().map(String::as_str).collect();
    build_index(directory.path(), &urls);
    let searcher = Searcher::new(settings(&external, directory.path())).unwrap();
    let request = Request::builder()
        .uri("/search?q=needle&mode=local_only")
        .body(Body::empty())
        .unwrap();
    let response = router(AppState::new(searcher))
        .oneshot(request)
        .await
        .unwrap();
    let content_type = response.headers()[header::CONTENT_TYPE].clone();
    assert!(content_type.to_str().unwrap().starts_with("text/html"));
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let html = scraper::Html::parse_document(&String::from_utf8_lossy(&body));
    let links = scraper::Selector::parse("a[href*='pageno=2']").unwrap();
    let next = html.select(&links).next().expect("a next page");
    assert!(next.attr("href").unwrap().contains("mode=local_only"));
    assert_eq!(external.requests(), 0);
}

#[tokio::test]
async fn local_only_readiness_changes_when_the_last_index_is_removed() {
    let external = External::start(&[]).await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("wiki");
    let mut configured = settings(&external, &directory.path().join("missing"));
    configured.search.mode = Some(SearchMode::LocalOnly);
    configured.search.wikipedia_index_path = path.display().to_string();
    let state = AppState::new(Searcher::new(configured).unwrap());
    let searcher = Arc::clone(&state.searcher);
    let app = router(state);

    let (status, body) = get_json(&app, "/readyz").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["ready"], false);
    assert_eq!(body["local_index"], false);
    assert!(body["engines"].as_u64().unwrap() > 0);
    assert_eq!(body["reasons"], json!(["no local index is available"]));

    build_index(&path, &["https://en.wikipedia.org/wiki/Needle"]);
    searcher.reload_local_indexes();
    let (status, body) = get_json(&app, "/readyz").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["ready"], true);
    assert_eq!(body["local_index"], true);
    assert!(body["engines"].as_u64().unwrap() > 0);

    // Windows prevents renaming directories while Tantivy holds mmap handles open.
    #[cfg(unix)]
    {
        std::fs::rename(&path, directory.path().join("removed-wiki")).unwrap();
        searcher.reload_local_indexes();
        let (status, body) = get_json(&app, "/readyz").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["ready"], false);
        assert_eq!(body["local_index"], false);
        assert!(body["engines"].as_u64().unwrap() > 0);
        assert_eq!(body["reasons"], json!(["no local index is available"]));
    }
}

#[tokio::test]
async fn a_reload_picks_up_new_replaced_and_removed_indexes() {
    let external = External::start(&[]).await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("index");
    let searcher = Searcher::new(settings(&external, &path)).unwrap();
    let local = Some(SearchMode::LocalOnly);
    assert!(!searcher.local_index.is_some());
    assert!(search(&searcher, "needle", local).await.error.is_some());

    build_index(&path, &STRONG[..1]);
    assert!(search(&searcher, "needle", local).await.error.is_some());
    searcher.reload_local_indexes();
    assert_eq!(search(&searcher, "needle", local).await.results.len(), 1);

    // In-place commits refresh without renaming open mmap files on Windows.
    build_index(&path, &STRONG[..3]);
    searcher.reload_local_indexes();
    assert_eq!(search(&searcher, "needle", local).await.results.len(), 3);

    #[cfg(unix)]
    {
        std::fs::rename(&path, directory.path().join("old")).unwrap();
        build_index(&path, &STRONG[..3]);
        searcher.reload_local_indexes();
        assert_eq!(search(&searcher, "needle", local).await.results.len(), 3);

        // A broken rebuild must not take the working index out of service.
        std::fs::rename(&path, directory.path().join("older")).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("meta.json"), "not an index").unwrap();
        searcher.reload_local_indexes();
        assert_eq!(search(&searcher, "needle", local).await.results.len(), 3);

        std::fs::remove_dir_all(&path).unwrap();
        searcher.reload_local_indexes();
        assert!(!searcher.local_index.is_some());
    }
}

async fn connect(searcher: Searcher) -> RunningService<RoleClient, ()> {
    let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
    let server = McpServer::new(Arc::new(searcher)).unwrap();
    tokio::spawn(async move {
        let running = server.serve(server_transport).await.expect("server");
        let _ = running.waiting().await;
    });
    ().serve(client_transport).await.expect("client")
}

fn search_call(arguments: Value) -> CallToolRequestParams {
    let Value::Object(arguments) = arguments else {
        panic!("arguments must be an object")
    };
    CallToolRequestParams::new("search").with_arguments(arguments)
}

#[tokio::test]
async fn mcp_search_runs_the_requested_mode() {
    let external = External::start(&[("https://web.example/needle", "Web needle")]).await;
    let directory = tempfile::tempdir().unwrap();
    build_index(directory.path(), &STRONG);
    let searcher = Searcher::new(settings(&external, directory.path())).unwrap();
    let client = connect(searcher).await;

    for mode in ["local_only", "local_first"] {
        let call = search_call(json!({"query": "needle", "limit": 10, "mode": mode}));
        let result = client.call_tool(call).await.unwrap();
        let output = result.structured_content.expect("structured content");
        assert_eq!(output["search_mode"], mode);
        assert_eq!(output["fallback_used"], false);
        let results = output["results"].as_array().unwrap();
        assert_eq!(results.len(), STRONG.len());
        assert!(results.iter().all(|item| item["source_family"] == "local"));
    }
    assert_eq!(external.requests(), 0);

    let error = client
        .call_tool(search_call(json!({"query": "needle", "mode": "bogus"})))
        .await
        .unwrap_err();
    let ServiceError::McpError(error) = error else {
        panic!("expected invalid params, got {error:?}");
    };
    assert_eq!(error.code, ErrorCode::INVALID_PARAMS);
    assert_eq!(external.requests(), 0);

    let call = search_call(json!({"query": "unindexedword", "mode": "local_first"}));
    let result = client.call_tool(call).await.unwrap();
    let output = result.structured_content.expect("structured content");
    assert_eq!(output["fallback_used"], true);
    assert_eq!(output["results"][0]["source_family"], "external");

    let call = search_call(json!({"query": "unindexedword"}));
    let result = client.call_tool(call).await.unwrap();
    let output = result.structured_content.expect("structured content");
    assert!(output.get("search_mode").is_none());
    assert!(output["results"][0].get("source_family").is_none());
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn mcp_drops_mode_metadata_at_a_320_character_budget() {
    let external = External::start(&[("https://x.test/a", "X")]).await;
    let directory = tempfile::tempdir().unwrap();
    let mut configured = settings(&external, &directory.path().join("missing"));
    configured.search.embedding_url.clear();
    configured.plugins.disabled.push("hostnames".into());
    let searcher = Searcher::new(configured).unwrap();
    let client = connect(searcher).await;
    let full = client
        .call_tool(search_call(
            json!({"query": "needle", "mode": "external_only", "limit": 1}),
        ))
        .await
        .unwrap()
        .structured_content
        .unwrap();
    assert_eq!(full["search_mode"], "external_only");
    let mut args = json!({"query": "needle", "limit": 1, "max_payload_chars": 320});
    let plain = client.call_tool(search_call(args.clone())).await.unwrap();
    assert_ne!(plain.is_error, Some(true), "{plain:?}, full: {full}");

    args["mode"] = "external_only".into();
    let with_mode = client.call_tool(search_call(args)).await.unwrap();
    assert_ne!(with_mode.is_error, Some(true), "{with_mode:?}");
    let plain = plain.structured_content.unwrap();
    let output = with_mode.structured_content.unwrap();
    assert_eq!(output, plain);
    assert_eq!(output["results"][0]["url"], "https://x.test/a");
    assert!(!output["results"][0]["snippet"].as_str().unwrap().is_empty());
    assert!(serde_json::to_string(&output).unwrap().chars().count() <= 320);
    client.cancel().await.unwrap();
}
