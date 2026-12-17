// SPDX-License-Identifier: AGPL-3.0-or-later

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, Response, Uri, header};
use axum::{Router, routing::get};
use rustxng::budget::{Tokenizer, count_tokens};
use rustxng::content::{ChunkKind, chunk_markdown, render_document};
use rustxng::fetch::cache::{PageCache, ServedPage, ServedPageBody};
use rustxng::fetch::pdf::extract_document;
use rustxng::fetch::{PageReader, is_fetchable};
use rustxng::settings::Outgoing;
use scraper::Html;

fn markdown_of(html: &str) -> String {
    rustxng::content::main_markdown(&Html::parse_document(html), None, usize::MAX)
}

#[test]
fn readability_fallback_selects_dense_content_without_semantic_containers() {
    let prose = format!(
        "<p>{}</p><p>{}</p>",
        "This dense explanatory paragraph keeps the substance of the page. ".repeat(4),
        "A second paragraph adds more article prose for the density score. ".repeat(4)
    );
    let html = format!(
        "<html><body><div id=\"layout\"><div id=\"story\">{prose}</div>\
         <div id=\"menu\">{}</div></div></body></html>",
        "<a href=\"/nav\">Navigation link</a>".repeat(20)
    );
    let document = Html::parse_document(&html);
    let text = rustxng::content::main_text_limited(&document, usize::MAX);
    assert!(text.contains("dense explanatory paragraph"), "{text}");
    assert!(text.contains("second paragraph"), "{text}");
    assert!(!text.contains("Navigation link"), "{text}");
}

#[test]
fn density_fallback_can_replace_a_tiny_semantic_container() {
    let prose = "Substantial prose that belongs to the actual document body. ".repeat(12);
    let html = format!(
        "<html><body><article><p>Tiny.</p></article>\
         <div><p>{prose}</p><p>{prose}</p></div></body></html>"
    );
    let document = Html::parse_document(&html);
    let text = rustxng::content::main_text_limited(&document, usize::MAX);
    assert!(text.contains("Substantial prose"), "{text}");
    assert!(!text.contains("Tiny."), "{text}");
}

#[test]
fn non_article_aside_header_and_complementary_chrome_are_removed() {
    let prose = "The central explanation is long enough to win the density score. ".repeat(12);
    let html = format!(
        "<html><body><header>Site header chrome</header>\
         <aside>Outside aside chrome</aside><div role=\"complementary\">Complementary chrome</div>\
         <div><p>{prose}</p><p>{prose}</p></div></body></html>"
    );
    let document = Html::parse_document(&html);
    let text = rustxng::content::main_text_limited(&document, usize::MAX);
    assert!(text.contains("central explanation"), "{text}");
    for noise in [
        "Site header chrome",
        "Outside aside chrome",
        "Complementary chrome",
    ] {
        assert!(!text.contains(noise), "{noise} kept: {text}");
    }
}

#[test]
fn code_blocks_keep_language_and_drop_line_number_gutters() {
    let markdown = markdown_of(
        "<html><body><article><pre><code class=\"language-rust\">\
         <span class=\"lineno\">1</span>fn main() {\n\
         <span class=\"lineno\">2</span>    println!(\"hi\");\n\
         <span class=\"lineno\">3</span>}\n</code></pre></article></body></html>",
    );
    assert!(markdown.starts_with("```rust\n"), "{markdown}");
    assert!(markdown.contains("fn main()"), "{markdown}");
    assert!(!markdown.contains("\n1fn"), "{markdown}");
    assert!(!markdown.contains("line-number"), "{markdown}");

    let markdown = markdown_of(
        "<html><body><article><pre><code data-lang=\"python\">print('x')</code></pre>\
         <pre><code class=\"highlight-source-shell\">echo x</code></pre></article></body></html>",
    );
    assert!(markdown.contains("```python\nprint('x')"), "{markdown}");
    assert!(markdown.contains("```shell\necho x"), "{markdown}");
}

