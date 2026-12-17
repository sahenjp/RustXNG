//! Offline end-to-end lifecycle of the `rustxng-index` binary: upsert,
//! search, update, delete, verify, compact, backup, tamper detection,
//! restore, schema migration, embeddings and the help text.

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};

use rustxng::crawler::adaptive::AdaptivePolicy;
use rustxng::crawler::metadata::UrlMetaStore;

use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_rustxng-index");

fn run(args: &[&str]) -> Output {
    Command::new(BIN)
        .args(args)
        .output()
        .expect("rustxng-index must run")
}

fn ok(args: &[&str]) -> String {
    let output = run(args);
    assert!(
        output.status.success(),
        "args {args:?} failed with {:?}:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf-8 stdout")
}

fn json(text: &str) -> serde_json::Value {
    serde_json::from_str(text.trim()).expect("the command prints one JSON report")
}

fn search(index: &Path, query: &str) -> String {
    ok(&[
        "search",
        "--index",
        &index.to_string_lossy(),
        "--limit",
        "20",
        query,
    ])
}

fn upsert(index: &Path, url: &str, title: &str, body: &str, lang: &str) -> serde_json::Value {
    json(&ok(&[
        "upsert-url",
        url,
        "--index",
        &index.to_string_lossy(),
        "--title",
        title,
        "--body",
        body,
        "--lang",
        lang,
    ]))
}

fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// Flips one byte in the largest index file with the given extension.
fn corrupt(dir: &Path, extension: &str) {
    let path = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|found| found == extension))
        .max_by_key(|path| fs::metadata(path).unwrap().len())
        .expect("a segment file to corrupt");
    let mut bytes = fs::read(&path).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    fs::write(&path, bytes).unwrap();
}

#[test]
fn upsert_search_update_and_delete_pages_in_three_languages() {
    let dir = TempDir::new().unwrap();
    let index = dir.path().join("index");

    let report = upsert(
        &index,
        "https://example.com/en",
        "Async in Rust",
        "tokio async runtime tutorial for tasks and futures",
        "en",
    );
    assert_eq!(report["ok"], true);
    assert_eq!(report["documents"], 1);

    upsert(
        &index,
        "https://example.com/ja",
        "国土地理院",
        "地図と測量の情報を提供しています",
        "ja",
    );
    upsert(
        &index,
        "https://example.com/ko",
        "러스트 검색엔진",
        "러스트로 만든 메타 검색엔진은 빠릅니다",
        "ko",
    );

    let hits = search(&index, "tokio async runtime");
    assert!(hits.contains("https://example.com/en"), "{hits}");
    let hits = search(&index, "地図と測量");
    assert!(hits.contains("https://example.com/ja"), "{hits}");
    let hits = search(&index, "검색엔진");
    assert!(hits.contains("https://example.com/ko"), "{hits}");

    // An update replaces the document: the new text is found, the old is not.
    upsert(
        &index,
        "https://example.com/en",
        "Async in Rust",
        "channels and mpsc only",
        "en",
    );
    let hits = search(&index, "mpsc channels");
    assert!(hits.contains("https://example.com/en"), "{hits}");
    let hits = search(&index, "tokio futures tasks");
    assert!(!hits.contains("https://example.com/en"), "{hits}");

    // Deleting removes the document from search results.
    let report = json(&ok(&[
        "delete-url",
        "https://example.com/ko",
        "--index",
        &index.to_string_lossy(),
    ]));
    assert_eq!(report["deleted"], true);
    assert_eq!(report["documents"], 2);
    let hits = search(&index, "검색엔진");
    assert!(!hits.contains("https://example.com/ko"), "{hits}");
    assert!(hits.starts_with("0 hits"), "{hits}");
}

