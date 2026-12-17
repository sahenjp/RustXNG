//! Schema 4, tokenizers, maintenance and vectors of the local index.

use std::path::{Path, PathBuf};

use rustxng::crawler::frontier::{FRONTIER_FILE, PriorityFrontier};
use rustxng::localindex::maintenance::{
    BACKUP_MANIFEST_FILE, BODY_REINDEXED_FROM_SNIPPET, URL_META_FILE,
};
use rustxng::localindex::schedule::SCHEDULE_FILE;
use rustxng::localindex::schema::{INDEX_META_FILE, content_hash};
use rustxng::localindex::tokenizer::{CjkTokenizer, PlainTokenizer};
use rustxng::localindex::vector::VECTORS_FILE;
use rustxng::localindex::{
    BackupManifest, IndexMeta, LocalIndex, Page, SCHEMA_VERSION, SearchOptions, VectorStore,
};
use tantivy::schema::{IndexRecordOption, STORED, STRING, Schema, TextFieldIndexing, TextOptions};
use tantivy::tokenizer::{LowerCaser, NgramTokenizer, TextAnalyzer, TokenStream, Tokenizer};
use tantivy::{Index, IndexWriter, TantivyDocument};
use tempfile::TempDir;

fn page<'a>(url: &'a str, title: &'a str, body: &'a str) -> Page<'a> {
    Page {
        url,
        title,
        body,
        lang: "en",
        snippet: "",
    }
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn urls(index: &LocalIndex, query: &str) -> Vec<String> {
    index
        .search(query, 20)
        .unwrap()
        .into_iter()
        .map(|hit| hit.url)
        .collect()
}

fn index_with(dir: &Path, pages: &[Page<'_>]) -> LocalIndex {
    let index = LocalIndex::open_for_write(dir).unwrap();
    for page in pages {
        index.add(page).unwrap();
    }
    index.commit().unwrap();
    index
}

const SAMPLE: [Page<'static>; 3] = [
    Page {
        url: "https://doc.rust-lang.org/book/ownership.html",
        title: "Rustの所有権",
        body: "所有権の規則と借用について説明します。",
        lang: "ja",
        snippet: "",
    },
    Page {
        url: "https://docs.rs/tokio/latest/",
        title: "Tokio runtime",
        body: "An asynchronous runtime with tasks and timers.",
        lang: "en",
        snippet: "",
    },
    Page {
        url: "https://ko.example.org/search",
        title: "러스트 검색엔진",
        body: "러스트로 만든 메타 검색엔진은 빠릅니다.",
        lang: "ko",
        snippet: "",
    },
];

/// One document as schema 3 stored it.
struct OldPage {
    url: &'static str,
    title: &'static str,
    body: &'static str,
    snippet: &'static str,
    indexed_at: u64,
}

const OLD_PAGES: [OldPage; 3] = [
    OldPage {
        url: "https://docs.example.com/rust",
        title: "Rustの所有権",
        body: "借用の規則。本文だけにある単語",
        snippet: "借用の規則。",
        indexed_at: 1_700_000_100,
    },
    OldPage {
        url: "https://example.org/tokio",
        title: "Tokio guide",
        body: "asynchronous runtime internals",
        snippet: "asynchronous runtime",
        indexed_at: 1_700_000_200,
    },
    OldPage {
        url: "https://notexample.com/",
        title: "Runtime notes",
        body: "asynchronous notes",
        snippet: "asynchronous notes",
        indexed_at: 1_700_000_300,
    },
];

/// Writes an index exactly as releases with schema 3 did.
fn write_v3_index(dir: &Path) {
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
    let mut writer: IndexWriter = index.writer(50_000_000).unwrap();
    for old in &OLD_PAGES {
        let mut document = TantivyDocument::default();
        document.add_text(url, old.url);
        document.add_text(title, old.title);
        document.add_text(body, old.body);
        document.add_text(title_ja, old.title);
        document.add_text(body_ja, old.body);
        document.add_text(lang, "ja");
        document.add_text(url_text, old.url);
        document.add_text(snippet, old.snippet);
        document.add_u64(indexed_at, old.indexed_at);
        writer.add_document(document).unwrap();
        // Separate commits leave several segments behind.
        writer.commit().unwrap();
    }
    writer.wait_merging_threads().unwrap();
}

fn file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// Flips one byte in the middle of the largest file with this extension.
fn damage(dir: &Path, extension: &str) -> PathBuf {
    let path = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|found| found == extension))
        .max_by_key(|path| std::fs::metadata(path).unwrap().len())
        .unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    // A new file leaves existing memory maps of the old one intact.
    std::fs::remove_file(&path).unwrap();
    std::fs::write(&path, bytes).unwrap();
    path
}

fn edit_manifest(backup: &Path, edit: impl FnOnce(&mut BackupManifest)) {
    let path = backup.join(BACKUP_MANIFEST_FILE);
    let mut manifest: BackupManifest =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    edit(&mut manifest);
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
}

mod schema {
    use super::*;

    #[test]
    fn new_indexes_use_schema_4_and_describe_themselves() {
        let dir = TempDir::new().unwrap();
        let before = now();
        let index = index_with(dir.path(), &SAMPLE);
        assert_eq!((SCHEMA_VERSION, index.schema_version()), (4, 4));
        let meta = IndexMeta::load(dir.path()).unwrap().unwrap();
        assert_eq!(meta.schema_version, 4);
        assert_eq!(meta.compression, "lz4");
        assert!(meta.created_at >= before);
        assert_eq!(meta.migrated_at, None);

        let schema = Index::open_in_dir(dir.path()).unwrap().schema();
        let entry = |name| schema.get_field_entry(schema.get_field(name).unwrap());
        assert!(entry("indexed_at").is_fast() && entry("indexed_at").is_indexed());
        assert!(entry("content_hash").is_fast() && entry("content_hash").is_stored());
        assert!(entry("domains").is_indexed());
        assert!(!entry("title_ja").is_stored());

        drop(index);
        LocalIndex::open_for_write(dir.path()).unwrap();
        assert_eq!(IndexMeta::load(dir.path()).unwrap().unwrap(), meta);
    }