#[test]
fn markdown_supports_definition_figure_details_and_task_lists() {
    let markdown = markdown_of(
        "<html><body><article>\
         <dl><dt>port</dt><dd>The listening port.</dd><dt>bind</dt><dd>The bind address.</dd></dl>\
         <figure><img src=\"https://example.test/i.png\" alt=\"diagram\"><figcaption>Figure one.</figcaption></figure>\
         <details><summary>More detail</summary><p>Hidden explanation.</p></details>\
         <ul><li><input type=\"checkbox\" checked>done</li><li><input type=\"checkbox\">pending</li></ul>\
         </article></body></html>",
    );
    assert!(markdown.contains("port"), "{markdown}");
    assert!(markdown.contains(": The listening port."), "{markdown}");
    assert!(markdown.contains("*Figure one.*"), "{markdown}");
    assert!(markdown.contains("**More detail**"), "{markdown}");
    assert!(markdown.contains("Hidden explanation."), "{markdown}");
    assert!(markdown.contains("- [x] done"), "{markdown}");
    assert!(markdown.contains("- [ ] pending"), "{markdown}");
}

#[test]
fn tables_expand_colspans_and_detect_thead_td_headers() {
    let markdown = markdown_of(
        "<html><body><article><table>\
         <thead><tr><td>Name</td><td colspan=\"2\">Value</td></tr></thead>\
         <tbody><tr><td>a</td><td>1</td><td>2</td></tr>\
         <tr><td colspan=\"2\">wide</td><td>3</td></tr></tbody>\
         </table></article></body></html>",
    );
    let rows: Vec<&str> = markdown
        .lines()
        .filter(|line| line.starts_with('|'))
        .collect();
    assert!(rows.len() >= 4, "{markdown}");
    let columns: Vec<usize> = rows
        .iter()
        .map(|row| row.matches('|').count().saturating_sub(1))
        .collect();
    assert!(
        columns.iter().all(|count| *count == 3),
        "{columns:?}: {markdown}"
    );
    assert!(rows[1].contains("---"), "{markdown}");
}

fn char_slice(text: &str, start: usize, end: usize) -> String {
    text.chars().skip(start).take(end - start).collect()
}

#[test]
fn markdown_chunks_preserve_headings_structures_offsets_and_token_counts() {
    let markdown = concat!(
        "# Guide\n\n",
        "An introduction with several explanatory words for chunking.\n\n",
        "## Install\n\n",
        "Install the package with the package manager.\n\n",
        "```rust\nfn main() {\n    println!(\"hello\");\n}\n```\n\n",
        "| Name | Value |\n| --- | --- |\n| a | 1 |\n\n",
        "- first item\n- second item\n"
    );
    let chunks = chunk_markdown(markdown, 24, 4, Tokenizer::Cl100kBase);
    assert!(chunks.len() > 1, "{chunks:#?}");
    for chunk in &chunks {
        assert_eq!(
            chunk.text,
            char_slice(markdown, chunk.char_start, chunk.char_end)
        );
        assert_eq!(
            chunk.token_count,
            count_tokens(&chunk.text, Tokenizer::Cl100kBase),
            "{}",
            chunk.id
        );
        if chunk.text.contains("```rust") {
            assert!(chunk.text.contains("```\n"), "split code fence: {chunk:#?}");
            assert_eq!(chunk.text.matches("```").count() % 2, 0, "{chunk:#?}");
        }
    }
    let install = chunks
        .iter()
        .find(|chunk| chunk.text.contains("Install the package"))
        .expect("install chunk");
    assert_eq!(install.heading_path, ["Guide", "Install"]);
    assert!(matches!(install.kind, ChunkKind::Prose | ChunkKind::Mixed));
    let table = chunks
        .iter()
        .find(|chunk| chunk.text.contains("| Name | Value |"))
        .expect("table chunk");
    assert!(table.text.contains("| a | 1 |"), "split table: {table:#?}");
}