#[test]
fn verify_and_compact_report_json_and_keep_search_working() {
    let dir = TempDir::new().unwrap();
    let index = dir.path().join("index");
    upsert(
        &index,
        "https://example.com/a",
        "Alpha",
        "alpha bravo charlie",
        "en",
    );
    upsert(
        &index,
        "https://example.com/b",
        "Beta",
        "delta echo foxtrot",
        "en",
    );

    let report = json(&ok(&["verify", "--index", &index.to_string_lossy()]));
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["schema_version"], 4);
    assert_eq!(report["num_docs"], 2);

    let report = json(&ok(&["compact", "--index", &index.to_string_lossy()]));
    assert!(report["segments_after"].as_u64().unwrap() >= 1, "{report}");

    let report = json(&ok(&["verify", "--index", &index.to_string_lossy()]));
    assert_eq!(report["ok"], true, "{report}");
    let hits = search(&index, "alpha bravo");
    assert!(hits.contains("https://example.com/a"), "{hits}");
}

#[test]
fn backup_restore_rejects_a_tampered_backup_and_recovers_a_corrupt_index() {
    let dir = TempDir::new().unwrap();
    let index = dir.path().join("index");
    upsert(
        &index,
        "https://example.com/keep",
        "Keep",
        "recoverablevalue never lost",
        "en",
    );
    upsert(
        &index,
        "https://example.com/other",
        "Other",
        "secondvalue page",
        "en",
    );

    let backup = dir.path().join("backup");
    let manifest = json(&ok(&[
        "backup",
        "--index",
        &index.to_string_lossy(),
        backup.to_str().unwrap(),
    ]));
    assert_eq!(manifest["num_docs"], 2, "{manifest}");
    assert!(backup.join("backup-manifest.json").is_file());

    // A tampered copy of the backup is rejected.
    let tampered = dir.path().join("backup-tampered");
    copy_dir(&backup, &tampered);
    corrupt(&tampered, "store");
    let output = run(&[
        "restore",
        "--index",
        &index.to_string_lossy(),
        tampered.to_str().unwrap(),
    ]);
    assert!(
        !output.status.success(),
        "a tampered backup must be rejected: {}",
        String::from_utf8_lossy(&output.stdout)
    );

    // Corrupt the live index, then restore from the good backup.
    corrupt(&index, "store");
    let output = run(&["verify", "--index", &index.to_string_lossy()]);
    assert!(
        !output.status.success(),
        "the corrupted index must fail verification"
    );
    let report = json(&ok(&[
        "restore",
        "--index",
        &index.to_string_lossy(),
        backup.to_str().unwrap(),
    ]));
    assert_eq!(report["num_docs"], 2, "{report}");

    let report = json(&ok(&["verify", "--index", &index.to_string_lossy()]));
    assert_eq!(report["ok"], true, "{report}");
    let hits = search(&index, "recoverablevalue");
    assert!(hits.contains("https://example.com/keep"), "{hits}");
}

/// One document as schema 3 stored it.
struct OldPage {
    url: &'static str,
    title: &'static str,
    snippet: &'static str,
    indexed_at: u64,
}

const OLD_PAGES: [OldPage; 3] = [
    OldPage {
        url: "https://docs.example.com/rust",
        title: "Rustの所有権",
        snippet: "借用の規則とライフタイム",
        indexed_at: 1_700_000_100,
    },
    OldPage {
        url: "https://example.org/tokio",
        title: "Tokio guide",
        snippet: "asynchronous runtime",
        indexed_at: 1_700_000_200,
    },
    OldPage {
        url: "https://notexample.com/",
        title: "Runtime notes",
        snippet: "asynchronous notes",
        indexed_at: 1_700_000_300,
    },
];