    #[test]
    fn metadata_that_contradicts_the_index_is_refused() {
        let dir = TempDir::new().unwrap();
        drop(index_with(dir.path(), &SAMPLE));
        let path = dir.path().join(INDEX_META_FILE);
        let original = std::fs::read_to_string(&path).unwrap();
        for (from, to) in [
            ("\"schema_version\": 4", "\"schema_version\": 5"),
            ("\"tokenizer_version\": 4", "\"tokenizer_version\": 9"),
            ("{", ""),
        ] {
            assert!(original.contains(from), "{from}");
            std::fs::write(&path, original.replacen(from, to, 1)).unwrap();
            assert!(LocalIndex::open(dir.path()).is_err(), "{to}");
            assert!(!LocalIndex::verify_dir(dir.path()).unwrap().ok, "{to}");
        }
        std::fs::remove_file(&path).unwrap();
        assert!(LocalIndex::open(dir.path()).is_ok());
        let report = LocalIndex::verify_dir(dir.path()).unwrap();
        assert!(report.ok && report.warnings.len() == 1, "{report:?}");
    }

    #[test]
    fn domain_filters_match_whole_labels() {
        let dir = TempDir::new().unwrap();
        let pages = [
            "https://doc.rust-lang.org/std/",
            "https://www.rust-lang.org/learn",
            "http://rust-lang.org:8080/",
            "https://evilrust-lang.org/",
            "https://rust-lang.org.evil.test/",
            "https://evil.test/rust-lang.org",
        ];
        let index = index_with(
            dir.path(),
            &pages.map(|url| page(url, "Guide", "common guide")),
        );
        let filtered = |include: &[&str], exclude: &[&str]| {
            let own = |domains: &[&str]| domains.iter().map(|d| d.to_string()).collect::<Vec<_>>();
            let mut found: Vec<String> = index
                .search_filtered("guide", 10, &own(include), &own(exclude), false)
                .unwrap()
                .into_iter()
                .map(|hit| hit.url)
                .collect();
            found.sort();
            found
        };
        let expected = [pages[2], pages[0], pages[1]];
        assert_eq!(filtered(&["rust-lang.org"], &[]), expected);
        assert_eq!(filtered(&["https://www.Rust-Lang.org/"], &[]), expected);
        assert_eq!(filtered(&["doc.rust-lang.org"], &[]), [pages[0]]);
        assert_eq!(
            filtered(&["org"], &["rust-lang.org"]),
            ["https://evilrust-lang.org/"]
        );
        assert!(filtered(&["lang.org"], &[]).is_empty());
    }

    #[test]
    fn domain_filters_share_the_canonical_indexed_host() {
        let dir = TempDir::new().unwrap();
        let index = index_with(
            dir.path(),
            &[
                page("https://[2001:db8::1]:443/a", "entry", "test"),
                page("https://bücher.example/b", "entry", "test"),
                page("https://WWW.EXAMPLE.COM./c", "entry", "test"),
            ],
        );
        for (filter, expected) in [
            ("[2001:db8::1]", "https://[2001:db8::1]:443/a"),
            ("bücher.example", "https://bücher.example/b"),
            ("HTTPS://EXAMPLE.COM", "https://WWW.EXAMPLE.COM./c"),
            ("WWW.EXAMPLE.COM", "https://WWW.EXAMPLE.COM./c"),
        ] {
            let hits = index
                .search_filtered("entry", 3, &[filter.to_string()], &[], false)
                .unwrap();
            assert_eq!(hits.len(), 1, "{filter}");
            assert_eq!(hits[0].url, expected);
        }
    }

    #[test]
    fn oversized_url_identities_are_rejected_before_mutation() {
        let dir = TempDir::new().unwrap();
        let index = LocalIndex::open_for_write(dir.path()).unwrap();
        let url = format!("https://example.com/{}", "a".repeat(8192));
        let page = page(&url, "entry", "test");
        for error in [
            index.add(&page).unwrap_err(),
            index.upsert_page(&page).unwrap_err(),
            index.remove(&url).unwrap_err(),
            index.delete_url(&url).unwrap_err(),
        ] {
            assert!(error.contains("URL exceeds"), "{error}");
        }
        assert!(!index.has_url(&url));
        index.commit().unwrap();
        assert_eq!(index.document_count(), 0);
    }

    #[test]
    fn raw_query_size_and_distinct_terms_are_bounded() {
        let dir = TempDir::new().unwrap();
        let index = LocalIndex::open_for_write(dir.path()).unwrap();
        let query = format!("{}recent", " ".repeat(16_384));
        assert!(index.search(&query, 0).unwrap_err().contains("16384 bytes"));
        let query = (0..129)
            .map(|i| format!("term{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            index
                .search(&query, 10)
                .unwrap_err()
                .contains("too many terms")
        );
        assert!(index.search(&"same ".repeat(129), 10).is_ok());
    }

    #[test]
    fn index_time_filters_before_the_window() {
        let dir = TempDir::new().unwrap();
        let start = now();
        let index = index_with(dir.path(), &SAMPLE);
        let search = |after| {
            index
                .search_with_options(
                    "runtime",
                    &SearchOptions {
                        range: 0..5,
                        indexed_after: Some(after),
                        prefer_recent: true,
                        ..SearchOptions::default()
                    },
                )
                .unwrap()
        };
        assert_eq!(search(start).len(), 1);
        assert!(search(start + 3_600).is_empty());
        let plain = index.search("runtime", 5).unwrap();
        assert!(search(start)[0].score > plain[0].score);
    }

    #[test]
    fn content_hashes_reveal_changed_pages() {
        let dir = TempDir::new().unwrap();
        let index = index_with(dir.path(), &SAMPLE);
        let Page {
            url, title, body, ..
        } = SAMPLE[1];
        let first = index.content_hash(url).unwrap().unwrap();
        assert_eq!(first, content_hash(title, body));
        index.upsert_page(&page(url, title, body)).unwrap();
        assert_eq!(index.content_hash(url).unwrap(), Some(first));
        index.upsert_page(&page(url, title, "rewritten")).unwrap();
        assert_ne!(index.content_hash(url).unwrap(), Some(first));
        assert_eq!(
            index.content_hash("https://missing.example/").unwrap(),
            None
        );
    }
}

mod tokenizers {
    use super::*;