#[test]
fn markdown_chunks_use_character_offsets_and_keep_pipeless_tables_whole() {
    let markdown = concat!(
        "# ガイド\n\n",
        "日本語の導入文には複数の説明語句を含めます。\n\n",
        "Name | Value\n",
        "--- | ---\n",
        "alpha | 1\n",
        "beta | 2\n"
    );
    let chunks = chunk_markdown(markdown, 16, 0, Tokenizer::Cl100kBase);
    for chunk in &chunks {
        assert_eq!(
            chunk.text,
            char_slice(markdown, chunk.char_start, chunk.char_end)
        );
    }
    let table = chunks
        .iter()
        .find(|chunk| chunk.text.contains("Name | Value"))
        .expect("table chunk");
    assert_eq!(table.kind, ChunkKind::Table);
    assert!(table.text.contains("beta | 2"), "split table: {table:#?}");
    assert_eq!(table.heading_path, ["ガイド"]);
}

#[test]
fn markdown_chunks_overlap_only_whole_structural_blocks() {
    let markdown = "# H\n\nalpha beta gamma.\n\ndelta epsilon zeta.\n\neta theta iota.\n";
    let chunks = chunk_markdown(markdown, 10, 4, Tokenizer::Cl100kBase);
    assert!(chunks.len() > 1, "{chunks:#?}");
    for pair in chunks.windows(2) {
        let overlap = pair[0]
            .text
            .lines()
            .filter(|line| !line.trim().is_empty() && pair[1].text.contains(line))
            .count();
        assert!(overlap == 0 || pair[1].char_start < pair[0].char_end);
    }
}

#[test]
fn structured_documents_render_json_csv_tsv_and_markdown() {
    let json = render_document(
        "application/json; charset=utf-8",
        r#"[{"title":"One","url":"https://example.test/1"},{"title":"Two"}]"#,
        10_000,
    );
    assert!(json.markdown.starts_with("```json"), "{}", json.markdown);
    assert_eq!(json.records.len(), 2);
    assert_eq!(json.records[0]["title"], "One");
    assert!(!json.truncated);

    let csv = render_document("text/csv", "name,value\nalpha,1\n\"beta, two\",2\n", 10_000);
    assert!(
        csv.markdown.contains("| name | value |"),
        "{}",
        csv.markdown
    );
    assert!(
        csv.markdown.contains("| beta, two | 2 |"),
        "{}",
        csv.markdown
    );
    assert_eq!(csv.records[1]["name"], "beta, two");

    let tsv = render_document(
        "text/tab-separated-values",
        "name\tvalue\nalpha\t1\n",
        10_000,
    );
    assert_eq!(tsv.records[0]["value"], "1");

    let markdown = render_document("text/markdown", "# Title\n\nBody *kept*.\n", 10_000);
    assert_eq!(markdown.markdown, "# Title\n\nBody *kept*.\n");

    let truncated = render_document(
        "application/json",
        r#"{"long":"abcdefghijklmnopqrstuvwxyz"}"#,
        24,
    );
    assert!(truncated.truncated);
    assert!(
        truncated.markdown.trim_end().ends_with("```"),
        "{}",
        truncated.markdown
    );
}

#[test]
fn rss_atom_and_plain_xml_documents_render_entries() {
    let rss = render_document(
        "application/rss+xml",
        r#"<?xml version="1.0"?><rss><channel><item><title>First</title><link>https://example.test/a</link><description>Summary &amp; detail</description><pubDate>Thu, 01 Jan 2026 00:00:00 GMT</pubDate></item></channel></rss>"#,
        10_000,
    );
    assert!(rss.markdown.contains("## First"), "{}", rss.markdown);
    assert!(
        rss.markdown.contains("https://example.test/a"),
        "{}",
        rss.markdown
    );
    assert_eq!(rss.records[0]["title"], "First");

    let atom = render_document(
        "application/atom+xml",
        r#"<feed xmlns="http://www.w3.org/2005/Atom"><entry><title>Atom item</title><link href="https://example.test/atom"/><updated>2026-01-01T00:00:00Z</updated><summary>Atom summary</summary></entry></feed>"#,
        10_000,
    );
    assert!(atom.markdown.contains("## Atom item"), "{}", atom.markdown);
    assert_eq!(atom.records[0]["link"], "https://example.test/atom");

    let xml = render_document(
        "application/xml",
        "<root><value>plain</value></root>",
        10_000,
    );
    assert!(xml.markdown.contains("```xml"), "{}", xml.markdown);
}