/// Writes an index exactly as releases with schema 3 did.
fn write_v3_index(dir: &Path) {
    use tantivy::schema::{
        IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing, TextOptions,
    };
    use tantivy::tokenizer::{LowerCaser, NgramTokenizer, TextAnalyzer};
    use tantivy::{Index, TantivyDocument};

    let text = |tokenizer: &str, option| {
        TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(tokenizer)
                .set_index_option(option),
        )
    };
    let plain = text("default", IndexRecordOption::WithFreqsAndPositions);
    let ngram = text("bigram", IndexRecordOption::WithFreqsAndPositions);
    let mut builder = Schema::builder();
    let url = builder.add_text_field("url", STRING | STORED);
    let title = builder.add_text_field("title", plain.clone() | STORED);
    let body = builder.add_text_field("body", plain);
    let title_ja = builder.add_text_field("title_ja", ngram.clone() | STORED);
    let body_ja = builder.add_text_field("body_ja", ngram);
    let lang = builder.add_text_field("lang", STRING | STORED);
    let url_text =
        builder.add_text_field("url_text", text("default", IndexRecordOption::WithFreqs));
    let snippet = builder.add_text_field("snippet", STORED);
    let indexed_at = builder.add_u64_field("indexed_at", STORED);
    let index = Index::create_in_dir(dir, builder.build()).unwrap();
    index.tokenizers().register(
        "bigram",
        TextAnalyzer::builder(NgramTokenizer::new(2, 2, false).unwrap())
            .filter(LowerCaser)
            .build(),
    );
    let mut writer = index.writer(50_000_000).unwrap();
    for old in &OLD_PAGES {
        let mut document = TantivyDocument::default();
        document.add_text(url, old.url);
        document.add_text(title, old.title);
        document.add_text(body, old.snippet);
        document.add_text(title_ja, old.title);
        document.add_text(body_ja, old.snippet);
        document.add_text(lang, "ja");
        document.add_text(url_text, old.url);
        document.add_text(snippet, old.snippet);
        document.add_u64(indexed_at, old.indexed_at);
        writer.add_document(document).unwrap();
        writer.commit().unwrap();
    }
    writer.wait_merging_threads().unwrap();
}

#[test]
fn migrate_upgrades_a_schema_3_index_and_keeps_it_searchable() {
    let dir = TempDir::new().unwrap();
    let index = dir.path().join("index");
    fs::create_dir_all(&index).unwrap();
    write_v3_index(&index);

    // Schema 3 verifies with a migration warning, not an error.
    let report = json(&ok(&["verify", "--index", &index.to_string_lossy()]));
    assert_eq!(report["schema_version"], 3, "{report}");
    assert_eq!(report["ok"], true, "{report}");

    let report = json(&ok(&["migrate", "--index", &index.to_string_lossy()]));
    assert_eq!(report["migrated"], true, "{report}");
    assert_eq!(report["from_version"], 3);
    assert_eq!(report["to_version"], 4);
    assert_eq!(report["num_docs"], 3);

    let report = json(&ok(&["verify", "--index", &index.to_string_lossy()]));
    assert_eq!(report["schema_version"], 4, "{report}");
    assert_eq!(report["ok"], true, "{report}");

    // The migrated pages stay searchable (body holds the stored snippet).
    let hits = search(&index, "asynchronous runtime");
    assert!(hits.contains("https://example.org/tokio"), "{hits}");

    // And the migrated index accepts new documents.
    let report = upsert(
        &index,
        "https://example.com/new",
        "New page",
        "freshcontent after migration",
        "en",
    );
    assert_eq!(report["documents"], 4);
    let hits = search(&index, "freshcontent");
    assert!(hits.contains("https://example.com/new"), "{hits}");
}

/// A tiny OpenAI-compatible embeddings endpoint on 127.0.0.1.
fn spawn_embeddings_server(
    respond: impl Fn(serde_json::Value) -> (u16, String, String) + Send + 'static,
) -> (u16, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&stream);
            let mut request = String::new();
            if reader.read_line(&mut request).unwrap() == 0 {
                break;
            }
            let mut content_length = 0usize;
            loop {
                let mut header = String::new();
                if reader.read_line(&mut header).unwrap() == 0 || header.trim().is_empty() {
                    break;
                }
                if let Some(value) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                    content_length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0u8; content_length];
            reader.read_exact(&mut body).unwrap();
            let payload: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let (status, headers, response) = respond(payload);
            let _ = write!(
                stream,
                "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{response}",
                response.len()
            );
        }
    });
    (port, handle)
}