    fn tokens(mut tokenizer: impl Tokenizer, text: &str) -> Vec<String> {
        let mut stream = tokenizer.token_stream(text);
        let mut found = Vec::new();
        while stream.advance() {
            found.push(stream.token().text.clone());
        }
        found
    }

    #[test]
    fn plain_words_split_where_the_script_changes() {
        for (text, expected) in [
            ("Rustの所有権", &["rust", "の", "所有権"][..]),
            ("HTTP2対応", &["http2", "対応"]),
            ("Ｒｕｓｔ　ＡＰＩ！", &["rust", "api"]),
            ("ﾒﾓﾘ管理", &["メモリ", "管理"]),
            ("Rust검색엔진", &["rust", "검색엔진"]),
            ("ÉCOLE d'été", &["école", "d", "été"]),
        ] {
            assert_eq!(tokens(PlainTokenizer::default(), text), expected, "{text}");
        }
    }

    #[test]
    fn bigrams_stay_inside_one_run() {
        for (text, expected) in [
            ("所有権、借用", &["所有", "有権", "借用"][..]),
            ("Rustの所有権", &["の所", "所有", "有権"]),
            ("東京 都", &["東京", "都"]),
            ("ﾒﾓﾘ", &["メモ", "モリ"]),
            ("검색 엔진은", &["검색", "엔진", "진은"]),
            ("plain text", &[]),
        ] {
            assert_eq!(tokens(CjkTokenizer::default(), text), expected, "{text}");
        }
    }

    #[test]
    fn offsets_point_into_the_original_text() {
        let text = "x　ｶﾞｲﾄﾞ所有";
        let mut tokenizer = PlainTokenizer::default();
        let mut stream = tokenizer.token_stream(text);
        let mut slices = Vec::new();
        while stream.advance() {
            let token = stream.token();
            slices.push((
                token.text.clone(),
                &text[token.offset_from..token.offset_to],
            ));
        }
        assert_eq!(
            slices,
            [
                ("x".to_string(), "x"),
                ("ガイド".to_string(), "ｶﾞｲﾄﾞ"),
                ("所有".to_string(), "所有"),
            ]
        );
    }
}

mod search {
    use super::*;

    #[test]
    fn width_and_script_variants_find_the_same_page() {
        let dir = TempDir::new().unwrap();
        let index = index_with(
            dir.path(),
            &[
                SAMPLE[0],
                SAMPLE[2],
                page(
                    "https://a.example/",
                    "ﾒﾓﾘ管理ガイド",
                    "ＨＴＴＰ２対応のサーバー",
                ),
            ],
        );
        for query in [
            "Rustの所有権",
            "Ｒｕｓｔ　所有権",
            "rust 所有権とは何ですか",
        ] {
            assert_eq!(urls(&index, query), [SAMPLE[0].url], "{query}");
        }
        for query in ["メモリ管理", "ﾒﾓﾘ管理", "http2 対応", "HTTP2対応"] {
            assert_eq!(urls(&index, query), ["https://a.example/"], "{query}");
        }
        for query in ["검색엔진", "러스트의 검색엔진은", "메타 검색"] {
            assert_eq!(urls(&index, query), [SAMPLE[2].url], "{query}");
        }
        assert!(urls(&index, "Python 所有権").is_empty());
    }

    #[test]
    fn half_width_only_pages_are_searchable() {
        let dir = TempDir::new().unwrap();
        let index = index_with(dir.path(), &[page("https://a.example/", "ﾒﾓﾘ", "ｶﾞｲﾄﾞ")]);
        assert_eq!(urls(&index, "メモリ").len(), 1);
        assert_eq!(urls(&index, "ガイド").len(), 1);
    }

    #[test]
    fn contiguous_cjk_terms_outrank_scattered_bigrams() {
        let dir = TempDir::new().unwrap();
        let index = index_with(
            dir.path(),
            &[
                page(
                    "https://a.example/",
                    "記録",
                    "気象の予報と象予の研究、予報文",
                ),
                page(
                    "https://b.example/",
                    "記録",
                    "今日の気象予報、研究の記録、文",
                ),
            ],
        );
        let hits = index.search("気象予報", 10).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].url, "https://b.example/");
        assert!(hits[0].score > hits[1].score * 1.2, "{hits:?}");
    }

    #[test]
    fn a_long_cjk_term_does_not_drown_a_rare_exact_word() {
        let dir = TempDir::new().unwrap();
        let index = LocalIndex::open_for_write(dir.path()).unwrap();
        let title = "Gitのキャッシュ無効化";
        let filler = "設定と運用の手順を説明します。".repeat(20);
        for number in 0..600 {
            let url = format!("https://a.example/{number}");
            // Unrelated pages make the words of the title worth something.
            let (title, body) = match number {
                37 => (title, format!("{filler}{filler} {title} ERR0037")),
                0..60 => (title, "Gitのキャッシュ無効化。".repeat(5)),
                _ => ("運用の手順", filler.clone()),
            };
            index.add(&page(&url, title, &body)).unwrap();
        }
        index.commit().unwrap();
        let hits = index.search(&format!("{title} ERR0037"), 10).unwrap();
        assert_eq!(hits[0].url, "https://a.example/37");
    }

    #[test]
    fn queries_made_of_particles_still_search() {
        let dir = TempDir::new().unwrap();
        let index = index_with(dir.path(), &[page("https://a.example/", "の", "とは")]);
        assert_eq!(urls(&index, "の").len(), 1);
        assert_eq!(urls(&index, "とは").len(), 1);
    }
}

mod schema_3 {
    use super::*;

