//! Offline scale benchmark of the local index on a generated EN/JA/KO corpus.
//!
//! cargo run --release --example index_scale_bench -- --docs 10000 --queries 200

use std::path::Path;
use std::time::Instant;

use rustxng::localindex::{LocalIndex, Page, SCHEMA_VERSION};
use serde_json::{Value, json};

const USAGE: &str = "usage: index_scale_bench [--docs N] [--queries N] [--seed N]";
/// Commits during indexing, so compaction has segments to merge.
const COMMITS: usize = 10;

struct Options {
    docs: usize,
    queries: usize,
    seed: u64,
}

impl Options {
    fn parse() -> Result<Self, String> {
        let mut options = Self {
            docs: 10_000,
            queries: 200,
            seed: 1,
        };
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            let value = args.next().ok_or(USAGE)?;
            let number: u64 = value
                .parse()
                .map_err(|_| format!("invalid value for {arg}: {value}"))?;
            match arg.as_str() {
                "--docs" => options.docs = number as usize,
                "--queries" => options.queries = number as usize,
                "--seed" => options.seed = number,
                _ => return Err(format!("unknown option {arg}\n{USAGE}")),
            }
        }
        if options.docs == 0 || options.queries == 0 {
            return Err("--docs and --queries must be positive".to_string());
        }
        Ok(options)
    }
}

/// SplitMix64, so that every run indexes the same corpus.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[(self.next() % items.len() as u64) as usize]
    }
}