#[test]
fn embed_writes_vectors_bin_and_requires_an_endpoint() {
    let dir = TempDir::new().unwrap();
    let index = dir.path().join("index");
    ok(&[
        "upsert-url",
        "https://example.com/one",
        "--index",
        index.to_str().unwrap(),
        "--title",
        "One",
        "--body",
        "body only phrase",
        "--snippet",
        "first document about rivers",
    ]);
    upsert(
        &index,
        "https://example.com/two",
        "Two",
        "second document about mountains",
        "en",
    );

    // Without an endpoint the command is a clean error and writes nothing.
    let output = run(&["embed", "--index", &index.to_string_lossy()]);
    assert!(!output.status.success());
    assert!(!index.join("vectors.bin").exists());

    // A non-public endpoint is refused unless the operator allows it.
    let output = run(&[
        "embed",
        "--index",
        &index.to_string_lossy(),
        "--embedding-url",
        "http://127.0.0.1:1/v1/embeddings",
        "--embedding-model",
        "test",
    ]);
    assert!(
        !output.status.success(),
        "a private endpoint must be refused without the operator flag"
    );

    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "error: --embedding-url must be a public HTTP(S) endpoint; pass --allow-private-embedding-url only for an operator-run local service\n"
    );

    let (port, server) = spawn_embeddings_server(|payload| {
        assert_eq!(payload["model"], "test-model");
        assert_eq!(
            payload["input"],
            serde_json::json!([
                "One\nfirst document about rivers",
                "Two\nsecond document about mountains"
            ]),
        );
        let response = serde_json::json!({
            "data": [
                { "index": 1, "embedding": [0.25, 0.5, 0.75] },
                { "index": 0, "embedding": [0.75, 0.5, 0.25] },
            ],
        });
        (200, String::new(), response.to_string())
    });
    let endpoint = format!("http://127.0.0.1:{port}/v1/embeddings");
    let report = json(&ok(&[
        "embed",
        "--index",
        &index.to_string_lossy(),
        "--embedding-url",
        &endpoint,
        "--embedding-model",
        "test-model",
        "--allow-private-embedding-url",
    ]));
    assert_eq!(report["ok"], true, "{report}");
    assert_eq!(report["documents"], 2);
    assert_eq!(report["dimension"], 3);
    assert!(index.join("vectors.bin").is_file());

    drop(TcpStream::connect(("127.0.0.1", port)).unwrap());
    server.join().unwrap();

    // The index with its vectors still verifies cleanly.
    let report = json(&ok(&["verify", "--index", &index.to_string_lossy()]));
    assert_eq!(report["ok"], true, "{report}");
}

#[test]
fn help_lists_every_new_command_and_flag() {
    let text = ok(&["--help"]);
    for flag in [
        "--verify",
        "--compact",
        "--backup",
        "--restore",
        "--migrate",
        "--upsert-url",
        "--delete-url",
        "--embed",
        "--resume",
        "--checkpoint-interval",
        "--max-concurrent-per-host",
        "--max-retries",
        "--auto-sitemaps",
        "--max-index-bytes",
        "--evict-on-budget",
        "--embedding-url",
        "--embedding-model",
        "--body-file",
        "--seeds",
        "--sitemaps",
        "--within-seed-path",
        "--skip-indexed",
        "--since",
        "--prune-missing",
        "--plan",
        "--due",
        "--dry-run",
        "--search",
        "--stats",
        "--report-schedule",
    ] {
        assert!(text.contains(flag), "--help is missing {flag}");
    }
    // Flag-style invocations of the classic commands work too.
    let dir = TempDir::new().unwrap();
    let index = dir.path().join("index");
    upsert(&index, "https://example.com/x", "X", "xvalue page", "en");
    let text = ok(&["--search", "--index", &index.to_string_lossy(), "xvalue"]);
    assert!(text.contains("https://example.com/x"), "{text}");
    let text = ok(&["--stats", "--index", &index.to_string_lossy()]);
    assert!(text.contains("documents: 1"), "{text}");
}