    #[test]
    fn old_indexes_stay_readable_and_writable() {
        let dir = TempDir::new().unwrap();
        write_v3_index(dir.path());
        let before = file_names(dir.path());
        let index = LocalIndex::open(dir.path()).unwrap();
        assert_eq!(index.schema_version(), 3);
        assert_eq!(index.document_count(), 3);
        assert!(!before.contains(&INDEX_META_FILE.to_string()));
        for query in ["Rust 所有権", "Rustの所有権", "本文だけ"] {
            assert_eq!(urls(&index, query), [OLD_PAGES[0].url], "{query}");
        }
        let domains = ["example.com".to_string()];
        let hits = index
            .search_filtered("rust", 5, &domains, &[], false)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert!(
            index
                .search_filtered("asynchronous", 5, &domains, &[], false)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            index.indexed_at(OLD_PAGES[1].url).unwrap(),
            Some(OLD_PAGES[1].indexed_at)
        );
        assert_eq!(index.content_hash(OLD_PAGES[1].url).unwrap(), None);
        let by_time = SearchOptions {
            range: 0..5,
            indexed_after: Some(1),
            ..SearchOptions::default()
        };
        assert!(index.search_with_options("rust", &by_time).is_err());
        drop(index);

        let index = LocalIndex::open_for_write(dir.path()).unwrap();
        index.upsert_page(&SAMPLE[0]).unwrap();
        assert_eq!(index.schema_version(), 3);
        assert_eq!(urls(&index, "Rust 所有権").len(), 2);
        assert!(index.verify().unwrap().ok);
        assert_eq!(index.compact().unwrap().segments_after, 1);
    }

    #[test]
    fn migration_keeps_stored_fields_and_the_original() {
        let root = TempDir::new().unwrap();
        let dir = root.path().join("index");
        std::fs::create_dir(&dir).unwrap();
        write_v3_index(&dir);
        std::fs::write(dir.join(SCHEDULE_FILE), "{}").unwrap();
        PriorityFrontier::new(8)
            .save_checkpoint(&dir.join(FRONTIER_FILE))
            .unwrap();

        let report = LocalIndex::migrate(&dir).unwrap();
        assert!(report.migrated);
        assert_eq!(
            (report.from_version, report.to_version, report.num_docs),
            (3, 4, 3)
        );
        assert!(report.warnings[0].starts_with(BODY_REINDEXED_FROM_SNIPPET));

        let index = LocalIndex::open(&dir).unwrap();
        assert_eq!(index.schema_version(), 4);
        for old in &OLD_PAGES {
            assert_eq!(index.indexed_at(old.url).unwrap(), Some(old.indexed_at));
            let hit = index
                .search(old.title, 5)
                .unwrap()
                .into_iter()
                .find(|hit| hit.url == old.url)
                .unwrap();
            assert_eq!(
                (hit.title.as_str(), hit.snippet.as_str()),
                (old.title, old.snippet)
            );
        }
        assert!(urls(&index, "internals").is_empty());
        let verified = index.verify().unwrap();
        assert!(verified.ok && verified.warnings.is_empty(), "{verified:?}");
        assert!(
            IndexMeta::load(&dir)
                .unwrap()
                .unwrap()
                .migrated_at
                .is_some()
        );
        assert!(dir.join(SCHEDULE_FILE).exists());
        assert!(
            PriorityFrontier::load_checkpoint(&dir.join(FRONTIER_FILE))
                .unwrap()
                .is_empty()
        );

        let original = report.backup_dir.unwrap();
        assert!(original.ends_with("index.v3-backup"));
        let original = LocalIndex::open(&original).unwrap();
        assert_eq!(original.schema_version(), 3);
        assert_eq!(urls(&original, "internals"), [OLD_PAGES[1].url]);
        assert_eq!(
            file_names(root.path()),
            ["index", "index.rxng-op.lock", "index.v3-backup"]
        );

        let again = LocalIndex::migrate(&dir).unwrap();
        assert!(!again.migrated && again.backup_dir.is_none());
        assert_eq!(again.num_docs, 3);
    }

    #[test]
    fn migration_never_runs_beside_a_writer() {
        let root = TempDir::new().unwrap();
        let dir = root.path().join("index");
        std::fs::create_dir(&dir).unwrap();
        write_v3_index(&dir);
        let writer = LocalIndex::open_for_write(&dir).unwrap();
        assert!(LocalIndex::migrate(&dir).is_err());
        drop(writer);
        assert_eq!(file_names(root.path()), ["index", "index.rxng-op.lock"]);
        assert!(LocalIndex::migrate(&dir).unwrap().migrated);
    }

    #[test]
    fn a_damaged_index_is_not_migrated() {
        let root = TempDir::new().unwrap();
        let dir = root.path().join("index");
        std::fs::create_dir(&dir).unwrap();
        write_v3_index(&dir);
        damage(&dir, "store");
        let error = LocalIndex::migrate(&dir).unwrap_err();
        assert!(error.contains("damaged"), "{error}");
        assert_eq!(file_names(root.path()), ["index", "index.rxng-op.lock"]);
    }

    // Windows cannot rename a directory while a reader maps its files.
    #[cfg(unix)]
    #[test]
    fn readers_opened_before_a_migration_are_told_to_reopen() {
        let root = TempDir::new().unwrap();
        let dir = root.path().join("index");
        std::fs::create_dir(&dir).unwrap();
        write_v3_index(&dir);
        let reader = LocalIndex::open(&dir).unwrap();
        LocalIndex::migrate(&dir).unwrap();
        assert!(
            reader
                .reload()
                .unwrap_err()
                .contains("open the index again")
        );
        // The background reload may already show the migrated segments.
        assert_eq!(urls(&reader, "Tokio guide"), [OLD_PAGES[1].url]);
        assert_eq!(urls(&reader, "Rust 所有権"), [OLD_PAGES[0].url]);
    }
}

mod maintenance {
    use super::*;