fn two_page_pdf() -> Vec<u8> {
    let stream1 = b"BT /F1 18 Tf 100 700 Td (First page) Tj ET".to_vec();
    let stream2 = b"BT /F1 18 Tf 100 700 Td (Second page) Tj ET".to_vec();
    let objects: Vec<(usize, Vec<u8>)> = vec![
        (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
        (2, b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_vec()),
        (3, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 6 0 R >>".to_vec()),
        (4, b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 5 0 R >> >> /Contents 7 0 R >>".to_vec()),
        (5, b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec()),
        (6, [format!("<< /Length {} >>\nstream\n", stream1.len()).as_bytes(), &stream1, b"\nendstream"].concat()),
        (7, [format!("<< /Length {} >>\nstream\n", stream2.len()).as_bytes(), &stream2, b"\nendstream"].concat()),
    ];
    let mut pdf = b"%PDF-1.4\n".to_vec();
    let mut offsets = [0usize; 8];
    for (number, body) in objects {
        offsets[number] = pdf.len();
        pdf.extend_from_slice(format!("{number} 0 obj\n").as_bytes());
        pdf.extend_from_slice(&body);
        pdf.extend_from_slice(b"\nendobj\n");
    }
    let xref = pdf.len();
    pdf.extend_from_slice(b"xref\n0 8\n0000000000 65535 f \n");
    for offset in offsets.iter().skip(1) {
        pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    pdf.extend_from_slice(
        format!("trailer\n<< /Size 8 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
    );
    pdf
}

#[tokio::test]
async fn pdf_document_preserves_pages_and_paragraph_breaks() {
    let document = extract_document(two_page_pdf(), 10_000).await.unwrap();
    assert_eq!(document.page_count, 2);
    assert_eq!(document.pages[0], "First page");
    assert_eq!(document.pages[1], "Second page");
    assert!(document.text.contains('\x0c'), "{}", document.text);
    assert!(
        document.text.find("First page") < document.text.find("Second page"),
        "{}",
        document.text
    );
}

fn cached_page(body: &str) -> ServedPage {
    ServedPage {
        body: ServedPageBody::Text(body.into()),
        etag: Some("\"v1\"".into()),
        last_modified: None,
        media_type: "text/html".into(),
        final_url: "https://example.test/".into(),
        fetched_at: "2026-01-01T00:00:00Z".into(),
        x_robots_tag: None,
        link_header: None,
        redirect_hops: 0,
    }
}

#[test]
fn page_cache_is_byte_bounded_lru_and_ttl_aware() {
    let probe = PageCache::new(10_000, Duration::from_secs(60));
    probe.insert("one", cached_page(&"a".repeat(32)));
    let one_bytes = probe.bytes();

    let cache = PageCache::new(one_bytes + 1, Duration::from_secs(60));
    cache.insert("one", cached_page(&"a".repeat(32)));
    cache.insert("two", cached_page(&"b".repeat(32)));
    assert!(cache.bytes() <= cache.max_bytes());
    assert!(cache.get("one").is_none());
    assert!(cache.get("two").is_some());

    let expiring = PageCache::new(10_000, Duration::ZERO);
    expiring.insert("key", cached_page("body"));
    assert!(expiring.get("key").is_none());
    assert!(expiring.get_stale("key").is_some());
    assert!(expiring.refresh("key", Some("\"v2\""), None));
    assert_eq!(
        expiring.get_stale("key").and_then(|page| page.etag),
        Some("\"v2\"".into())
    );
}

async fn test_reader(
    app: Router,
) -> (
    PageReader,
    std::net::SocketAddr,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let reader =
        PageReader::new(&Outgoing::default(), &[("example.test".into(), address)]).unwrap();
    (reader, address, server)
}

#[tokio::test]
async fn page_cache_revalidates_stale_entries_with_304() {
    let calls = Arc::new(AtomicUsize::new(0));
    let conditional_hits = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let conditionals = conditional_hits.clone();
    let app = Router::new().fallback(get(move |uri: Uri, headers: HeaderMap| {
        let count = count.clone();
        let conditionals = conditionals.clone();
        async move {
            if uri.path() == "/robots.txt" {
                return Response::builder().status(404).body(Body::empty()).unwrap();
            }
            count.fetch_add(1, Ordering::SeqCst);
            let conditional = headers
                .get(header::IF_NONE_MATCH)
                .and_then(|value| value.to_str().ok())
                == Some("\"v1\"");
            if conditional {
                conditionals.fetch_add(1, Ordering::SeqCst);
                return Response::builder()
                    .status(304)
                    .header(header::ETAG, "\"v1\"")
                    .body(Body::empty())
                    .unwrap();
            }
            Response::builder()
                .header(header::CONTENT_TYPE, "text/html")
                .header(header::ETAG, "\"v1\"")
                .body(Body::from(
                    "<html><body><article><p>cached page text</p></article></body></html>",
                ))
                .unwrap()
        }
    }));
    let (reader, address, server) = test_reader(app).await;
    let reader = reader.with_cache_ttl(Duration::ZERO);
    let url = format!("http://example.test:{}/page", address.port());
    let first = reader.read(&url, 1000).await.unwrap();
    let second = reader.read(&url, 1000).await.unwrap();
    assert_eq!(first.text, second.text);
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(conditional_hits.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn page_cache_does_not_reuse_a_body_when_the_redirect_target_changes() {
    let redirect_calls = Arc::new(AtomicUsize::new(0));
    let redirects = redirect_calls.clone();
    let app = Router::new().fallback(get(move |uri: Uri, headers: HeaderMap| {
        let redirects = redirects.clone();
        async move {
            if uri.path() == "/robots.txt" {
                return Response::builder().status(404).body(Body::empty()).unwrap();
            }
            match uri.path() {
                "/jump" => {
                    let target = if redirects.fetch_add(1, Ordering::SeqCst) == 0 {
                        "/target-a"
                    } else {
                        "/target-b"
                    };
                    Response::builder()
                        .status(302)
                        .header(header::LOCATION, target)
                        .body(Body::empty())
                        .unwrap()
                }
                "/target-a" => Response::builder()
                    .header(header::CONTENT_TYPE, "text/html")
                    .header(header::ETAG, "\"v1\"")
                    .body(Body::from(
                        "<html><body><article><p>first target</p></article></body></html>",
                    ))
                    .unwrap(),
                "/target-b" if headers.contains_key(header::IF_NONE_MATCH) => {
                    Response::builder().status(304).body(Body::empty()).unwrap()
                }
                _ => Response::builder()
                    .header(header::CONTENT_TYPE, "text/html")
                    .body(Body::from(
                        "<html><body><article><p>second target</p></article></body></html>",
                    ))
                    .unwrap(),
            }
        }
    }));
    let (reader, address, server) = test_reader(app).await;
    let reader = reader.with_cache_ttl(Duration::ZERO);
    let url = format!("http://example.test:{}/jump", address.port());
    assert_eq!(
        &*reader.read(&url, 1000).await.unwrap().text,
        "first target"
    );
    assert_eq!(
        &*reader.read(&url, 1000).await.unwrap().text,
        "second target"
    );
    server.abort();
}

#[tokio::test]
async fn page_cache_honours_no_store_and_no_cache() {
    for directive in ["no-store", "no-cache", "private"] {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let app = Router::new().fallback(get(move |uri: Uri| {
            let count = count.clone();
            async move {
                if uri.path() == "/robots.txt" {
                    return Response::builder().status(404).body(Body::empty()).unwrap();
                }
                count.fetch_add(1, Ordering::SeqCst);
                Response::builder()
                    .header(header::CONTENT_TYPE, "text/html")
                    .header(header::CACHE_CONTROL, directive)
                    .body(Body::from(
                        "<html><body><article><p>uncached text</p></article></body></html>",
                    ))
                    .unwrap()
            }
        }));
        let (reader, address, server) = test_reader(app).await;
        let url = format!("http://example.test:{}/page", address.port());
        reader.read(&url, 1000).await.unwrap();
        reader.read(&url, 1000).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2, "{directive}");
        server.abort();
    }
}

#[tokio::test]
async fn page_cache_coalesces_concurrent_reads_of_the_same_url() {
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let app = Router::new().fallback(get(move |uri: Uri| {
        let count = count.clone();
        async move {
            if uri.path() == "/robots.txt" {
                return Response::builder().status(404).body(Body::empty()).unwrap();
            }
            count.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(100)).await;
            Response::builder()
                .header(header::CONTENT_TYPE, "text/html")
                .body(Body::from(
                    "<html><body><article><p>coalesced text</p></article></body></html>",
                ))
                .unwrap()
        }
    }));
    let (reader, address, server) = test_reader(app).await;
    let url = Arc::new(format!("http://example.test:{}/page", address.port()));
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let reader = reader.clone();
        let url = url.clone();
        tasks.push(tokio::spawn(async move { reader.read(&url, 1000).await }));
    }
    for task in tasks {
        let page = task.await.unwrap().unwrap();
        assert_eq!(&*page.text, "coalesced text");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn non_html_documents_are_accepted_and_rendered_by_page_reader() {
    let app = Router::new().fallback(get(|uri: Uri| async move {
        if uri.path() == "/robots.txt" {
            return Response::builder().status(404).body(Body::empty()).unwrap();
        }
        let (content_type, body) = match uri.path() {
            "/json" => ("application/json", r#"[{"title":"JSON title"}]"#),
            "/csv" => ("text/csv", "name,value\nalpha,1\n"),
            "/markdown" => ("text/markdown", "# Markdown title\n\nbody\n"),
            "/rss" => (
                "application/rss+xml",
                "<rss><channel><item><title>RSS title</title><link>https://example.test/</link></item></channel></rss>",
            ),
            _ => ("text/plain", "plain body"),
        };
        Response::builder()
            .header(header::CONTENT_TYPE, content_type)
            .body(Body::from(body))
            .unwrap()
    }));
    let (reader, address, server) = test_reader(app).await;
    for (path, expected) in [
        ("json", "JSON title"),
        ("csv", "| name | value |"),
        ("markdown", "# Markdown title"),
        ("rss", "## RSS title"),
    ] {
        let url = format!("http://example.test:{}/{path}", address.port());
        let page = reader.read(&url, 10_000).await.unwrap();
        assert!(page.text.contains(expected), "{path}: {}", page.text);
    }
    server.abort();
}

#[tokio::test]
async fn cache_never_stores_or_serves_ssrf_rejected_urls() {
    let reader = PageReader::new(&Outgoing::default(), &[]).unwrap();
    let error = reader
        .read("http://127.0.0.1:8080/private", 100)
        .await
        .unwrap_err();
    assert!(error.contains("only public"), "{error}");
    assert!(!is_fetchable(
        &reqwest::Url::parse("http://127.0.0.1/").unwrap()
    ));
    assert_eq!(reader.page_cache().len(), 0);
}