#[test]
fn invalid_arguments_leave_the_index_untouched() {
    let dir = TempDir::new().unwrap();
    let index = dir.path().join("index");
    for (args, expected) in [
        (
            &["restore", "BACKUP", "--index"][..],
            "--index requires a value",
        ),
        (
            &["crawl", "--resume", "--prune-missing"],
            "--resume cannot be combined with --prune-missing",
        ),
        (
            &["crawl", "--checkpoint-interval", "0"],
            "--checkpoint-interval requires a positive integer",
        ),
        (
            &["crawl", "--max-index-bytes", "-1"],
            "--max-index-bytes requires a non-negative integer",
        ),
        (
            &["crawl", "--max-depth", "no"],
            "--max-depth requires a non-negative integer",
        ),
        (
            &["crawl", "--workers", "0"],
            "--workers requires a positive integer",
        ),
        (
            &["verify", "--restore"],
            "unexpected argument for verify: --restore",
        ),
        (&["stats", "crawl"], "unexpected argument for stats: crawl"),
        (
            &["upsert-url", "https://example.com", "--title", " "],
            "upsert-url requires a non-empty title or body",
        ),
        (
            &[
                "upsert-url",
                "https://example.com",
                "--body",
                "",
                "--body-file",
                "FILE",
            ],
            "--body and --body-file cannot be combined",
        ),
    ] {
        let output = Command::new(BIN)
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(!output.status.success(), "{args:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("error: {expected}\n"),
            "{args:?}"
        );
        assert!(!dir.path().join("index-data").exists());
    }
    assert!(!index.exists());
}

#[test]
fn body_files_enforce_the_byte_limit_and_allow_cjk() {
    const LIMIT: usize = 2 * 1024 * 1024;
    let dir = TempDir::new().unwrap();
    let index = dir.path().join("index");
    let file = dir.path().join("body.txt");
    let args = [
        "upsert-url",
        "https://example.com/body",
        "--index",
        index.to_str().unwrap(),
        "--body-file",
        file.to_str().unwrap(),
    ];
    fs::write(&file, vec![b'a'; LIMIT + 1]).unwrap();
    let rejected = run(&args);
    assert!(!rejected.status.success());
    assert_eq!(
        String::from_utf8_lossy(&rejected.stderr),
        format!("error: --body-file exceeds {LIMIT} bytes\n")
    );
    assert!(!index.exists());

    let prefix = "国土地理院の地図";
    let mut text = prefix.as_bytes().to_vec();
    text.resize(LIMIT, b' ');
    fs::write(&file, text).unwrap();
    assert_eq!(json(&ok(&args))["documents"], 1);
    assert!(search(&index, "国土地理院").contains("https://example.com/body"));
}

#[test]
fn explicit_mutations_remove_only_the_target_validator() {
    let dir = TempDir::new().unwrap();
    let index = dir.path().join("index");
    let url = "https://example.com/target";
    let other = "https://example.com/other";
    upsert(&index, url, "Original", "original text", "en");
    let seed_meta = || {
        let mut meta = UrlMetaStore::default();
        for url in [url, other] {
            meta.record_check(
                url,
                1,
                42,
                Some("tag".into()),
                None,
                false,
                None,
                &AdaptivePolicy::default(),
            );
        }
        meta.save(&index).unwrap();
    };
    seed_meta();
    upsert(&index, url, "Replacement", "replacement text", "en");
    let meta = UrlMetaStore::load(&index).unwrap();
    assert!(meta.get(url).is_none());
    assert!(meta.get(other).is_some());

    seed_meta();
    assert_eq!(
        json(&ok(&[
            "delete-url",
            url,
            "--index",
            index.to_str().unwrap()
        ]))["deleted"],
        true
    );
    let meta = UrlMetaStore::load(&index).unwrap();
    assert!(meta.get(url).is_none());
    assert!(meta.get(other).is_some());
}