    #[test]
    fn verify_reports_the_state_of_a_healthy_index() {
        let dir = TempDir::new().unwrap();
        let index = index_with(dir.path(), &SAMPLE);
        let report = index.verify().unwrap();
        assert!(report.ok && report.checksum_ok, "{report:?}");
        assert_eq!((report.schema_version, report.num_docs), (4, 3));
        assert!(report.num_segments >= 1 && report.total_bytes > 0);
        assert!(report.warnings.is_empty() && report.errors.is_empty());
        assert_eq!(LocalIndex::verify_dir(dir.path()).unwrap(), report);
        let empty = TempDir::new().unwrap();
        assert!(LocalIndex::verify_dir(empty.path()).is_err());
        assert!(LocalIndex::verify_dir(&empty.path().join("none")).is_err());
    }

    #[test]
    fn verify_detects_damage_in_every_kind_of_file() {
        for extension in ["store", "idx", "term", "pos", "fast", "fieldnorm"] {
            let dir = TempDir::new().unwrap();
            drop(index_with(dir.path(), &SAMPLE));
            damage(dir.path(), extension);
            let report = LocalIndex::verify_dir(dir.path()).unwrap();
            assert!(!report.ok && !report.checksum_ok, "{extension}: {report:?}");
            assert!(!report.errors.is_empty());
        }
        let missing = TempDir::new().unwrap();
        drop(index_with(missing.path(), &SAMPLE));
        std::fs::remove_file(damage(missing.path(), "term")).unwrap();
        assert!(!LocalIndex::verify_dir(missing.path()).unwrap().ok);

        let broken = TempDir::new().unwrap();
        drop(index_with(broken.path(), &SAMPLE));
        std::fs::write(broken.path().join("meta.json"), "{").unwrap();
        let report = LocalIndex::verify_dir(broken.path()).unwrap();
        assert!(!report.ok && report.schema_version == 0, "{report:?}");
    }

    #[test]
    fn compact_merges_segments_and_drops_deleted_pages() {
        let dir = TempDir::new().unwrap();
        let index = LocalIndex::open_for_write(dir.path()).unwrap();
        let body = "shared words and filler ".repeat(200);
        for number in 0..5 {
            let url = format!("https://a.example/{number}");
            index.upsert_page(&page(&url, "Entry", &body)).unwrap();
        }
        assert!(index.delete_url("https://a.example/0").unwrap());
        // Pending pages are part of the compacted index.
        index.add(&SAMPLE[1]).unwrap();
        let report = index.compact().unwrap();
        assert!(report.segments_before > 1, "{report:?}");
        assert_eq!(report.segments_after, 1);
        assert!(report.bytes_after < report.bytes_before, "{report:?}");
        assert_eq!(index.document_count(), 5);
        assert!(index.verify().unwrap().ok);

        index.upsert_page(&SAMPLE[0]).unwrap();
        assert_eq!(index.document_count(), 6);
        drop(index);
        let reader = LocalIndex::open(dir.path()).unwrap();
        assert_eq!(reader.compact().unwrap().segments_after, 1);
        assert_eq!(urls(&reader, "所有権"), [SAMPLE[0].url]);
    }

    #[test]
    fn compact_handles_empty_indexes_and_respects_other_writers() {
        let dir = TempDir::new().unwrap();
        let index = LocalIndex::open_for_write(dir.path()).unwrap();
        assert_eq!(index.compact().unwrap().segments_after, 0);
        let reader = LocalIndex::open(dir.path()).unwrap();
        assert!(reader.compact().is_err());
    }

    #[test]
    fn pages_change_online_for_every_open_handle() {
        let dir = TempDir::new().unwrap();
        let index = index_with(dir.path(), &SAMPLE);
        let reader = LocalIndex::open(dir.path()).unwrap();
        let url = "https://new.example/";
        index
            .upsert_page(&page(url, "Fresh", "first text"))
            .unwrap();
        assert_eq!(urls(&index, "first"), [url]);
        index
            .upsert_page(&page(url, "Fresh", "second text"))
            .unwrap();
        assert!(urls(&index, "first").is_empty());
        reader.reload().unwrap();
        assert_eq!(urls(&reader, "second"), [url]);
        assert!(index.delete_url(url).unwrap());
        assert!(!index.delete_url(url).unwrap());
        reader.reload().unwrap();
        assert!(!reader.has_url(url));
        assert!(reader.upsert_page(&SAMPLE[0]).is_err());
        assert!(reader.delete_url(url).is_err());
    }

    /// An index with every sidecar, and a backup of it.
    fn backed_up(root: &Path) -> (PathBuf, PathBuf, BackupManifest) {
        let (source, backup) = (root.join("index"), root.join("backup"));
        let index = index_with(&source, &SAMPLE);
        index.delete_url(SAMPLE[1].url).unwrap();
        std::fs::write(source.join(SCHEDULE_FILE), "{\"schedule\":1}").unwrap();
        std::fs::write(source.join(URL_META_FILE), "{\"meta\":1}").unwrap();
        PriorityFrontier::new(8)
            .save_checkpoint(&source.join(FRONTIER_FILE))
            .unwrap();
        let vectors = [(SAMPLE[0].url.to_string(), vec![1.0, 0.0])];
        VectorStore::save_atomic(&source, &vectors).unwrap();
        let manifest = index.backup(&backup).unwrap();
        (source, backup, manifest)
    }