struct Language {
    code: &'static str,
    /// Text between a product and its topic in a title.
    joiner: &'static str,
    topics: [&'static str; 12],
    /// Sentences with `{p}` for the product and `{t}` for a topic.
    sentences: [&'static str; 8],
}

const PRODUCTS: [&str; 16] = [
    "Rust",
    "Tokio",
    "PostgreSQL",
    "Kubernetes",
    "Python",
    "SQLite",
    "Linux",
    "Docker",
    "Redis",
    "Git",
    "HTTP2",
    "WebAssembly",
    "TypeScript",
    "Nginx",
    "Kafka",
    "GraphQL",
];

const LANGUAGES: [Language; 3] = [
    Language {
        code: "en",
        joiner: " ",
        topics: [
            "memory management",
            "error handling",
            "connection pooling",
            "query planning",
            "task scheduling",
            "access control",
            "replication lag",
            "garbage collection",
            "schema migration",
            "flow control",
            "cache invalidation",
            "deadlock detection",
        ],
        sentences: [
            "This guide explains how {p} approaches {t} in production systems.",
            "Most outages caused by {t} can be traced to a missing timeout.",
            "The default configuration of {p} is safe but rarely the fastest.",
            "Measure {t} before and after every change, and keep the raw numbers.",
            "Operators should monitor queue depth, latency and the rate of retries.",
            "A worked example shows {t} with {p} on a small cluster of three nodes.",
            "The following table lists the limits that apply to each release.",
            "Older versions of {p} behave differently when the disk is full.",
        ],
    },
    Language {
        code: "ja",
        joiner: "の",
        topics: [
            "メモリ管理",
            "エラー処理",
            "接続プール",
            "実行計画",
            "タスク割り当て",
            "アクセス制御",
            "複製の遅延",
            "所有権",
            "スキーマ移行",
            "流量制御",
            "キャッシュ無効化",
            "デッドロック検出",
        ],
        sentences: [
            "この記事では{p}における{t}の考え方を説明します。",
            "{t}が原因の障害は、タイムアウトの設定漏れで起きることが多いです。",
            "{p}の初期設定は安全ですが、最速とは限りません。",
            "変更の前後で{t}を計測し、元の数値を残しておきます。",
            "運用担当者は待ち行列の長さと応答時間、再試行の頻度を監視します。",
            "三台の小さな構成を使い、{p}で{t}を確認する手順を示します。",
            "次の表は、バージョンごとの上限値をまとめたものです。",
            "古い{p}では、ディスクの空き容量がないときの動作が異なります。",
        ],
    },
    Language {
        code: "ko",
        joiner: "의 ",
        topics: [
            "메모리 관리",
            "오류 처리",
            "연결 풀",
            "실행 계획",
            "작업 스케줄링",
            "접근 제어",
            "복제 지연",
            "소유권",
            "스키마 마이그레이션",
            "흐름 제어",
            "캐시 무효화",
            "교착 상태 감지",
        ],
        sentences: [
            "이 문서는 {p}에서 {t}를 다루는 방법을 설명합니다.",
            "{t} 때문에 생기는 장애는 대부분 시간 제한 설정이 없어서 발생합니다.",
            "{p}의 기본 설정은 안전하지만 가장 빠르지는 않습니다.",
            "변경 전후에 {t}를 측정하고 원래 수치를 보관하세요.",
            "운영자는 대기열 길이와 응답 시간, 재시도 비율을 관찰해야 합니다.",
            "세 대로 구성된 작은 클러스터에서 {p}의 {t}를 확인합니다.",
            "다음 표는 버전별 제한 값을 정리한 것입니다.",
            "오래된 {p} 버전은 디스크가 가득 찼을 때 다르게 동작합니다.",
        ],
    },
];

struct Document {
    url: String,
    title: String,
    body: String,
    lang: &'static str,
    /// Finds this document and no other one.
    known_item_query: String,
    topic_query: String,
}

impl Document {
    fn generate(number: usize, random: &mut Random) -> Self {
        let language = &LANGUAGES[number % LANGUAGES.len()];
        let product = random.pick(&PRODUCTS);
        let topic = random.pick(&language.topics);
        let code = format!("ERR{number:07}");
        let subject = format!("{product}{}{topic}", language.joiner);
        let mut body = String::new();
        for _ in 0..8 + random.next() % 24 {
            let mentioned = if random.next() % 2 == 0 {
                topic
            } else {
                random.pick(&language.topics)
            };
            let sentence = random.pick(&language.sentences);
            body.push_str(&sentence.replace("{p}", product).replace("{t}", mentioned));
            body.push(' ');
        }
        body.push_str(&code);
        Self {
            url: format!(
                "https://docs{}.example{}.org/{}/{number}",
                number % 50,
                number % 7,
                product.to_lowercase()
            ),
            title: format!("{subject} {number}"),
            body,
            lang: language.code,
            known_item_query: format!("{subject} {code}"),
            topic_query: subject,
        }
    }

    fn page(&self) -> Page<'_> {
        Page {
            url: &self.url,
            title: &self.title,
            body: &self.body,
            lang: self.lang,
            snippet: "",
        }
    }
}

fn milliseconds(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

fn latency_summary(mut samples: Vec<f64>) -> Value {
    samples.sort_by(f64::total_cmp);
    let percentile =
        |percent: usize| samples[(samples.len() * percent).div_ceil(100).saturating_sub(1)];
    json!({
        "p50_ms": percentile(50), "p95_ms": percentile(95), "p99_ms": percentile(99),
        "samples": samples.len(),
    })
}

/// Times known-item, topic and domain-filtered searches after one warmup pass.
fn measure_queries(index: &LocalIndex, targets: &[&Document]) -> Result<Value, String> {
    let domains = ["example3.org".to_string()];
    let mut known = Vec::with_capacity(targets.len());
    let mut topic = Vec::with_capacity(targets.len());
    let mut filtered = Vec::with_capacity(targets.len());
    let (mut first, mut found) = (0, 0);
    for measured in [false, true] {
        for target in targets {
            let start = Instant::now();
            let hits = index.search(&target.known_item_query, 10)?;
            let elapsed = milliseconds(start);
            if !measured {
                index.search(&target.topic_query, 10)?;
                index.search_filtered(&target.topic_query, 10, &domains, &[], false)?;
                continue;
            }
            known.push(elapsed);
            let rank = hits.iter().position(|hit| hit.url == target.url);
            first += usize::from(rank == Some(0));
            found += usize::from(rank.is_some());

            let start = Instant::now();
            index.search(&target.topic_query, 10)?;
            topic.push(milliseconds(start));
            let start = Instant::now();
            let hits = index.search_filtered(&target.topic_query, 10, &domains, &[], false)?;
            filtered.push(milliseconds(start));
            if hits.iter().any(|hit| !hit.url.contains(".example3.org/")) {
                return Err("a domain filter let another host through".to_string());
            }
        }
    }
    Ok(json!({
        "known_item": latency_summary(known), "topic": latency_summary(topic),
        "domain_filtered": latency_summary(filtered),
        "known_item_hit_at_1": first as f64 / targets.len() as f64,
        "known_item_hit_at_10": found as f64 / targets.len() as f64,
    }))
}

/// Flips one byte of the largest file in a backup.
fn corrupt(backup: &Path) -> Result<(), String> {
    let describe = |error: std::io::Error| error.to_string();
    let mut largest = (0, None);
    for entry in std::fs::read_dir(backup).map_err(describe)? {
        let path = entry.map_err(describe)?.path();
        let bytes = std::fs::metadata(&path).map_err(describe)?.len();
        if bytes > largest.0 {
            largest = (bytes, Some(path));
        }
    }
    let path = largest.1.ok_or("the backup is empty")?;
    let mut content = std::fs::read(&path).map_err(describe)?;
    let middle = content.len() / 2;
    content[middle] ^= 0xff;
    std::fs::write(&path, content).map_err(describe)
}

fn require(condition: bool, message: &str) -> Result<(), String> {
    condition.then_some(()).ok_or_else(|| message.to_string())
}

fn run(options: &Options) -> Result<Value, String> {
    let root = tempfile::tempdir().map_err(|error| error.to_string())?;
    let live = root.path().join("index");
    let mut random = Random(options.seed);
    let documents: Vec<Document> = (0..options.docs)
        .map(|number| Document::generate(number, &mut random))
        .collect();
    let text_bytes: usize = documents
        .iter()
        .map(|document| document.title.len() + document.body.len())
        .sum();

    let index = LocalIndex::open_for_write(&live)?;
    let start = Instant::now();
    for batch in documents.chunks(options.docs.div_ceil(COMMITS)) {
        for document in batch {
            index.add(&document.page())?;
        }
        index.commit()?;
    }
    let indexing_ms = milliseconds(start);
    require(
        index.document_count() == options.docs as u64,
        "documents were lost while indexing",
    )?;

    let targets: Vec<&Document> = (0..options.queries)
        .map(|_| random.pick(&documents))
        .collect();
    let before_compact = measure_queries(&index, &targets)?;

    let start = Instant::now();
    let compact = index.compact()?;
    let compact_ms = milliseconds(start);
    let after_compact = measure_queries(&index, &targets)?;

    let start = Instant::now();
    let verified = index.verify()?;
    let verify_ms = milliseconds(start);
    require(verified.ok, "verification failed")?;

    let mut upserts = Vec::new();
    for document in documents.iter().take(20) {
        let start = Instant::now();
        index.upsert_page(&document.page())?;
        upserts.push(milliseconds(start));
    }

    let backup = root.path().join("backup");
    let start = Instant::now();
    let manifest = index.backup(&backup)?;
    let backup_ms = milliseconds(start);

    let restored = root.path().join("restored");
    let start = Instant::now();
    let restore = LocalIndex::restore(&backup, &restored)?;
    let restore_ms = milliseconds(start);
    let reopened = LocalIndex::open(&restored)?;
    require(
        restore.num_docs == options.docs as u64
            && reopened.search(&targets[0].known_item_query, 10)?
                == index.search(&targets[0].known_item_query, 10)?,
        "the restored index differs",
    )?;

    corrupt(&backup)?;
    let rejection = LocalIndex::restore(&backup, &root.path().join("rejected"));
    require(rejection.is_err(), "a corrupt backup was restored")?;

    Ok(json!({
        "schema_version": SCHEMA_VERSION, "docs": options.docs, "queries": options.queries,
        "seed": options.seed, "release_build": !cfg!(debug_assertions),
        "corpus_text_bytes": text_bytes,
        "indexing": {
            "ms": indexing_ms,
            "docs_per_second": options.docs as f64 / (indexing_ms / 1000.0),
            "bytes_per_doc": compact.bytes_after as f64 / options.docs as f64,
            "index_to_text_ratio": compact.bytes_after as f64 / text_bytes as f64,
        },
        "search_before_compact": before_compact,
        "compact": {
            "ms": compact_ms, "report": compact,
            "saved_percent": 100.0
                * (1.0 - compact.bytes_after as f64 / compact.bytes_before as f64),
        },
        "search_after_compact": after_compact,
        "verify": { "ms": verify_ms, "report": verified },
        "upsert": latency_summary(upserts),
        "backup": {
            "ms": backup_ms, "files": manifest.files.len(), "bytes": manifest.total_bytes,
        },
        "restore": { "ms": restore_ms, "num_docs": restore.num_docs },
        "corruption": { "detected": true, "error": rejection.err() },
    }))
}

fn main() {
    match Options::parse().and_then(|options| run(&options)) {
        Ok(report) => println!("{report:#}"),
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(1);
        }
    }
}