#[test]
fn embedding_rejects_redirects_and_redacts_request_secrets() {
    let dir = TempDir::new().unwrap();
    let index = dir.path().join("index");
    upsert(
        &index,
        "https://example.com/one",
        "One",
        "document one",
        "en",
    );
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    target.set_nonblocking(true).unwrap();
    let redirect = format!(
        "Location: http://{}/?secret=redirect-token\r\n",
        target.local_addr().unwrap()
    );
    let (port, server) = spawn_embeddings_server(move |_| (307, redirect.clone(), String::new()));
    let endpoint = format!("http://127.0.0.1:{port}/?secret=query-token");
    let embed = |endpoint: &str| {
        run(&[
            "embed",
            "--index",
            index.to_str().unwrap(),
            "--embedding-url",
            endpoint,
            "--embedding-model",
            "test",
            "--embedding-api-key",
            "api-token",
            "--allow-private-embedding-url",
        ])
    };
    let output = embed(&endpoint);
    assert!(!output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "error: the embeddings endpoint answered HTTP 307\n"
    );
    assert_eq!(
        target.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    drop(TcpStream::connect(("127.0.0.1", port)).unwrap());
    server.join().unwrap();
    let refused = embed(&format!("http://127.0.0.1:{port}/?secret=query-token"));
    assert_eq!(
        String::from_utf8_lossy(&refused.stderr),
        "error: embeddings request failed\n"
    );
    let credentials = embed("http://username:password@127.0.0.1:1/");
    assert_eq!(
        String::from_utf8_lossy(&credentials.stderr),
        "error: --embedding-url must not contain credentials\n"
    );
    assert!(!index.join("vectors.bin").exists());
}

#[test]
fn malformed_or_oversized_embedding_batches_never_publish_vectors() {
    let dir = TempDir::new().unwrap();
    let index = dir.path().join("index");
    upsert(
        &index,
        "https://example.com/one",
        "One",
        "document one",
        "en",
    );
    upsert(
        &index,
        "https://example.com/two",
        "Two",
        "document two",
        "en",
    );

    for (body, message) in [
        (
            r#"{"data":[]}"#.to_string(),
            "the embeddings endpoint returned the wrong number of vectors",
        ),
        (
            r#"{"data":[{"index":0,"embedding":[1]},{"index":0,"embedding":[2]}]}"#.to_string(),
            "the embeddings response has a duplicate or out-of-range index",
        ),
        (
            r#"{"data":[{"index":0,"embedding":[1]},{"index":2,"embedding":[2]}]}"#.to_string(),
            "the embeddings response has a duplicate or out-of-range index",
        ),
        (
            r#"{"data":[{"index":0,"embedding":[1]},{"index":1,"embedding":[2,3]}]}"#.to_string(),
            "the embeddings response has inconsistent or empty dimensions",
        ),
        (
            r#"{"data":[{"index":0,"embedding":[1e40]},{"index":1,"embedding":[2]}]}"#.to_string(),
            "the embeddings response has a non-finite component",
        ),
        (
            " ".repeat(16 * 1024 * 1024 + 1),
            "embeddings response exceeds 16 MiB",
        ),
    ] {
        let (port, server) = spawn_embeddings_server(move |_| (200, String::new(), body.clone()));
        let endpoint = format!("http://127.0.0.1:{port}/embeddings");
        let output = run(&[
            "embed",
            "--index",
            index.to_str().unwrap(),
            "--embedding-url",
            &endpoint,
            "--embedding-model",
            "test",
            "--allow-private-embedding-url",
        ]);
        assert!(!output.status.success());
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            format!("error: {message}\n")
        );
        assert!(!index.join("vectors.bin").exists());
        drop(TcpStream::connect(("127.0.0.1", port)).unwrap());
        server.join().unwrap();
    }
}