    #[test]
    fn backups_restore_the_index_and_its_sidecars() {
        let root = TempDir::new().unwrap();
        let (source, backup, manifest) = backed_up(root.path());
        let names: Vec<&str> = manifest.files.iter().map(|file| &*file.name).collect();
        for name in [
            "meta.json",
            INDEX_META_FILE,
            SCHEDULE_FILE,
            URL_META_FILE,
            VECTORS_FILE,
            FRONTIER_FILE,
        ] {
            assert!(names.contains(&name), "{name}");
        }
        assert!(
            !file_names(&backup)
                .iter()
                .any(|name| name.ends_with(".lock"))
        );
        assert_eq!(file_names(&backup).len(), manifest.files.len() + 1);
        assert_eq!(manifest.num_docs, 2);

        let index = LocalIndex::open_for_write(&source).unwrap();
        index
            .upsert_page(&page("https://later.example/", "Later", "x"))
            .unwrap();
        assert!(
            index.backup(&backup).is_err(),
            "a backup is never overwritten"
        );
        assert!(index.backup(&source.join("inside")).is_err());
        drop(index);

        let fresh = root.path().join("nested/restored");
        let report = LocalIndex::restore(&backup, &fresh).unwrap();
        assert_eq!((report.num_docs, report.schema_version), (2, 4));
        assert_eq!(report.previous_dir, None);
        let restored = LocalIndex::open_for_write(&fresh).unwrap();
        assert_eq!(urls(&restored, "所有権"), [SAMPLE[0].url]);
        assert!(!restored.has_url(SAMPLE[1].url));
        assert!(restored.verify().unwrap().warnings.is_empty());
        restored.upsert_page(&SAMPLE[1]).unwrap();
        assert_eq!(restored.compact().unwrap().segments_after, 1);
        assert!(
            PriorityFrontier::load_checkpoint(&fresh.join(FRONTIER_FILE))
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            std::fs::read(fresh.join(SCHEDULE_FILE)).unwrap(),
            b"{\"schedule\":1}"
        );

        LocalIndex::restore(&backup, &source).unwrap();
        let replaced = LocalIndex::open(&source).unwrap();
        assert!(!replaced.has_url("https://later.example/"));
        assert_eq!(
            file_names(root.path()),
            [
                "backup",
                "backup.rxng-op.lock",
                "index",
                "index.rxng-op.lock",
                "nested"
            ]
        );
    }

    #[test]
    fn restore_refuses_a_directory_without_commit_metadata() {
        let root = TempDir::new().unwrap();
        let (source, backup, _) = backed_up(root.path());
        std::fs::remove_file(source.join("meta.json")).unwrap();
        assert!(LocalIndex::open(&source).is_err());
        let files = file_names(&source);
        assert!(LocalIndex::restore(&backup, &source).is_err());
        assert_eq!(file_names(&source), files);
    }

    #[test]
    fn restore_keeps_files_it_does_not_know() {
        let root = TempDir::new().unwrap();
        let (source, backup, _) = backed_up(root.path());
        let document = "0123456789abcdef0123456789abcdef.pdf";
        std::fs::write(source.join(document), "keep me").unwrap();
        let report = LocalIndex::restore(&backup, &source).unwrap();
        let kept = report.previous_dir.unwrap().join(document);
        assert_eq!(std::fs::read_to_string(kept).unwrap(), "keep me");

        let unrelated = root.path().join("documents");
        std::fs::create_dir(&unrelated).unwrap();
        std::fs::write(unrelated.join(document), "keep me").unwrap();
        std::fs::write(unrelated.join("meta.json"), "{}").unwrap();
        assert!(LocalIndex::restore(&backup, &unrelated).is_err());
        assert_eq!(file_names(&unrelated), [document, "meta.json"]);
    }

    /// Restoring must fail and leave the target and its surroundings alone.
    fn assert_rejected(root: &Path, source: &Path, backup: &Path, reason: &str) {
        let before = file_names(source);
        let around = file_names(root);
        let error = LocalIndex::restore(backup, source).unwrap_err();
        assert!(error.contains(reason), "{error:?} lacks {reason:?}");
        assert_eq!(file_names(source), before);
        assert_eq!(file_names(root), around);
        assert_eq!(LocalIndex::open(source).unwrap().document_count(), 2);
    }

    #[test]
    fn live_operations_reject_invalid_managed_metadata() {
        let dir = TempDir::new().unwrap();
        let index = index_with(dir.path(), &SAMPLE);
        let managed = dir.path().join(".managed.json");
        std::fs::write(managed, br#"["unknown.txt"]"#).unwrap();

        assert!(index.compact().unwrap_err().contains(".managed.json"));
        assert!(!LocalIndex::verify_dir(dir.path()).unwrap().ok);
        drop(index);
        assert!(
            LocalIndex::open_for_write(dir.path())
                .err()
                .unwrap()
                .contains(".managed.json")
        );
        assert!(
            LocalIndex::migrate(dir.path())
                .unwrap_err()
                .contains(".managed.json")
        );
    }

    #[test]
    fn verify_checks_the_crawler_checkpoint() {
        let dir = TempDir::new().unwrap();
        let index = index_with(dir.path(), &SAMPLE);
        std::fs::write(dir.path().join(FRONTIER_FILE), "{").unwrap();
        let report = index.verify().unwrap();
        assert!(!report.ok);
        assert!(
            report
                .errors
                .iter()
                .any(|error| error.contains(FRONTIER_FILE))
        );
    }

    #[test]
    fn restore_rejects_non_index_managed_files_with_valid_checksums() {
        use sha2::{Digest, Sha256};

        let root = TempDir::new().unwrap();
        let (source, backup, _) = backed_up(root.path());
        let sentinel = root.path().join("sentinel.txt");
        std::fs::write(&sentinel, "keep me").unwrap();
        let managed = ".managed.json";
        let invalid = br#"["sentinel.txt"]"#;
        std::fs::write(backup.join(managed), invalid).unwrap();
        edit_manifest(&backup, |manifest| {
            let entry = manifest
                .files
                .iter_mut()
                .find(|file| file.name == managed)
                .unwrap();
            manifest.total_bytes -= entry.bytes;
            entry.bytes = invalid.len() as u64;
            manifest.total_bytes += entry.bytes;
            entry.sha256 = Sha256::digest(invalid)
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
        });
        assert_rejected(root.path(), &source, &backup, "unsafe file name");
        let writer = LocalIndex::open_for_write(&source).unwrap();
        writer.upsert_page(&SAMPLE[1]).unwrap();
        writer.compact().unwrap();
        assert_eq!(std::fs::read_to_string(sentinel).unwrap(), "keep me");
    }

    #[cfg(unix)]
    #[test]
    fn sidecar_loaders_reject_symlinks_and_atomic_schedule_save_ignores_old_temp_name() {
        let root = TempDir::new().unwrap();
        let sentinel = root.path().join("sentinel");
        std::fs::write(&sentinel, "keep me").unwrap();
        let schedule_tmp = root.path().join(format!("{SCHEDULE_FILE}.tmp"));
        std::os::unix::fs::symlink(&sentinel, schedule_tmp).unwrap();
        rustxng::localindex::schedule::Schedule::default()
            .save(root.path())
            .unwrap();
        assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "keep me");

        for name in [INDEX_META_FILE, VECTORS_FILE] {
            let path = root.path().join(name);
            std::os::unix::fs::symlink(&sentinel, path).unwrap();
        }
        assert!(
            IndexMeta::load(root.path())
                .unwrap_err()
                .contains("not a regular file")
        );
        assert!(
            VectorStore::open(root.path())
                .unwrap_err()
                .contains("not a regular file")
        );
    }

    #[test]
    fn sidecar_byte_limits_are_checked_before_decoding() {
        let root = TempDir::new().unwrap();
        for (name, bytes) in [
            (INDEX_META_FILE, 64 * 1024),
            (VECTORS_FILE, 256 * 1024 * 1024),
        ] {
            std::fs::File::create(root.path().join(name))
                .unwrap()
                .set_len(bytes + 1)
                .unwrap();
        }
        assert!(
            IndexMeta::load(root.path())
                .unwrap_err()
                .contains("byte limit")
        );
        assert!(
            VectorStore::open(root.path())
                .unwrap_err()
                .contains("byte limit")
        );
    }

    #[test]
    fn operation_lock_blocks_reinitializing_an_interrupted_replacement() {
        let root = TempDir::new().unwrap();
        let (source, backup, _) = backed_up(root.path());
        let recovery = root.path().join("index.rxng-recovery");
        std::fs::rename(&source, &recovery).unwrap();

        assert!(
            LocalIndex::open_for_write(&source)
                .err()
                .unwrap()
                .contains("rxng-recovery")
        );
        assert!(LocalIndex::restore(&backup, &source).is_err());
        assert!(!source.exists());
        assert_eq!(LocalIndex::open(&recovery).unwrap().document_count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn backup_and_restore_reject_overlap_through_existing_symlink_ancestors() {
        let root = TempDir::new().unwrap();
        let (source, backup, _) = backed_up(root.path());
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&source, &alias).unwrap();
        let reader = LocalIndex::open(&source).unwrap();
        for dest in [
            alias.clone(),
            alias.join("missing/subdir"),
            root.path().to_path_buf(),
        ] {
            assert!(reader.backup(&dest).unwrap_err().contains("overlap"));
        }
        std::fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&backup, &alias).unwrap();
        for dest in [
            alias.clone(),
            alias.join("missing/subdir"),
            root.path().to_path_buf(),
        ] {
            assert!(
                LocalIndex::restore(&backup, &dest)
                    .unwrap_err()
                    .contains("overlap")
            );
        }
        assert!(!alias.join("missing").exists());
    }

    #[test]
    fn restore_bounds_manifest_and_declared_file_sizes() {
        let root = TempDir::new().unwrap();
        let (source, backup, original) = backed_up(root.path());
        edit_manifest(&backup, |manifest| {
            manifest.files[0].bytes = 4 * 1024 * 1024 * 1024 + 1;
        });
        assert_rejected(root.path(), &source, &backup, "byte budget");

        edit_manifest(&backup, |manifest| *manifest = original);
        let path = backup.join(BACKUP_MANIFEST_FILE);
        std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(8 * 1024 * 1024 + 1)
            .unwrap();
        assert_rejected(root.path(), &source, &backup, "byte limit");
    }

    #[test]
    fn tampered_backups_are_rejected() {
        for extension in ["store", "idx", "json", "bin"] {
            let root = TempDir::new().unwrap();
            let (source, backup, _) = backed_up(root.path());
            if extension == "json" {
                std::fs::write(backup.join("meta.json"), "{}").unwrap();
            } else {
                damage(&backup, extension);
            }
            assert_rejected(root.path(), &source, &backup, "checksum");
        }
        let root = TempDir::new().unwrap();
        let (source, backup, manifest) = backed_up(root.path());
        edit_manifest(&backup, |manifest| manifest.num_docs = 99);
        assert_rejected(root.path(), &source, &backup, "manifest");
        edit_manifest(&backup, |changed| *changed = manifest.clone());
        std::fs::remove_file(backup.join(SCHEDULE_FILE)).unwrap();
        assert_rejected(root.path(), &source, &backup, SCHEDULE_FILE);
        std::fs::remove_file(backup.join(BACKUP_MANIFEST_FILE)).unwrap();
        assert_rejected(root.path(), &source, &backup, BACKUP_MANIFEST_FILE);
    }

    #[test]
    fn manifests_cannot_name_files_outside_the_backup() {
        let root = TempDir::new().unwrap();
        let (source, backup, manifest) = backed_up(root.path());
        std::fs::write(root.path().join("outside"), "secret").unwrap();
        for name in [
            "../outside",
            "/etc/hostname",
            "..",
            "",
            "a/../../outside",
            "..\\outside",
            "C:outside",
            ".tantivy-writer.lock",
            BACKUP_MANIFEST_FILE,
        ] {
            edit_manifest(&backup, |changed| {
                *changed = manifest.clone();
                changed.files[0].name = name.to_string();
            });
            assert_rejected(root.path(), &source, &backup, "unsafe file name");
        }
        edit_manifest(&backup, |changed| {
            *changed = manifest.clone();
            changed.files.push(manifest.files[0].clone());
        });
        assert_rejected(root.path(), &source, &backup, "duplicate");
        edit_manifest(&backup, |changed| {
            *changed = manifest.clone();
            changed.files.retain(|file| file.name != "meta.json");
        });
        assert_rejected(root.path(), &source, &backup, "meta.json");
    }

    #[cfg(unix)]
    #[test]
    fn links_in_backups_are_rejected() {
        let root = TempDir::new().unwrap();
        let (source, backup, _) = backed_up(root.path());
        let moved = root.path().join("moved");
        std::fs::rename(backup.join(SCHEDULE_FILE), &moved).unwrap();
        std::os::unix::fs::symlink(&moved, backup.join(SCHEDULE_FILE)).unwrap();
        assert_rejected(root.path(), &source, &backup, "not a regular file");
    }

    #[test]
    fn damaged_indexes_are_not_backed_up() {
        let root = TempDir::new().unwrap();
        let source = root.path().join("index");
        drop(index_with(&source, &SAMPLE));
        damage(&source, "store");
        let index = LocalIndex::open(&source).unwrap();
        assert!(index.backup(&root.path().join("backup")).is_err());
        assert_eq!(
            file_names(root.path()),
            ["backup.rxng-op.lock", "index", "index.rxng-op.lock"]
        );
    }

    #[test]
    fn restore_waits_for_no_writer() {
        let root = TempDir::new().unwrap();
        let (source, backup, _) = backed_up(root.path());
        let writer = LocalIndex::open_for_write(&source).unwrap();
        assert!(LocalIndex::restore(&backup, &source).is_err());
        writer.upsert_page(&SAMPLE[1]).unwrap();
        assert_eq!(
            file_names(root.path()),
            [
                "backup",
                "backup.rxng-op.lock",
                "index",
                "index.rxng-op.lock"
            ]
        );
    }
}

mod vectors {
    use super::*;

    fn entries() -> Vec<(String, Vec<f32>)> {
        vec![
            (SAMPLE[0].url.to_string(), vec![2.0, 0.0, 0.0]),
            (SAMPLE[1].url.to_string(), vec![3.0, 4.0, 0.0]),
            (SAMPLE[2].url.to_string(), vec![0.0, 0.0, 0.5]),
        ]
    }

    #[test]
    fn stores_survive_a_round_trip_and_rank_by_cosine() {
        let dir = TempDir::new().unwrap();
        assert_eq!(VectorStore::open(dir.path()).unwrap(), None);
        VectorStore::save_atomic(dir.path(), &entries()).unwrap();
        assert_eq!(file_names(dir.path()), [VECTORS_FILE]);
        let store = VectorStore::open(dir.path()).unwrap().unwrap();
        assert_eq!((store.len(), store.dimension()), (3, 3));
        // Length does not matter, only direction.
        let ranked = store.search(&[10.0, 0.0, 0.0], 2);
        assert_eq!(ranked[0].0, SAMPLE[0].url);
        assert!((ranked[0].1 - 1.0).abs() < 1e-6);
        assert_eq!(ranked[1].0, SAMPLE[1].url);
        assert!((ranked[1].1 - 0.6).abs() < 1e-6);
        assert_eq!(store.search(&[1.0, 0.0, 0.0], 100).len(), 3);
        for unusable in [&[1.0, 0.0][..], &[0.0; 3], &[f32::NAN; 3]] {
            assert!(store.search(unusable, 5).is_empty());
        }

        VectorStore::save_atomic(dir.path(), &[]).unwrap();
        assert!(VectorStore::open(dir.path()).unwrap().unwrap().is_empty());
    }

    #[test]
    fn damaged_vectors_are_refused_and_reported() {
        let dir = TempDir::new().unwrap();
        let index = index_with(dir.path(), &SAMPLE);
        VectorStore::save_atomic(dir.path(), &entries()).unwrap();
        assert!(index.verify().unwrap().ok);
        damage(dir.path(), "bin");
        assert!(
            VectorStore::open(dir.path())
                .unwrap_err()
                .contains("checksum")
        );
        let report = index.verify().unwrap();
        assert!(!report.ok && report.checksum_ok, "{report:?}");
        assert!(
            index
                .search_hybrid_vector("rust", Some(&[1.0, 0.0, 0.0]), 5, 0.5)
                .is_err()
        );
    }

    #[test]
    fn hybrid_search_fuses_both_rankings() {
        let dir = TempDir::new().unwrap();
        let index = index_with(dir.path(), &SAMPLE);
        let towards_tokio = [0.6, 0.8, 0.0];
        let hybrid = |vector: Option<&[f32]>, alpha| {
            index
                .search_hybrid_vector("所有権", vector, 10, alpha)
                .unwrap()
        };
        let bm25 = index.search("所有権", 10).unwrap();
        assert_eq!(hybrid(None, 0.5), bm25);
        assert_eq!(hybrid(Some(&towards_tokio), 0.5), bm25, "no vectors stored");

        let mut stored = entries();
        stored.push(("https://gone.example/".to_string(), vec![0.6, 0.8, 0.0]));
        VectorStore::save_atomic(dir.path(), &stored).unwrap();
        let hits = hybrid(Some(&towards_tokio), 0.5);
        assert_eq!(hits.len(), 3, "deleted pages are skipped: {hits:?}");
        // Found by both rankings, so it beats the best of either one.
        assert_eq!(hits[0].url, SAMPLE[0].url);
        assert_eq!(hits[1].url, SAMPLE[1].url);
        assert_eq!(hits[1].title, SAMPLE[1].title);
        assert!((hits[1].semantic.unwrap() - 1.0).abs() < 1e-6);
        assert!(hits[0].score > hits[1].score && hits[1].score > hits[2].score);

        assert_eq!(hybrid(Some(&towards_tokio), 1.0)[0].url, SAMPLE[1].url);
        let words_only = hybrid(Some(&towards_tokio), 0.0);
        assert_eq!(words_only.len(), 1);
        assert_eq!(words_only[0].url, SAMPLE[0].url);

        for (vector, alpha) in [(&[1.0, 0.0][..], 0.5), (&towards_tokio, f32::NAN)] {
            assert!(
                index
                    .search_hybrid_vector("rust", Some(vector), 5, alpha)
                    .is_err()
            );
        }
        let report = index.verify().unwrap();
        assert!(report.ok && report.warnings.len() == 1, "{report:?}");

        // A replaced file is picked up without reopening the index.
        VectorStore::save_atomic(dir.path(), &entries()[2..]).unwrap();
        let hits = hybrid(Some(&[0.0, 0.0, 1.0]), 1.0);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url, SAMPLE[2].url);
    }
}
