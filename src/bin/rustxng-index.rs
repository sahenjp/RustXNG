//! Crawl a seed list into the local index, query it, and maintain it.
//!
//!   rustxng-index crawl --seeds seeds.txt --out ./index-data --max-pages 2000
//!       [--sitemaps] [--auto-sitemaps] [--resume] [--within-seed-path] [--skip-indexed]
//!       [--max-per-host N] [--workers N] [--since RFC3339]
//!       [--prune-missing [--scope PREFIX] [--dry-run]]
//!   rustxng-index crawl --plan crawl-plan.toml --out ./index-data [--due]
//!   rustxng-index search --index ./index-data "tokio runtime"
//!   rustxng-index stats --index ./index-data
//!   rustxng-index schedule --index ./index-data
//!   rustxng-index verify|compact|backup DEST|restore FROM|migrate --index ./index-data
//!   rustxng-index upsert-url URL --title T --body B --index ./index-data
//!   rustxng-index delete-url URL --index ./index-data
//!   rustxng-index embed --embedding-url URL --embedding-model MODEL --index ./index-data
//!
//! Requests stay on the seed sites, obey robots and page directives, and share
//! per-host pacing. Downloads, pending URLs, and sitemap traversal are bounded.
//! The pending frontier and the per-URL metadata are checkpointed inside the
//! index directory, so an interrupted crawl resumes with `--resume`.
//!
//! A recrawl replaces the documents it visits and keeps the rest; unchanged
//! pages (304 or the same content hash) are not rewritten. The deletion pass
//! (`--prune-missing`) and the freshness cutoff (`--since`) are opt-in and
//! only run after a complete pass over the scope.
//!
//! A plan file declares the sites and how often each is crawled. The next due
//! time, the last attempt and the consecutive failures are stored with the
//! index, so an external batch scheduler decides when to start the command and
//! the command decides which sites are due.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rustxng::crawl::{self, ChangeFreq, Directives, SitemapUrl};
use rustxng::crawler::adaptive::{AdaptivePolicy, StorageBudget, StorageVerdict};
use rustxng::crawler::frontier::{CrawlSource, FrontierEntry, PriorityFrontier};
use rustxng::crawler::metadata::{ChangeOutcome, UrlMetaStore};
use rustxng::crawler::politeness::{HostPermit, HostPoliteness};
use rustxng::localindex::schedule::{self, CrawlPlan, PlannedSite, Schedule};
use rustxng::localindex::vector::{VECTORS_FILE, VectorStore};
use rustxng::localindex::{LocalIndex, Page, has_cjk};
use rustxng::robots::Robots;
use scraper::{Html, Selector};
use tantivy::collector::DocSetCollector;
use tantivy::query::AllQuery;
use tantivy::{ReloadPolicy, TantivyDocument};

/// Skip files that are not pages.
const SKIP_EXTENSIONS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".gif", ".svg", ".webp", ".ico", ".css", ".js", ".json", ".zip",
    ".gz", ".tar", ".pdf", ".mp4", ".mp3", ".woff", ".woff2", ".ttf", ".xml", ".rss", ".txt",
];

/// Decoded body bytes read from one page.
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
/// Most redirects followed for one request.
const MAX_REDIRECTS: usize = 5;
const ROBOTS_MAX_BYTES: usize = 512 * 1024;
const SITEMAP_MAX_BYTES: usize = 10 * 1024 * 1024;
const SITEMAP_MAX_LOCATIONS: usize = 50_000;
/// Longest pause after a 429/503 without a usable `Retry-After`.
const DEFAULT_BACKOFF: Duration = Duration::from_secs(30);
/// Longest `Retry-After` we are willing to honour.
const MAX_BACKOFF: Duration = Duration::from_secs(300);

fn usage() {
    println!(
        "usage: rustxng-index <command> [options]

crawl (also --crawl)
  --seeds FILE            seed URLs, one per line (required without --plan)
  --plan FILE             TOML plan of sites and their crawl intervals;
                          without --due every site is crawled and rescheduled
  --due                   with --plan: crawl only the sites whose turn it is
  --out DIR, --index DIR index directory (default index-data)
  --max-pages N           stop after N pages (default 500)
  --max-depth N           follow links N levels deep (default 2)
  --max-per-host N        pages taken from one host (default 2000)
  --max-queue N          pending URLs kept (default 10000)
  --max-sitemaps N        sitemap documents read per origin (default 64)
  --delay-ms N            pause between requests to one host (default 1000)
  --workers N             download threads (default 4)
  --contact TEXT          mail address or URL announced in the user agent
  --sitemaps              also read the hosts' sitemaps
  --auto-sitemaps         also discover sitemaps (robots.txt, <link rel=\"sitemap\">,
                          /sitemap.xml) and seed them with priority/changefreq
  --resume                resume the pending URLs from the matching checkpoint
  --checkpoint-interval N save frontier and url metadata every N pages (default 50)
  --max-concurrent-per-host N in-flight requests to one host (default 1)
  --max-retries N         requeue transient failures with backoff (default 3)
  --max-index-bytes N     stop when the index directory grows past N bytes
  --evict-on-budget       with --max-index-bytes: evict the least-changed pages
  --within-seed-path      stay under the seeds' directories
  --skip-indexed          do not download sitemap URLs the index already holds
  --since RFC3339         refetch only documents indexed before this instant
                          (needs --sitemaps or --auto-sitemaps)
  --prune-missing         delete documents in scope that this run never visited
  --scope PREFIX          URL prefix covered by --prune-missing (repeatable)
  --dry-run               report what --prune-missing would delete

search (also --search)
  --index DIR             index directory (default index-data)
  --limit N               results to print (default 10)
  QUERY...                words to look for

stats (also --stats)
  --index DIR             index directory (default index-data)

schedule (also --schedule, --report-schedule)
  --index DIR             index directory (default index-data)

verify (also --verify)   check the index, print a JSON report, exit non-zero
  --index DIR             when the report is not ok
compact (also --compact) merge all segments into one, print a JSON report
  --index DIR
backup (also --backup DEST_DIR, or: backup --out DEST_DIR)
  --index DIR             copy the last commit into DEST_DIR, print the JSON
                          manifest
restore (also --restore BACKUP_DIR, or: restore --from BACKUP_DIR)
  --index DIR             replace the index with the verified backup
migrate (also --migrate) rebuild an older-schema index with the current one
  --index DIR
upsert-url (also --upsert-url URL)
  --title T --body B | --body-file PATH [--lang L] [--snippet S]
  --index DIR             index one document at once
delete-url (also --delete-url URL)
  --index DIR             remove one document at once
embed (also --embed)     write <index>/vectors.bin from an embeddings endpoint
  --embedding-url URL     OpenAI-compatible /embeddings endpoint (required)
  --embedding-model MODEL model name sent with every batch (required)
  --embedding-api-key KEY bearer token, or RUSTXNG_EMBEDDING_API_KEY
  --allow-private-embedding-url allow a loopback/private operator endpoint
  --batch-size N          texts per request (default 64)
  --index DIR

--help                  show this text"
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = args.first().cloned() else {
        usage();
        std::process::exit(2);
    };
    if matches!(command.as_str(), "--help" | "-h" | "help") {
        usage();
        return;
    }
    // Commands work both as `rustxng-index verify` and as `rustxng-index --verify`.
    let name = command.strip_prefix("--").unwrap_or(&command);
    let result = match name {
        "crawl" | "search" | "stats" | "schedule" | "report-schedule" => {
            Options::parse_for(name, &args[1..]).and_then(|options| match name {
                "crawl" => crawl(&options),
                "search" => search(&options),
                "stats" => stats(&options),
                _ => report_schedule(&options),
            })
        }
        "verify" | "compact" | "backup" | "restore" | "migrate" | "upsert-url" | "delete-url"
        | "embed" => run_maintenance(name, &args[1..]),
        other => {
            eprintln!("unknown command: {other}");
            std::process::exit(2);
        }
    };
    if let Err(error) = result {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

/// Checkpoint of the pending crawl frontier inside the index directory.
const FRONTIER_CHECKPOINT_FILE: &str = "crawl-frontier.json";

/// Set by the SIGINT/SIGTERM listener; the crawl winds down like a clean stop.
static INTERRUPT: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
static INTERRUPT_HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);

/// Unix SIGINT/SIGTERM set the flag; the crawl then stops accepting URLs,
/// commits, and saves its checkpoints. Other platforms keep the default
/// signal behaviour.
#[cfg(unix)]
fn install_interrupt_hook() -> Result<(), String> {
    if INTERRUPT_HOOK_INSTALLED.swap(true, Ordering::SeqCst) {
        return Ok(());
    }
    let (ready, started) = std::sync::mpsc::sync_channel(0);
    std::thread::spawn(move || -> std::io::Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(async {
            use tokio::signal::unix::{SignalKind, signal};
            let mut interrupt = signal(SignalKind::interrupt())?;
            let mut terminate = signal(SignalKind::terminate())?;
            let _ = ready.send(());
            loop {
                tokio::select! {
                    _ = interrupt.recv() => {}
                    _ = terminate.recv() => {}
                }
                INTERRUPT.store(true, Ordering::SeqCst);
            }
        })
    });
    started
        .recv()
        .map_err(|_| "could not install crawl signal handlers".into())
}

#[cfg(not(unix))]
fn install_interrupt_hook() -> Result<(), String> {
    Ok(())
}

fn interrupt_requested() -> bool {
    INTERRUPT.load(Ordering::Acquire)
}

/// Monotonic milliseconds for the politeness clock.
fn now_ms() -> u64 {
    static BASE: OnceLock<Instant> = OnceLock::new();
    BASE.get_or_init(Instant::now).elapsed().as_millis() as u64
}

fn option_value<'a>(
    args: &mut impl Iterator<Item = &'a String>,
    flag: &str,
) -> Result<&'a str, String> {
    args.next()
        .map(String::as_str)
        .filter(|value| !value.starts_with("--"))
        .ok_or_else(|| format!("{flag} requires a value"))
}

fn number<T: std::str::FromStr + Default + PartialEq>(
    value: &str,
    flag: &str,
    allow_zero: bool,
) -> Result<T, String> {
    let parsed = value
        .parse::<T>()
        .ok()
        .filter(|_| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()));
    parsed
        .filter(|parsed| allow_zero || *parsed != T::default())
        .ok_or_else(|| {
            let range = if allow_zero {
                "non-negative"
            } else {
                "positive"
            };
            format!("{flag} requires a {range} integer")
        })
}

fn invalidate_metadata(index: &Path, url: &str) -> Result<(), String> {
    let mut meta =
        UrlMetaStore::load(index).map_err(|error| format!("load url metadata: {error}"))?;
    if meta.remove(url).is_some() {
        meta.save(index)
            .map_err(|error| format!("save url metadata: {error}"))?;
    }
    Ok(())
}

/// The maintenance and single-document commands, in flag or subcommand form.
fn run_maintenance(command: &str, args: &[String]) -> Result<(), String> {
    let mut index = PathBuf::from("index-data");
    let mut positional: Vec<String> = Vec::new();
    let mut directory: Option<PathBuf> = None;
    let mut title = String::new();
    let mut body = None;
    let mut body_file: Option<PathBuf> = None;
    let mut lang: Option<String> = None;
    let mut snippet: Option<String> = None;
    let mut embedding_url: Option<String> = None;
    let mut embedding_model: Option<String> = None;
    let mut embedding_api_key: Option<String> = None;
    let mut allow_private_embedding = false;
    let mut batch_size = 64_usize;
    let max_positionals = usize::from(matches!(
        command,
        "backup" | "restore" | "upsert-url" | "delete-url"
    ));
    let mut args = args.iter();
    while let Some(arg) = args.next().map(String::as_str) {
        let mut next = || option_value(&mut args, arg);
        match (command, arg) {
            (_, "--index") => {
                let value = next()?;
                if value.is_empty() {
                    return Err("--index requires a directory".into());
                }
                index = PathBuf::from(value);
            }
            ("backup", "--out" | "--dest") | ("restore", "--from") if directory.is_none() => {
                directory = Some(PathBuf::from(next()?));
            }
            ("upsert-url" | "delete-url", "--url") => positional.push(next()?.to_string()),
            ("upsert-url", "--title") => title = next()?.to_string(),
            ("upsert-url", "--body") => body = Some(next()?.to_string()),
            ("upsert-url", "--body-file") => body_file = Some(PathBuf::from(next()?)),
            ("upsert-url", "--lang") => lang = Some(next()?.to_string()),
            ("upsert-url", "--snippet") => snippet = Some(next()?.to_string()),
            ("embed", "--embedding-url") => embedding_url = Some(next()?.to_string()),
            ("embed", "--embedding-model") => embedding_model = Some(next()?.to_string()),
            ("embed", "--embedding-api-key") => embedding_api_key = Some(next()?.to_string()),
            ("embed", "--allow-private-embedding-url") => allow_private_embedding = true,
            ("embed", "--batch-size") => batch_size = number(next()?, arg, false)?,
            (_, value) if !value.starts_with('-') && positional.len() < max_positionals => {
                positional.push(value.to_string());
            }
            ("embed", _) => return Err("unexpected argument for embed".into()),
            _ => return Err(format!("unexpected argument for {command}: {arg}")),
        }
    }
    if positional.len() > max_positionals || (directory.is_some() && !positional.is_empty()) {
        return Err(format!("{command} accepts only one positional argument"));
    }
    match command {
        "verify" => {
            let report = LocalIndex::verify_dir(&index)?;
            print_json(&report)?;
            if !report.ok {
                return Err(format!(
                    "index at {} is damaged: {}",
                    index.display(),
                    report.errors.join("; ")
                ));
            }
        }
        "compact" => {
            let handle = LocalIndex::open_for_write(&index)?;
            print_json(&handle.compact()?)?;
        }
        "backup" => {
            let dest = positional
                .first()
                .map(PathBuf::from)
                .or(directory)
                .ok_or("backup needs a destination directory")?;
            let handle = LocalIndex::open(&index)?;
            print_json(&handle.backup(&dest)?)?;
        }
        "restore" => {
            let from = positional
                .first()
                .map(PathBuf::from)
                .or(directory)
                .ok_or("restore needs a backup directory")?;
            print_json(&LocalIndex::restore(&from, &index)?)?;
        }
        "migrate" => print_json(&LocalIndex::migrate(&index)?)?,
        "upsert-url" => {
            let raw = positional.first().ok_or("upsert-url needs a URL")?;
            let url =
                crawl::normalize_url(raw).ok_or_else(|| format!("not an HTTP(S) URL: {raw}"))?;
            if body.is_some() && body_file.is_some() {
                return Err("--body and --body-file cannot be combined".into());
            }
            let body = if let Some(path) = body_file {
                let mut bytes = Vec::new();
                std::fs::File::open(&path)
                    .and_then(|file| file.take(MAX_BODY_BYTES as u64 + 1).read_to_end(&mut bytes))
                    .map_err(|error| format!("read {path:?}: {error}"))?;
                if bytes.len() > MAX_BODY_BYTES {
                    return Err(format!("--body-file exceeds {MAX_BODY_BYTES} bytes"));
                }
                String::from_utf8(bytes).map_err(|_| format!("{path:?} is not UTF-8"))?
            } else {
                body.unwrap_or_default()
            };
            if title.trim().is_empty() && body.trim().is_empty() {
                return Err("upsert-url requires a non-empty title or body".into());
            }
            let lang = lang.unwrap_or_else(|| {
                if has_cjk(&title) || has_cjk(&body) {
                    "ja".to_string()
                } else {
                    "en".to_string()
                }
            });
            let handle = LocalIndex::open_for_write(&index)?;
            handle.upsert_page(&Page {
                url: &url,
                title: &title,
                body: &body,
                lang: &lang,
                snippet: snippet.as_deref().unwrap_or(""),
            })?;
            invalidate_metadata(&index, &url)?;
            print_json(&serde_json::json!({
                "ok": true,
                "url": url,
                "documents": handle.document_count(),
            }))?;
        }
        "delete-url" => {
            let raw = positional.first().ok_or("delete-url needs a URL")?;
            let url =
                crawl::normalize_url(raw).ok_or_else(|| format!("not an HTTP(S) URL: {raw}"))?;
            let handle = LocalIndex::open_for_write(&index)?;
            let deleted = handle.delete_url(&url)?;
            invalidate_metadata(&index, &url)?;
            print_json(&serde_json::json!({
                "ok": true,
                "url": url,
                "deleted": deleted,
                "documents": handle.document_count(),
            }))?;
        }
        "embed" => cmd_embed(
            &index,
            embedding_url,
            embedding_model,
            embedding_api_key,
            allow_private_embedding,
            batch_size,
        )?,
        other => return Err(format!("unknown command: {other}")),
    }
    Ok(())
}

fn print_json(value: &impl serde::Serialize) -> Result<(), String> {
    let text = serde_json::to_string_pretty(value).map_err(|error| error.to_string())?;
    println!("{text}");
    Ok(())
}

fn indexed_documents(index_dir: &Path) -> Result<Vec<(String, String)>, String> {
    let index = tantivy::Index::open_in_dir(index_dir)
        .map_err(|error| format!("open index at {index_dir:?}: {error}"))?;
    let reader = index
        .reader_builder()
        .reload_policy(ReloadPolicy::Manual)
        .try_into()
        .map_err(|error| format!("reader: {error}"))?;
    let searcher = reader.searcher();
    let schema = index.schema();
    let field = |name: &str| {
        schema
            .get_field(name)
            .map_err(|_| format!("the index has no `{name}` field"))
    };
    let url_field = field("url")?;
    let title_field = field("title")?;
    let snippet_field = schema.get_field("snippet").ok();
    let body_field = schema.get_field("body").ok();
    let addresses = searcher
        .search(&AllQuery, &DocSetCollector)
        .map_err(|error| format!("list documents: {error}"))?;
    let mut documents = Vec::with_capacity(addresses.len());
    for address in addresses {
        let document: TantivyDocument = searcher
            .doc(address)
            .map_err(|error| format!("doc: {error}"))?;
        let text = |field| {
            document
                .get_first(field)
                .and_then(|value| tantivy::schema::Value::as_str(&value))
                .unwrap_or_default()
        };
        let url = text(url_field);
        if url.is_empty() {
            continue;
        }
        let title = text(title_field);
        let snippet = snippet_field
            .map(text)
            .filter(|snippet| !snippet.trim().is_empty())
            .or_else(|| body_field.map(text))
            .unwrap_or_default();
        let input: String = [title, "\n", snippet]
            .into_iter()
            .flat_map(str::chars)
            .take(8_000)
            .collect();
        if input.trim().is_empty() {
            return Err("an indexed document has no text to embed".into());
        }
        documents.push((url.to_string(), input));
    }
    documents.sort_by(|(left, _), (right, _)| left.cmp(right));
    Ok(documents)
}

const MAX_EMBEDDING_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

#[derive(serde::Deserialize)]
struct EmbeddingResponse {
    data: Vec<EmbeddingItem>,
}

#[derive(serde::Deserialize)]
struct EmbeddingItem {
    index: usize,
    embedding: Vec<f32>,
}

fn post_embeddings(
    client: &reqwest::blocking::Client,
    endpoint: &url::Url,
    model: &str,
    api_key: Option<&str>,
    input: &[String],
) -> Result<Vec<Vec<f32>>, String> {
    let payload = serde_json::json!({ "model": model, "input": input });
    let mut request = client.post(endpoint.clone()).json(&payload);
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let response = request.send().map_err(|_| "embeddings request failed")?;
    let status = response.status();
    if !status.is_success() {
        return Err(format!(
            "the embeddings endpoint answered HTTP {}",
            status.as_u16()
        ));
    }
    let mut body = Vec::new();
    response
        .take(MAX_EMBEDDING_RESPONSE_BYTES as u64 + 1)
        .read_to_end(&mut body)
        .map_err(|_| "read embeddings response failed")?;
    if body.len() > MAX_EMBEDDING_RESPONSE_BYTES {
        return Err("embeddings response exceeds 16 MiB".into());
    }
    let response: EmbeddingResponse =
        serde_json::from_slice(&body).map_err(|_| "invalid embeddings response JSON")?;
    if response.data.len() != input.len() {
        return Err("the embeddings endpoint returned the wrong number of vectors".into());
    }
    let dimension = response.data.first().map_or(0, |item| item.embedding.len());
    let mut embeddings = vec![Vec::new(); input.len()];
    for item in response.data {
        let slot = embeddings
            .get_mut(item.index)
            .filter(|slot| slot.is_empty())
            .ok_or("the embeddings response has a duplicate or out-of-range index")?;
        if dimension == 0 || item.embedding.len() != dimension {
            return Err("the embeddings response has inconsistent or empty dimensions".into());
        }
        if item.embedding.iter().any(|value| !value.is_finite()) {
            return Err("the embeddings response has a non-finite component".into());
        }
        *slot = item.embedding;
    }
    Ok(embeddings)
}

/// Build `<index>/vectors.bin` from an OpenAI-compatible embeddings endpoint.
fn cmd_embed(
    index_dir: &Path,
    embedding_url: Option<String>,
    embedding_model: Option<String>,
    embedding_api_key: Option<String>,
    allow_private: bool,
    batch_size: usize,
) -> Result<(), String> {
    let Some(embedding_url) = embedding_url else {
        return Err("--embed needs --embedding-url <URL>; nothing was embedded".to_string());
    };
    let Some(model) = embedding_model.filter(|model| !model.trim().is_empty()) else {
        return Err("--embed needs --embedding-model <MODEL>".to_string());
    };
    let endpoint =
        url::Url::parse(&embedding_url).map_err(|_| "--embedding-url is not a valid URL")?;
    if !matches!(endpoint.scheme(), "http" | "https") {
        return Err("--embedding-url must be HTTP(S)".into());
    }
    if !endpoint.username().is_empty() || endpoint.password().is_some() {
        return Err("--embedding-url must not contain credentials".into());
    }
    if !allow_private && !rustxng::fetch::is_fetchable(&endpoint) {
        return Err(
            "--embedding-url must be a public HTTP(S) endpoint; pass --allow-private-embedding-url only for an operator-run local service".into()
        );
    }
    let api_key = embedding_api_key.or_else(|| std::env::var("RUSTXNG_EMBEDDING_API_KEY").ok());
    let documents = indexed_documents(index_dir)?;
    let client = if allow_private {
        reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|_| "could not build embeddings client")?
    } else {
        rustxng::fetch::public_blocking_client("rustxng-index")?
    };
    let mut entries: Vec<(String, Vec<f32>)> = Vec::with_capacity(documents.len());
    for chunk in documents.chunks(batch_size) {
        let input: Vec<String> = chunk.iter().map(|(_, text)| text.clone()).collect();
        let vectors = post_embeddings(&client, &endpoint, &model, api_key.as_deref(), &input)?;
        if entries
            .first()
            .is_some_and(|(_, vector)| vector.len() != vectors[0].len())
        {
            return Err("the embeddings endpoint changed dimensions between batches".into());
        }
        for ((url, _), vector) in chunk.iter().zip(vectors) {
            entries.push((url.clone(), vector));
        }
    }
    VectorStore::save_atomic(index_dir, &entries)?;
    print_json(&serde_json::json!({
        "ok": true,
        "documents": entries.len(),
        "dimension": entries.first().map_or(0, |(_, vector)| vector.len()),
        "file": VECTORS_FILE,
    }))?;
    Ok(())
}

/// Long form flags, kept tiny so the binary has no extra dependencies.
#[derive(Clone)]
struct Options {
    seeds: Option<PathBuf>,
    /// TOML plan of sites and intervals, instead of one seed list.
    plan: Option<PathBuf>,
    site: Option<String>,
    /// With a plan: crawl only the sites whose interval has elapsed.
    due: bool,
    index: PathBuf,
    max_pages: usize,
    max_depth: usize,
    /// Pause between two requests to one host (a host's `Crawl-delay` wins when
    /// it is longer).
    delay_ms: u64,
    workers: usize,
    use_sitemaps: bool,
    /// Stay under the directory of the seed URLs (per host).
    within_seed_path: bool,
    /// Do not download pages the index already holds.
    skip_indexed: bool,
    /// Most pages taken from one host, so no single site fills the index.
    max_per_host: usize,
    max_sitemaps: usize,
    max_queue: usize,
    /// Mail address or URL where the crawled sites can reach us.
    contact: String,
    limit: usize,
    query: Vec<String>,
    /// Delete documents in scope that this run never visited. Never the
    /// default: a partial crawl makes absence look like a deletion.
    prune_missing: bool,
    /// Report what `--prune-missing` would delete without touching the index.
    dry_run: bool,
    /// URL prefixes the deletion pass covers instead of the seed scope.
    scope: Vec<String>,
    /// RFC 3339 instant: only documents indexed before it are refetched.
    since: Option<String>,
    /// Resume the pending URLs of the index's last crawl checkpoint.
    resume: bool,
    /// Pages between frontier/metadata checkpoints.
    checkpoint_interval: usize,
    /// In-flight requests allowed per host.
    max_concurrent_per_host: usize,
    /// Requeues per transiently failed URL before it is dropped.
    max_retries: u32,
    /// Discover sitemaps beyond robots.txt and seed them with their hints.
    auto_sitemaps: bool,
    /// Stop the crawl when the index directory grows past this many bytes.
    max_index_bytes: Option<u64>,
    /// Evict the least-changed pages instead of stopping at the budget.
    evict_on_budget: bool,
}

impl Options {
    fn defaults() -> Self {
        Self {
            seeds: None,
            plan: None,
            site: None,
            due: false,
            index: PathBuf::from("index-data"),
            max_pages: 500,
            max_depth: 2,
            delay_ms: 1000,
            workers: 4,
            use_sitemaps: false,
            within_seed_path: false,
            skip_indexed: false,
            max_per_host: 2000,
            max_sitemaps: 64,
            max_queue: 10_000,
            contact: String::new(),
            limit: 10,
            query: Vec::new(),
            prune_missing: false,
            dry_run: false,
            scope: Vec::new(),
            since: None,
            resume: false,
            checkpoint_interval: 50,
            max_concurrent_per_host: 1,
            max_retries: 3,
            auto_sitemaps: false,
            max_index_bytes: None,
            evict_on_budget: false,
        }
    }

    fn parse_for(command: &str, args: &[String]) -> Result<Self, String> {
        let mut options = Self::defaults();
        let mut args = args.iter();
        while let Some(arg) = args.next().map(String::as_str) {
            let mut next = || option_value(&mut args, arg);
            match (command, arg) {
                (_, "--index") | ("crawl", "--out") => {
                    let value = next()?;
                    if value.is_empty() {
                        return Err(format!("{arg} requires a directory"));
                    }
                    options.index = PathBuf::from(value);
                }
                ("search", "--limit") => options.limit = number(next()?, arg, true)?,
                ("search", "--") => {
                    options.query.extend(args.cloned());
                    break;
                }
                ("search", word) if !word.starts_with('-') => options.query.push(word.to_string()),
                ("crawl", "--seeds") => options.seeds = Some(PathBuf::from(next()?)),
                ("crawl", "--plan") => options.plan = Some(PathBuf::from(next()?)),
                ("crawl", "--due") => options.due = true,
                ("crawl", "--max-pages") => options.max_pages = number(next()?, arg, false)?,
                ("crawl", "--max-depth") => options.max_depth = number(next()?, arg, true)?,
                ("crawl", "--delay-ms") => options.delay_ms = number(next()?, arg, true)?,
                ("crawl", "--max-per-host") => options.max_per_host = number(next()?, arg, false)?,
                ("crawl", "--max-sitemaps") => options.max_sitemaps = number(next()?, arg, true)?,
                ("crawl", "--max-queue") => options.max_queue = number(next()?, arg, false)?,
                ("crawl", "--contact") => options.contact = next()?.to_string(),
                ("crawl", "--sitemaps") => options.use_sitemaps = true,
                ("crawl", "--within-seed-path") => options.within_seed_path = true,
                ("crawl", "--skip-indexed") => options.skip_indexed = true,
                ("crawl", "--prune-missing") => options.prune_missing = true,
                ("crawl", "--dry-run") => options.dry_run = true,
                ("crawl", "--scope") => options.scope.push(next()?.to_string()),
                ("crawl", "--since") => options.since = Some(next()?.to_string()),
                ("crawl", "--resume") => options.resume = true,
                ("crawl", "--checkpoint-interval") => {
                    options.checkpoint_interval = number(next()?, arg, false)?;
                }
                ("crawl", "--max-concurrent-per-host") => {
                    options.max_concurrent_per_host = number(next()?, arg, false)?;
                }
                ("crawl", "--max-retries") => options.max_retries = number(next()?, arg, true)?,
                ("crawl", "--auto-sitemaps") => options.auto_sitemaps = true,
                ("crawl", "--max-index-bytes") => {
                    options.max_index_bytes = Some(number(next()?, arg, true)?);
                }
                ("crawl", "--evict-on-budget") => options.evict_on_budget = true,
                ("crawl", "--workers") => {
                    options.workers = number::<usize>(next()?, arg, false)?.min(32);
                }
                _ => return Err(format!("unexpected argument for {command}: {arg}")),
            }
        }
        if command == "crawl" {
            validate_crawl(&options)?;
        }
        Ok(options)
    }
}

fn search(options: &Options) -> Result<(), String> {
    let index = LocalIndex::open(&options.index)?;
    let query = options.query.join(" ");
    if query.is_empty() {
        return Err("no query given".to_string());
    }
    let started = Instant::now();
    let hits = index.search(&query, options.limit)?;
    let elapsed = started.elapsed();
    println!(
        "{} hits in {:.1} ms (index has {} documents)",
        hits.len(),
        elapsed.as_secs_f64() * 1000.0,
        index.document_count()
    );
    for (rank, hit) in hits.iter().enumerate() {
        println!("{:>3}. {:.3}  {}", rank + 1, hit.score, hit.url);
        if !hit.title.is_empty() {
            println!("      {}", hit.title);
        }
    }
    Ok(())
}

fn stats(options: &Options) -> Result<(), String> {
    let index = LocalIndex::open(&options.index)?;
    println!("documents: {}", index.document_count());
    Ok(())
}

/// Print the stored crawl schedule without crawling anything.
fn report_schedule(options: &Options) -> Result<(), String> {
    let schedule = Schedule::load(&options.index)?;
    if schedule.sites().next().is_none() {
        println!(
            "schedule: empty ({} has no crawl schedule)",
            options.index.display()
        );
        return Ok(());
    }
    for line in schedule_lines(&schedule, schedule::unix_now()) {
        println!("{line}");
    }
    Ok(())
}

/// One line per site: interval, last attempt, last success, consecutive
/// failures and the next due time.
fn schedule_lines(schedule: &Schedule, now: u64) -> Vec<String> {
    schedule
        .sites()
        .map(|(name, state)| {
            let last_attempt = state
                .last_attempt
                .map(format_time)
                .unwrap_or_else(|| "never".to_string());
            let last_success = state
                .last_success
                .map(format_time)
                .unwrap_or_else(|| "never".to_string());
            let due = if state.next_due <= now {
                "due now"
            } else {
                "waiting"
            };
            format!(
                "{name}: interval {}s, last attempt {last_attempt}, last success {last_success}, failures {}, next {} ({due})",
                state.interval_seconds,
                state.consecutive_failures,
                format_time(state.next_due)
            )
        })
        .collect()
}

/// The title of a page, falling back to the first heading.
fn page_title(html: &Html) -> String {
    for selector in ["title", "h1"] {
        if let Ok(parsed) = Selector::parse(selector) {
            if let Some(element) = html.select(&parsed).next() {
                let text = element.text().collect::<Vec<_>>().join(" ");
                let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
                if !text.is_empty() {
                    return text;
                }
            }
        }
    }
    String::new()
}

/// Absolute, normalised http(s) links of the page that may be followed.
fn links(html: &Html, base: &url::Url) -> Vec<String> {
    let Ok(selector) = Selector::parse("a[href]") else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for element in html.select(&selector) {
        if crawl::rel_forbids_following(element.value().attr("rel").unwrap_or("")) {
            continue;
        }
        let Some(href) = element.value().attr("href") else {
            continue;
        };
        let Ok(resolved) = base.join(href) else {
            continue;
        };
        let path = resolved.path().to_lowercase();
        if SKIP_EXTENSIONS
            .iter()
            .any(|extension| path.ends_with(extension))
        {
            continue;
        }
        if let Some(clean) = crawl::normalize_url(resolved.as_str()) {
            found.push(clean);
        }
    }
    found
}

/// `host` or `host:port`: the unit robots.txt and politeness apply to.
fn authority(url: &url::Url) -> Option<String> {
    let host = url.host_str()?;
    Some(match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    })
}

/// `www.example.com` and `example.com` count as the same site.
fn bare_host(host: &str) -> &str {
    host.strip_prefix("www.").unwrap_or(host)
}

fn build_client(contact: &str) -> Result<reqwest::blocking::Client, String> {
    rustxng::fetch::public_blocking_client(&crawl::user_agent(contact))
}

fn same_site(source: &url::Url, target: &url::Url) -> bool {
    source.host_str().map(bare_host) == target.host_str().map(bare_host)
        && source.port() == target.port()
        && (source.scheme() == target.scheme()
            || (source.scheme() == "http" && target.scheme() == "https"))
}

/// Read at most `limit` bytes of a response body.
fn read_capped(response: reqwest::blocking::Response, limit: usize) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    response
        .take(limit as u64 + 1)
        .read_to_end(&mut body)
        .ok()?;
    (body.len() <= limit).then_some(body)
}

struct Fetched {
    url: String,
    aliases: Vec<String>,
    title: String,
    body: String,
    lang: String,
    check: PageCheck,
    links: Vec<String>,
}

struct PageCheck {
    hash: u64,
    etag: Option<String>,
    last_modified: Option<String>,
    not_modified: bool,
}

enum Fetch {
    Page(Fetched),
    Unchanged(PageCheck),
    Links(Vec<String>),
    Remove {
        urls: Vec<String>,
        links: Vec<String>,
    },
    Backoff,
    Transient,
    Skipped,
    Interrupted,
}

struct IndexUpdate {
    url: String,
    fetch: Fetch,
}

struct Completion {
    url: String,
    removals: Vec<String>,
    check: Option<(String, PageCheck)>,
}

struct InFlight<'a>(&'a AtomicUsize);

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Resource {
    Robots,
    Sitemap,
    Page,
}

#[derive(Debug)]
enum FetchError {
    RobotsBlocked,
    Backoff,
    Failed,
    Interrupted,
}

/// Counters printed at the end of a crawl.
#[derive(Default)]
struct Counters {
    robots_blocked: AtomicUsize,
    noindex: AtomicUsize,
    duplicates: AtomicUsize,
    failed: AtomicUsize,
    backoffs: AtomicUsize,
    host_capped: AtomicUsize,
    queue_capped: AtomicUsize,
    /// Pages whose change status was determined this run.
    checked: AtomicUsize,
    /// Pages that were new or changed this run.
    changed: AtomicUsize,
}

/// The `host[:port]` a URL belongs to.
fn host_key(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|parsed| authority(&parsed))
        .unwrap_or_default()
}

/// Schedule one URL in the frontier.
///
/// The priority frontier orders hosts round-robin and entries by priority, so
/// seeds, sitemap URLs and links keep their classes. A small sequence penalty
/// keeps equal priorities in discovery (FIFO) order; it is capped well below
/// the gaps between the source classes so it can never reorder them.
fn push_entry(
    crawl: &Crawl,
    url: &str,
    depth: usize,
    source: CrawlSource,
    sitemap_priority: Option<f32>,
    now: u64,
) -> bool {
    let Ok(mut queue) = crawl.queue.lock() else {
        return false;
    };
    let mut scheduled = crawl
        .scheduled
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if scheduled.contains(url) || queue.is_visited(url) {
        return false;
    }
    if queue.len() >= crawl.max_queue {
        crawl.counters.queue_capped.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    let overdue = crawl
        .meta
        .lock()
        .map(|meta| meta.overdue_ratio(url, now))
        .unwrap_or(0.0);
    let mut entry = match FrontierEntry::new(url, depth, source, sitemap_priority, overdue) {
        Some(entry) => entry,
        None => return false,
    };
    let sequence = crawl.seq.fetch_add(1, Ordering::Relaxed).min(3_000);
    entry.priority = entry.priority.saturating_sub(sequence as u32);
    if queue.push(entry.clone(), now) {
        scheduled.insert(entry.url);
        true
    } else {
        false
    }
}

fn retry_entry(crawl: &Crawl, entry: FrontierEntry, backed_off: bool) {
    if crawl.stopped.load(Ordering::Acquire) || interrupt_requested() {
        return;
    }
    if !backed_off && entry.retries < crawl.max_retries {
        let delay = crawl
            .retry_base_delay_secs
            .saturating_mul(1u64 << entry.retries.min(20));
        crawl.back_off(&entry.host, Duration::from_secs(delay));
    }
    let mut queue = crawl.queue.lock().unwrap_or_else(|p| p.into_inner());
    if !queue.requeue_retry(
        entry,
        schedule::unix_now(),
        crawl.max_retries,
        crawl.retry_base_delay_secs,
    ) {
        crawl.counters.failed.fetch_add(1, Ordering::Relaxed);
    }
}

fn save_checkpoints(crawl: &Crawl, index_dir: &Path, retire: bool) -> Result<(), String> {
    if crawl.dry_run {
        return Ok(());
    }
    crawl
        .meta
        .lock()
        .map_err(|_| "url metadata poisoned")?
        .save(index_dir)
        .map_err(|error| format!("save url metadata: {error}"))?;
    if let Some(path) = &crawl.checkpoint_path {
        let queue = crawl.queue.lock().map_err(|_| "crawl frontier poisoned")?;
        if retire && queue.is_empty() && !interrupt_requested() {
            match std::fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(format!("retire crawl checkpoint: {error}")),
            }
        } else {
            queue
                .save_checkpoint(path)
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

/// Shared crawl state. Workers pull URLs, the main thread writes documents.
struct Crawl {
    /// Pending, delayed and in-flight URLs; checkpointed for `--resume`.
    queue: Mutex<PriorityFrontier>,
    /// URLs already handed out or done, so nothing is scheduled twice.
    scheduled: Mutex<HashSet<String>>,
    /// Discovery-order tie-break for equal priorities.
    seq: AtomicU64,
    /// Per-host in-flight permits and backoff.
    politeness: HostPoliteness,
    /// Validators and change history per URL, for conditional GETs.
    meta: Mutex<UrlMetaStore>,
    /// Adaptive recrawl intervals derived from observed change rates.
    policy: AdaptivePolicy,
    /// Storage quota checked against the index directory during the crawl.
    budget: StorageBudget,
    /// `changefreq` hints of sitemap URLs, for the first check of a URL.
    sitemap_hints: Mutex<HashMap<String, ChangeFreq>>,
    robots: Mutex<HashMap<String, Arc<OnceLock<Arc<Robots>>>>>,
    /// Earliest time the next request to a host may start.
    next_slot: Mutex<HashMap<String, Instant>>,
    wake: Condvar,
    stopped: AtomicBool,
    /// Pages claimed per host, against `max_per_host`.
    per_host: Mutex<HashMap<String, HashSet<String>>>,
    in_flight: AtomicUsize,
    submitted: AtomicUsize,
    counters: Counters,
    /// With `--within-seed-path`: the path prefixes each host may be crawled
    /// under (the directories of its seeds). `None` crawls whole hosts.
    scope: Option<HashMap<String, Vec<String>>>,
    /// URLs taken from sitemaps: the only ones `--skip-indexed` may skip,
    /// because their links are not needed to discover the rest of the site.
    from_sitemap: Mutex<HashSet<String>>,
    /// Every URL this run claimed. A deletion pass compares this with the
    /// index: a document it never saw was not visited, not necessarily gone.
    seen: Mutex<HashSet<String>>,
    max_queue: usize,
    checkpoint_interval: usize,
    checkpoint_path: Option<PathBuf>,
    max_retries: u32,
    retry_base_delay_secs: u64,
    evict_on_budget: bool,
    /// A dry run reports but never writes: no metadata, no checkpoints.
    dry_run: bool,
    /// Read handle on the index, to tell "unchanged" from "never stored".
    index_handle: Option<Arc<LocalIndex>>,
    prune_missing: bool,
}

impl Crawl {
    fn new() -> Self {
        Self {
            queue: Mutex::new(PriorityFrontier::new(10_000)),
            scheduled: Mutex::new(HashSet::new()),
            seq: AtomicU64::new(0),
            politeness: HostPoliteness::new(1, 0),
            meta: Mutex::new(UrlMetaStore::default()),
            policy: AdaptivePolicy::default(),
            budget: StorageBudget {
                max_bytes: None,
                warn_ratio: 0.9,
            },
            sitemap_hints: Mutex::new(HashMap::new()),
            robots: Mutex::new(HashMap::new()),
            next_slot: Mutex::new(HashMap::new()),
            wake: Condvar::new(),
            stopped: AtomicBool::new(false),
            per_host: Mutex::new(HashMap::new()),
            in_flight: AtomicUsize::new(0),
            submitted: AtomicUsize::new(0),
            counters: Counters::default(),
            scope: None,
            from_sitemap: Mutex::new(HashSet::new()),
            seen: Mutex::new(HashSet::new()),
            max_queue: 10_000,
            checkpoint_interval: 50,
            checkpoint_path: None,
            max_retries: 3,
            retry_base_delay_secs: 1,
            evict_on_budget: false,
            dry_run: false,
            index_handle: None,
            prune_missing: false,
        }
    }

    /// Apply the command line options that shape this crawl.
    fn configure(&mut self, options: &Options, seeds: &[String]) -> Result<(), String> {
        self.max_queue = options.max_queue;
        *self.queue.lock().unwrap_or_else(|p| p.into_inner()) =
            PriorityFrontier::new(options.max_queue);
        self.checkpoint_interval = options.checkpoint_interval;
        let file = if let Some(site) = &options.site {
            let scope = serde_json::to_vec(&(site, seeds, options.within_seed_path))
                .map_err(|error| format!("encode checkpoint scope: {error}"))?;
            format!(
                "crawl-frontier-{}.json",
                crawl::body_digest(&scope).replace(':', "-")
            )
        } else {
            FRONTIER_CHECKPOINT_FILE.to_string()
        };
        self.checkpoint_path = Some(options.index.join(file));
        self.politeness = HostPoliteness::new(options.max_concurrent_per_host, 0);
        self.max_retries = options.max_retries;
        self.retry_base_delay_secs = (options.delay_ms / 1000).clamp(1, 60);
        self.evict_on_budget = options.evict_on_budget;
        self.dry_run = options.dry_run;
        self.prune_missing = options.prune_missing;
        self.budget = StorageBudget {
            max_bytes: options.max_index_bytes,
            warn_ratio: 0.9,
        };
        *self.meta.lock().unwrap_or_else(|p| p.into_inner()) =
            UrlMetaStore::load(&options.index)
                .map_err(|error| format!("load url metadata: {error}"))?;
        Ok(())
    }

    /// Adopt the checkpoint of an interrupted crawl, if there is one.
    fn resume_checkpoint(&self) -> Result<bool, String> {
        let path = self.checkpoint_path.as_ref().ok_or("no checkpoint path")?;
        match PriorityFrontier::load_checkpoint(path) {
            Ok(frontier) => {
                *self.queue.lock().unwrap_or_else(|p| p.into_inner()) = frontier;
                Ok(true)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(format!("resume: {error}")),
        }
    }

    /// Remember that this run visited `url`.
    fn mark_seen(&self, url: &str) {
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(url.to_string());
    }

    /// Whether `url` lies under one of its host's seed directories.
    fn in_scope(&self, url: &str) -> bool {
        let Some(scope) = &self.scope else {
            return true;
        };
        let Ok(parsed) = url::Url::parse(url) else {
            return false;
        };
        scope
            .get(bare_host(&host_key(url)))
            .is_some_and(|prefixes| {
                prefixes
                    .iter()
                    .any(|prefix| parsed.path().starts_with(prefix.as_str()))
            })
    }

    fn claim(&self, max_per_host: usize) -> Option<(FrontierEntry, HostPermit<'_>)> {
        let mut queue = self.queue.lock().ok()?;
        loop {
            if self.stopped.load(Ordering::Acquire) || interrupt_requested() {
                return None;
            }
            let now = now_ms();
            let slots = self.next_slot.lock().ok()?;
            let mut permit = None;
            let entry = queue.pop_ready_matching(schedule::unix_now(), |host| {
                if !self.politeness.is_host_available(host, now)
                    || slots.get(host).is_some_and(|slot| *slot > Instant::now())
                {
                    return false;
                }
                permit = self.politeness.try_acquire(host, now);
                permit.is_some()
            })?;
            let permit = permit?;
            drop(slots);
            let mut counts = self.per_host.lock().ok()?;
            let urls = counts.entry(entry.host.clone()).or_default();
            if urls.contains(&entry.url) || urls.len() < max_per_host {
                urls.insert(entry.url.clone());
                self.in_flight.fetch_add(1, Ordering::SeqCst);
                return Some((entry, permit));
            }
            self.counters.host_capped.fetch_add(1, Ordering::Relaxed);
            queue.mark_visited(&entry.url);
        }
    }

    fn workers_idle(&self) -> bool {
        // Submitted entries stay in the frontier until their batch commits.
        let queue = self.queue.lock().unwrap_or_else(|p| p.into_inner());
        self.in_flight.load(Ordering::SeqCst) == 0
            && queue.len() == self.submitted.load(Ordering::SeqCst)
    }

    fn stored_hash_matches(&self, url: &str, hash: u64) -> bool {
        self.index_handle
            .as_ref()
            .is_some_and(|index| index.content_hash(url).ok().flatten() == Some(hash))
    }

    fn matching_meta_hash(&self, url: &str) -> Option<u64> {
        self.meta
            .lock()
            .ok()?
            .get(url)
            .map(|meta| meta.content_hash)
            .filter(|hash| self.stored_hash_matches(url, *hash))
    }

    /// Wait until this host may be asked again, so several workers still keep
    /// one request per delay per host.
    fn wait_for_host(&self, host: &str, delay: Duration) -> bool {
        let mut slots = self.next_slot.lock().unwrap_or_else(|p| p.into_inner());
        loop {
            if self.stopped.load(Ordering::Acquire) || interrupt_requested() {
                return false;
            }
            let now = Instant::now();
            let slot = slots.entry(host.to_string()).or_insert(now);
            if *slot <= now {
                let Some(next) = now.checked_add(delay) else {
                    return false;
                };
                *slot = next;
                return true;
            }
            let pause = slot
                .saturating_duration_since(now)
                .min(Duration::from_millis(100));
            (slots, _) = self
                .wake
                .wait_timeout(slots, pause)
                .unwrap_or_else(|p| p.into_inner());
        }
    }

    fn stop(&self) {
        let _slots = self.next_slot.lock().unwrap_or_else(|p| p.into_inner());
        self.stopped.store(true, Ordering::Release);
        self.wake.notify_all();
    }

    /// Keep every worker away from this host for a while.
    fn back_off(&self, host: &str, pause: Duration) {
        self.politeness
            .back_off(host, now_ms(), Some(pause.as_secs().max(1)));
        if let Ok(mut slots) = self.next_slot.lock() {
            let until = Instant::now() + pause;
            let slot = slots.entry(host.to_string()).or_insert(until);
            if *slot < until {
                *slot = until;
            }
        }
    }

    /// The robots.txt policy of a host, fetched once.
    fn robots_for(
        &self,
        client: &reqwest::blocking::Client,
        url: &url::Url,
        delay: Duration,
    ) -> Arc<Robots> {
        let cell = {
            let mut policies = self.robots.lock().unwrap_or_else(|p| p.into_inner());
            Arc::clone(
                policies
                    .entry(url.origin().ascii_serialization())
                    .or_default(),
            )
        };
        Arc::clone(cell.get_or_init(|| {
            let mut robots_url = url.clone();
            robots_url.set_path("/robots.txt");
            robots_url.set_query(None);
            robots_url.set_fragment(None);
            let policy = match self.request(client, robots_url, delay, Resource::Robots) {
                Ok(response) => {
                    let status = response.status().as_u16();
                    if status >= 500 {
                        self.counters.failed.fetch_add(1, Ordering::Relaxed);
                    }
                    match read_capped(response, ROBOTS_MAX_BYTES) {
                        Some(body) => Robots::from_response(
                            status,
                            &String::from_utf8_lossy(&body),
                            crawl::PRODUCT,
                        ),
                        None => {
                            self.counters.failed.fetch_add(1, Ordering::Relaxed);
                            Robots::deny_all()
                        }
                    }
                }
                Err(_) => {
                    self.counters.failed.fetch_add(1, Ordering::Relaxed);
                    Robots::deny_all()
                }
            };
            Arc::new(policy)
        }))
    }

    fn request(
        &self,
        client: &reqwest::blocking::Client,
        url: url::Url,
        delay: Duration,
        resource: Resource,
    ) -> Result<reqwest::blocking::Response, FetchError> {
        self.request_validated(client, url, delay, resource, None, None)
    }

    /// Like [`request`](Self::request), but sends the stored validators of the
    /// URL so an unchanged page can be answered with 304.
    #[allow(clippy::too_many_arguments)]
    fn request_validated(
        &self,
        client: &reqwest::blocking::Client,
        mut url: url::Url,
        delay: Duration,
        resource: Resource,
        if_none_match: Option<String>,
        if_modified_since: Option<String>,
    ) -> Result<reqwest::blocking::Response, FetchError> {
        let original = url.clone();
        for hop in 0..=MAX_REDIRECTS {
            if !rustxng::fetch::is_fetchable(&url)
                || !same_site(&original, &url)
                || (resource == Resource::Page && !self.in_scope(url.as_str()))
            {
                return Err(FetchError::Failed);
            }
            let host = url.host_str().unwrap_or_default().trim_end_matches('.');
            let spacing = if resource == Resource::Robots {
                delay
            } else {
                let robots = self.robots_for(client, &url, delay);
                let target = &url[url::Position::BeforePath..url::Position::AfterQuery];
                if !robots.allowed(target) {
                    return Err(FetchError::RobotsBlocked);
                }
                if let Some(own) = robots.crawl_delay() {
                    own.max(delay)
                } else {
                    delay
                }
            };
            if !self.wait_for_host(host, spacing) {
                return Err(
                    if interrupt_requested() || self.stopped.load(Ordering::Acquire) {
                        FetchError::Interrupted
                    } else {
                        FetchError::Failed
                    },
                );
            }
            let mut request = client.get(url.clone());
            if resource == Resource::Page && hop == 0 {
                if let Some(etag) = &if_none_match {
                    request = request.header(reqwest::header::IF_NONE_MATCH, etag);
                }
                if let Some(last_modified) = &if_modified_since {
                    request = request.header(reqwest::header::IF_MODIFIED_SINCE, last_modified);
                }
            }
            let response = request.send().map_err(|_| FetchError::Failed)?;
            if matches!(response.status().as_u16(), 429 | 503) {
                let pause = retry_after(&response);
                self.back_off(host, pause);
                if resource == Resource::Sitemap {
                    self.counters.failed.fetch_add(1, Ordering::Relaxed);
                }
                return Err(FetchError::Backoff);
            }
            if resource == Resource::Page && matches!(response.status().as_u16(), 200 | 304) {
                self.politeness.record_success(host, now_ms());
            }
            // 304 counts as 3xx in the http crate but is an answer, not a hop.
            if response.status().as_u16() == 304 || !response.status().is_redirection() {
                return Ok(response);
            }
            if hop == MAX_REDIRECTS {
                return Err(FetchError::Failed);
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or(FetchError::Failed)?;
            let next = url.join(location).map_err(|_| FetchError::Failed)?;
            let next = crawl::normalize_url(next.as_str()).ok_or(FetchError::Failed)?;
            url = url::Url::parse(&next).map_err(|_| FetchError::Failed)?;
        }
        Err(FetchError::Failed)
    }
}

fn sitemap_urls(
    client: &reqwest::blocking::Client,
    state: &Crawl,
    seed: &url::Url,
    options: &Options,
) -> Vec<String> {
    let delay = Duration::from_millis(options.delay_ms);
    let limit = options.max_per_host.min(options.max_pages);
    let mut pending = VecDeque::new();
    let mut scheduled = HashSet::new();
    let mut pages = HashSet::new();
    let mut out = Vec::new();
    let robots = state.robots_for(client, seed, delay);
    for location in robots.sitemaps() {
        let Some(location) = crawl::normalize_url(location) else {
            continue;
        };
        let Ok(url) = url::Url::parse(&location) else {
            continue;
        };
        if scheduled.len() < options.max_sitemaps
            && same_site(seed, &url)
            && rustxng::fetch::is_fetchable(&url)
            && scheduled.insert(location)
        {
            pending.push_back((url, 0));
        }
    }
    while let Some((url, depth)) = pending.pop_front() {
        if out.len() >= limit {
            break;
        }
        let Ok(response) = state.request(client, url, delay, Resource::Sitemap) else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let Some(bytes) = read_capped(response, SITEMAP_MAX_BYTES) else {
            continue;
        };
        let Ok((is_index, urls)) = crawl::sitemap_locations(&bytes, SITEMAP_MAX_LOCATIONS) else {
            continue;
        };
        for entry in urls {
            let location = entry.url;
            let Ok(url) = url::Url::parse(&location) else {
                continue;
            };
            if !same_site(seed, &url) || !rustxng::fetch::is_fetchable(&url) {
                continue;
            }
            if is_index {
                if depth < 2 && scheduled.len() < options.max_sitemaps && scheduled.insert(location)
                {
                    pending.push_back((url, depth + 1));
                }
            } else if state.in_scope(&location) && pages.insert(location.clone()) {
                out.push(location);
                if out.len() >= limit {
                    break;
                }
            }
        }
    }
    out
}

/// Sitemap URLs found by full discovery: robots.txt, `<link rel="sitemap">`
/// of the seed page, and the `/sitemap.xml` fallback, in that order.
fn auto_sitemap_entries(
    client: &reqwest::blocking::Client,
    state: &Crawl,
    seed: &url::Url,
    options: &Options,
) -> Vec<SitemapUrl> {
    let delay = Duration::from_millis(options.delay_ms);
    let limit = options.max_per_host.min(options.max_pages);
    let robots = state.robots_for(client, seed, delay);
    let mut html_links = Vec::new();
    if let Ok(response) = state.request(client, seed.clone(), delay, Resource::Page)
        && response.status().is_success()
        && let Some(bytes) = read_capped(response, MAX_BODY_BYTES)
    {
        let html = Html::parse_document(&String::from_utf8_lossy(&bytes));
        html_links = crawl::html_sitemap_links(&html, seed);
    }
    let candidates = crawl::candidate_sitemap_urls(seed, robots.sitemaps(), &html_links);
    let mut pending: VecDeque<(String, usize)> = VecDeque::new();
    let mut scheduled = HashSet::new();
    let mut out: Vec<SitemapUrl> = Vec::new();
    let mut pages: HashMap<String, usize> = HashMap::new();
    for location in candidates {
        let Ok(url) = url::Url::parse(&location) else {
            continue;
        };
        if scheduled.len() < options.max_sitemaps
            && same_site(seed, &url)
            && rustxng::fetch::is_fetchable(&url)
            && scheduled.insert(location.clone())
        {
            pending.push_back((location, 0));
        }
    }
    while let Some((location, depth)) = pending.pop_front() {
        if out.len() >= limit {
            break;
        }
        let Ok(url) = url::Url::parse(&location) else {
            continue;
        };
        let Ok(response) = state.request(client, url, delay, Resource::Sitemap) else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let Some(bytes) = read_capped(response, SITEMAP_MAX_BYTES) else {
            continue;
        };
        let Ok((is_index, entries)) = crawl::sitemap_locations(&bytes, SITEMAP_MAX_LOCATIONS)
        else {
            continue;
        };
        for entry in entries {
            let Ok(url) = url::Url::parse(&entry.url) else {
                continue;
            };
            if !same_site(seed, &url) || !rustxng::fetch::is_fetchable(&url) {
                continue;
            }
            if is_index {
                if depth < 2
                    && scheduled.len() < options.max_sitemaps
                    && scheduled.insert(entry.url.clone())
                {
                    pending.push_back((entry.url, depth + 1));
                }
            } else if state.in_scope(&entry.url) {
                if let Some(&position) = pages.get(&entry.url) {
                    let previous = &mut out[position];
                    previous.priority = match (previous.priority, entry.priority) {
                        (Some(left), Some(right)) => Some(left.max(right)),
                        (left, right) => left.or(right),
                    };
                    previous.changefreq = previous.changefreq.or(entry.changefreq);
                } else {
                    pages.insert(entry.url.clone(), out.len());
                    out.push(entry);
                    if out.len() >= limit {
                        break;
                    }
                }
            }
        }
    }
    out
}

/// The directory of a seed URL's path: `/3/` for `/3/`, `/doc/` for
/// `/doc/index.html`, `/` for `/docs.html`.
fn seed_directory(url: &str) -> String {
    let path = url::Url::parse(url)
        .map(|parsed| parsed.path().to_string())
        .unwrap_or_else(|_| "/".to_string());
    match path.rfind('/') {
        Some(end) => path[..=end].to_string(),
        None => "/".to_string(),
    }
}

/// What one crawl pass did. The scheduler uses it to decide whether the site
/// itself failed, which is what advances the backoff.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct CrawlSummary {
    /// Pages this pass wrote to the index.
    indexed: usize,
    /// URLs this pass claimed, however the fetch ended.
    visited: usize,
    /// Requests that failed outright.
    failed: usize,
    /// Hosts that asked us to slow down.
    backoffs: usize,
    /// Pages whose change status was determined.
    checked: usize,
    /// Pages that were new or changed.
    changed: usize,
    interrupted: bool,
    budget_exhausted: bool,
}

impl CrawlSummary {
    /// Whether the site could not be crawled at all.
    ///
    /// A single failed page is normal and stays a page counter. Only a pass
    /// that wrote nothing while recording failures or back-offs means the site
    /// itself is in trouble, and only that advances the backoff.
    fn is_site_failure(self) -> bool {
        self.visited > 0
            && self.indexed == 0
            && self.checked == 0
            && (self.failed > 0 || self.backoffs > 0)
    }
}

fn crawl(options: &Options) -> Result<(), String> {
    install_interrupt_hook()?;
    let client = build_client(&options.contact)?;
    if options.plan.is_some() {
        crawl_plan(options, client)
    } else {
        crawl_with_client(options, client).map(|_| ())
    }
}

fn crawl_with_client(
    options: &Options,
    client: reqwest::blocking::Client,
) -> Result<CrawlSummary, String> {
    if options.due {
        return Err("--due needs --plan".to_string());
    }
    // Check the flags before the seed file, as this path always did: a broken
    // command line must not depend on whether the file exists.
    validate_crawl(options)?;
    since_cutoff(options)?;
    let seeds_path = options.seeds.as_ref().ok_or("crawl needs --seeds <file>")?;
    let seeds = read_seeds(seeds_path)?;
    crawl_seeds(options, client, &seeds)
}

/// Seeds of one crawl: blank lines and comments are skipped, URLs are
/// normalised, and a seed that is not a public HTTP(S) URL is refused before
/// anything is requested.
fn read_seeds(path: &Path) -> Result<Vec<String>, String> {
    let text = std::fs::read_to_string(path).map_err(|error| format!("read {path:?}: {error}"))?;
    let mut seeds = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(url) = crawl::normalize_url(line) {
            let parsed = url::Url::parse(&url).map_err(|error| error.to_string())?;
            if !rustxng::fetch::is_fetchable(&parsed) {
                return Err(format!("seed is not a public HTTP(S) URL: {url}"));
            }
            seeds.push(url);
        }
    }
    if seeds.is_empty() {
        return Err("no seeds".to_string());
    }
    Ok(seeds)
}

/// Flags that shape every pass, checked before the first request.
fn validate_crawl(options: &Options) -> Result<(), String> {
    if options.plan.is_some() && options.seeds.is_some() {
        return Err("--plan lists the seeds; do not pass --seeds as well".into());
    }
    if options.max_pages == 0 {
        return Err("--max-pages must be positive".into());
    }
    if options.dry_run && !options.prune_missing {
        return Err("--dry-run needs --prune-missing".into());
    }
    if !options.scope.is_empty() && !options.prune_missing {
        return Err("--scope only applies with --prune-missing".into());
    }
    if options.resume && options.prune_missing {
        return Err("--resume cannot be combined with --prune-missing".into());
    }
    if options.prune_missing && options.skip_indexed {
        return Err(
            "--prune-missing cannot be combined with --skip-indexed: skipped pages look missing"
                .into(),
        );
    }
    if options.prune_missing && options.since.is_some() {
        return Err(
            "--prune-missing cannot be combined with --since: documents that were not refetched look missing"
                .into(),
        );
    }
    for prefix in &options.scope {
        let parsed = url::Url::parse(prefix)
            .map_err(|error| format!("--scope is not a URL ({prefix}): {error}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(format!("--scope must be an HTTP(S) URL: {prefix}"));
        }
    }
    if options.evict_on_budget && options.max_index_bytes.is_none() {
        return Err("--evict-on-budget needs --max-index-bytes".into());
    }
    Ok(())
}

/// The freshness cutoff from --since, in seconds since the Unix epoch.
fn since_cutoff(options: &Options) -> Result<Option<i64>, String> {
    let Some(text) = options.since.as_deref() else {
        return Ok(None);
    };
    if !options.use_sitemaps && !options.auto_sitemaps {
        return Err(
            "--since needs --sitemaps or --auto-sitemaps: only sitemap URLs are skipped, so link discovery keeps working"
                .into(),
        );
    }
    let parsed = chrono::DateTime::parse_from_rfc3339(text)
        .map_err(|error| format!("--since is not an RFC 3339 instant ({text}): {error}"))?;
    Ok(Some(parsed.timestamp()))
}

/// Crawl one site's seeds. Every pass, whether it comes from --seeds or from
/// one site of a plan, goes through here, so the flags keep one meaning.
fn crawl_seeds(
    options: &Options,
    client: reqwest::blocking::Client,
    seed_urls: &[String],
) -> Result<CrawlSummary, String> {
    validate_crawl(options)?;
    let since = since_cutoff(options)?;
    if seed_urls.is_empty() {
        return Err("no seeds".to_string());
    }
    let delay = Duration::from_millis(options.delay_ms);
    let index = if options.dry_run {
        match options.index.join("meta.json").try_exists() {
            Ok(true) => Some(Arc::new(LocalIndex::open(&options.index)?)),
            Ok(false) => None,
            Err(error) => return Err(format!("inspect index: {error}")),
        }
    } else {
        Some(Arc::new(LocalIndex::open_for_write(&options.index)?))
    };
    let mut state = Crawl::new();
    state.configure(options, seed_urls)?;
    state.index_handle = index.clone();
    if options.resume && state.resume_checkpoint()? {
        println!(
            "resumed {} pending url(s) from {}",
            state.queue.lock().map(|q| q.len()).unwrap_or(0),
            state.checkpoint_path.as_ref().unwrap().display()
        );
    }
    if options.within_seed_path {
        let mut scope: HashMap<String, Vec<String>> = HashMap::new();
        for url in seed_urls {
            scope
                .entry(bare_host(&host_key(url)).to_string())
                .or_default()
                .push(seed_directory(url));
        }
        state.scope = Some(scope);
    }
    let state = Arc::new(state);
    let now = schedule::unix_now();
    for seed in seed_urls {
        push_entry(&state, seed, 0, CrawlSource::Seed, None, now);
    }

    if options.use_sitemaps && !options.auto_sitemaps {
        let mut expanded = Vec::new();
        let mut asked = HashSet::new();
        for url in seed_urls {
            let Ok(parsed) = url::Url::parse(url) else {
                continue;
            };
            if !asked.insert(parsed.origin()) {
                continue;
            }
            let mut from_host = sitemap_urls(&client, &state, &parsed, options);
            from_host.truncate(options.max_pages.saturating_sub(expanded.len()));
            println!("sitemaps of {}: {} urls", host_key(url), from_host.len());
            expanded.extend(from_host);
            if expanded.len() >= options.max_pages {
                break;
            }
        }
        if let Ok(mut listed) = state.from_sitemap.lock() {
            listed.extend(expanded.iter().cloned());
        }
        for url in &expanded {
            push_entry(&state, url, 0, CrawlSource::Sitemap, None, now);
        }
    }
    if options.auto_sitemaps {
        let mut expanded: Vec<SitemapUrl> = Vec::new();
        let mut asked = HashSet::new();
        for url in seed_urls {
            let Ok(parsed) = url::Url::parse(url) else {
                continue;
            };
            if !asked.insert(parsed.origin()) {
                continue;
            }
            let mut from_host = auto_sitemap_entries(&client, &state, &parsed, options);
            from_host.truncate(options.max_pages.saturating_sub(expanded.len()));
            println!("sitemaps of {}: {} urls", host_key(url), from_host.len());
            expanded.extend(from_host);
            if expanded.len() >= options.max_pages {
                break;
            }
        }
        let mut listed = state
            .from_sitemap
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut hints = state
            .sitemap_hints
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for entry in &expanded {
            listed.insert(entry.url.clone());
            if let Some(changefreq) = entry.changefreq {
                hints.insert(entry.url.clone(), changefreq);
            }
            push_entry(
                &state,
                &entry.url,
                0,
                CrawlSource::Sitemap,
                entry.priority,
                now,
            );
        }
    }

    save_checkpoints(&state, &options.index, false)?;
    let mut writer = CrawlWriter::default();
    let mut budget_exhausted =
        !enforce_budget(index.as_deref(), &state, &options.index, &mut writer)?;
    let mut truncated = false;
    if !budget_exhausted && !interrupt_requested() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(options.workers);
        let mut workers = Vec::new();
        for _ in 0..options.workers {
            let crawl = Arc::clone(&state);
            let sender = sender.clone();
            let client = client.clone();
            let options = options.clone();
            workers.push(std::thread::spawn(move || {
                crawl_worker(&crawl, &client, &options, since, delay, &sender);
            }));
        }
        drop(sender);
        let writing = (|| -> Result<(), String> {
            let mut completed_since_checkpoint = 0;
            while !interrupt_requested() {
                let update = match receiver.recv_timeout(Duration::from_millis(100)) {
                    Ok(update) => update,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                };
                if interrupt_requested() {
                    break;
                }
                let before = writer.indexed;
                writer.stage(index.as_deref(), &state, update)?;
                let at_page_limit = writer.indexed >= options.max_pages;
                if at_page_limit {
                    state.stop();
                }
                let progress = writer.indexed != before && writer.indexed % 50 == 0;
                completed_since_checkpoint += 1;
                let checkpoint = completed_since_checkpoint >= state.checkpoint_interval;
                let budget = state.budget.max_bytes.is_some() && !state.dry_run;
                if progress || checkpoint || budget {
                    writer.commit(index.as_deref(), &state)?;
                }
                if checkpoint || budget {
                    save_checkpoints(&state, &options.index, false)?;
                    completed_since_checkpoint = 0;
                }
                if progress {
                    let queued = state.queue.lock().map(|q| q.len()).unwrap_or(0);
                    println!("indexed {} pages (queue {queued})", writer.indexed);
                    let _ = std::io::stdout().flush();
                }
                budget_exhausted =
                    !enforce_budget(index.as_deref(), &state, &options.index, &mut writer)?;
                if budget_exhausted || at_page_limit {
                    truncated = true;
                    break;
                }
            }
            writer.commit(index.as_deref(), &state)
        })();
        state.stop();
        drop(receiver);
        let mut worker_failed = false;
        for worker in workers {
            worker_failed |= worker.join().is_err();
        }
        writing?;
        if worker_failed {
            return Err("crawler worker panicked".into());
        }
    }
    let crawl = &state;
    let indexed = writer.indexed;
    let interrupted = interrupt_requested();
    truncated |= interrupted || budget_exhausted;
    save_checkpoints(crawl, &options.index, !interrupted)?;
    if interrupted {
        println!(
            "interrupted: index committed, checkpoints saved; rerun with --resume to continue"
        );
    }

    // Deletion sync. Only a complete pass over the scope may delete: a run
    // that stopped at a limit leaves documents unvisited for a reason that is
    // not a removal.
    if options.prune_missing && !interrupt_requested() {
        let counters = &crawl.counters;
        let capped = truncated
            || counters.queue_capped.load(Ordering::Relaxed) > 0
            || counters.host_capped.load(Ordering::Relaxed) > 0;
        let failed = counters.failed.load(Ordering::Relaxed);
        if capped {
            println!(
                "prune skipped: this run stopped at a limit (--max-pages, --max-per-host or --max-queue), so unvisited documents are not deletions"
            );
        } else if failed > 0 {
            println!(
                "prune skipped: {failed} page fetches failed, so unvisited documents may be unreachable rather than deleted"
            );
        } else {
            let seen = crawl
                .seen
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(index) = index.as_deref() {
                prune_missing(index, options, seed_urls, &seen, crawl)?;
            } else {
                println!("prune: no documents missing");
            }
        }
    }

    let counters = &crawl.counters;
    println!(
        "crawled {indexed} pages, index now has {} documents",
        index.as_ref().map_or(0, |index| index.document_count())
    );
    println!(
        "skipped: {} by robots.txt, {} noindex, {} duplicate text, {} over the per-host cap, {} over the queue cap; {} failed, {} back-offs",
        counters.robots_blocked.load(Ordering::Relaxed),
        counters.noindex.load(Ordering::Relaxed),
        counters.duplicates.load(Ordering::Relaxed),
        counters.host_capped.load(Ordering::Relaxed),
        counters.queue_capped.load(Ordering::Relaxed),
        counters.failed.load(Ordering::Relaxed),
        counters.backoffs.load(Ordering::Relaxed),
    );
    let visited = crawl.seen.lock().map(|seen| seen.len()).unwrap_or_default();
    Ok(CrawlSummary {
        indexed,
        visited,
        failed: counters.failed.load(Ordering::Relaxed),
        backoffs: counters.backoffs.load(Ordering::Relaxed),
        checked: counters.checked.load(Ordering::Relaxed),
        changed: counters.changed.load(Ordering::Relaxed),
        interrupted: interrupted || interrupt_requested(),
        budget_exhausted,
    })
}

fn crawl_worker(
    crawl: &Crawl,
    client: &reqwest::blocking::Client,
    options: &Options,
    since: Option<i64>,
    delay: Duration,
    sender: &std::sync::mpsc::SyncSender<IndexUpdate>,
) {
    while !crawl.stopped.load(Ordering::Acquire) && !interrupt_requested() {
        let Some((entry, permit)) = crawl.claim(options.max_per_host) else {
            if crawl.workers_idle() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        let _active = InFlight(&crawl.in_flight);
        crawl.mark_seen(&entry.url);
        let listed = crawl
            .from_sitemap
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains(&entry.url);
        let skip = listed
            && crawl.index_handle.as_ref().is_some_and(|index| {
                if options.skip_indexed {
                    index.has_url(&entry.url)
                } else {
                    since.is_some_and(|since| {
                        index
                            .indexed_at(&entry.url)
                            .ok()
                            .flatten()
                            .is_some_and(|indexed_at| indexed_at as i64 >= since)
                    })
                }
            });
        let mut fetch = if skip {
            if let Some(urls) = crawl
                .per_host
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get_mut(&entry.host)
            {
                urls.remove(&entry.url);
            }
            Fetch::Skipped
        } else {
            fetch(
                client,
                &entry.url,
                entry.depth,
                options.max_depth,
                crawl,
                delay,
            )
        };
        if crawl.stopped.load(Ordering::Acquire) || interrupt_requested() {
            return;
        }
        if matches!(fetch, Fetch::Backoff | Fetch::Transient) {
            let backed_off = matches!(fetch, Fetch::Backoff);
            if backed_off {
                crawl.counters.backoffs.fetch_add(1, Ordering::Relaxed);
            }
            retry_entry(crawl, entry, backed_off);
            continue;
        }
        drop(permit);
        let links = match &mut fetch {
            Fetch::Page(page) => std::mem::take(&mut page.links),
            Fetch::Links(links) | Fetch::Remove { links, .. } => std::mem::take(links),
            Fetch::Interrupted => return,
            _ => Vec::new(),
        };
        queue_links(crawl, links, entry.depth + 1);
        crawl.submitted.fetch_add(1, Ordering::SeqCst);
        if sender
            .send(IndexUpdate {
                url: entry.url,
                fetch,
            })
            .is_err()
        {
            return;
        }
    }
}

#[derive(Default)]
struct CrawlWriter {
    indexed: usize,
    dirty: bool,
    pending: Vec<Completion>,
    content_hashes: HashMap<String, u64>,
    fingerprints: HashSet<u64>,
    staged_hashes: HashMap<String, Option<u64>>,
}

impl CrawlWriter {
    fn stage(
        &mut self,
        index: Option<&LocalIndex>,
        crawl: &Crawl,
        update: IndexUpdate,
    ) -> Result<(), String> {
        let mut completion = Completion {
            url: update.url,
            removals: Vec::new(),
            check: None,
        };
        match update.fetch {
            Fetch::Page(mut page) => {
                crawl.mark_seen(&page.url);
                page.aliases.retain(|url| url != &page.url);
                completion.removals = page.aliases;
                let already_stored = crawl.matching_meta_hash(&page.url) == Some(page.check.hash)
                    && self
                        .staged_hashes
                        .get(&page.url)
                        .is_none_or(|hash| *hash == Some(page.check.hash));
                if already_stored {
                    completion.check = Some((page.url, page.check));
                } else {
                    if let Some(hash) = self.content_hashes.remove(&page.url) {
                        self.fingerprints.remove(&hash);
                    }
                    let fingerprint = crawl::content_fingerprint(&page.body);
                    if self.fingerprints.insert(fingerprint) {
                        self.content_hashes.insert(page.url.clone(), fingerprint);
                        if let Some(index) = index.filter(|_| !crawl.dry_run) {
                            index.add(&Page {
                                url: &page.url,
                                title: &page.title,
                                body: &page.body,
                                lang: &page.lang,
                                snippet: "",
                            })?;
                            self.dirty = true;
                        }
                        self.staged_hashes
                            .insert(page.url.clone(), Some(page.check.hash));
                        completion.check = Some((page.url, page.check));
                        self.indexed += 1;
                    } else {
                        completion.removals.push(page.url);
                        crawl.counters.duplicates.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            Fetch::Unchanged(check) => {
                if crawl.matching_meta_hash(&completion.url) == Some(check.hash)
                    && !self.staged_hashes.contains_key(&completion.url)
                {
                    completion.check = Some((completion.url.clone(), check));
                }
            }
            Fetch::Remove { urls, .. } => completion.removals = urls,
            _ => {}
        }
        for url in &completion.removals {
            crawl.mark_seen(url);
            if let Some(hash) = self.content_hashes.remove(url) {
                self.fingerprints.remove(&hash);
            }
            self.staged_hashes.insert(url.clone(), None);
            if let Some(index) = index.filter(|_| !crawl.dry_run) {
                index.remove(url)?;
                self.dirty = true;
            }
        }
        self.pending.push(completion);
        Ok(())
    }

    fn commit(&mut self, index: Option<&LocalIndex>, crawl: &Crawl) -> Result<(), String> {
        // A checkpoint must never acknowledge an uncommitted document.
        if self.dirty {
            index.ok_or("missing index writer")?.commit()?;
            self.dirty = false;
        }
        let mut queue = crawl.queue.lock().map_err(|_| "crawl frontier poisoned")?;
        let mut meta = crawl.meta.lock().map_err(|_| "url metadata poisoned")?;
        let hints = crawl
            .sitemap_hints
            .lock()
            .map_err(|_| "sitemap hints poisoned")?;
        for completion in self.pending.drain(..) {
            for url in completion.removals {
                meta.remove(&url);
            }
            if let Some((url, check)) = completion.check {
                crawl.counters.checked.fetch_add(1, Ordering::Relaxed);
                if !crawl.dry_run {
                    let outcome = meta.record_check(
                        &url,
                        schedule::unix_now(),
                        check.hash,
                        check.etag,
                        check.last_modified,
                        check.not_modified,
                        hints.get(&url).copied(),
                        &crawl.policy,
                    );
                    if matches!(outcome, ChangeOutcome::FirstSeen | ChangeOutcome::Changed) {
                        crawl.counters.changed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            queue.mark_visited(&completion.url);
            crawl.submitted.fetch_sub(1, Ordering::SeqCst);
        }
        self.staged_hashes.clear();
        Ok(())
    }
}

fn enforce_budget(
    index: Option<&LocalIndex>,
    crawl: &Crawl,
    index_dir: &Path,
    writer: &mut CrawlWriter,
) -> Result<bool, String> {
    let Some(index) = index
        .filter(|_| crawl.budget.max_bytes.is_some() && !crawl.dry_run && !interrupt_requested())
    else {
        return Ok(true);
    };
    let measure = || {
        std::fs::canonicalize(index_dir)
            .and_then(|path| crawl::dir_size_bytes(&path))
            .map_err(|error| format!("measure index directory: {error}"))
    };
    let mut size = measure()?;
    if matches!(crawl.budget.check(size), StorageVerdict::Exceeded { .. }) && crawl.evict_on_budget
    {
        let evicted = evict_oldest(index, crawl, 8)?;
        for url in &evicted {
            if let Some(hash) = writer.content_hashes.remove(url) {
                writer.fingerprints.remove(&hash);
            }
        }
        save_checkpoints(crawl, index_dir, false)?;
        size = measure()?;
        println!(
            "budget: evicted {} page(s), index is {size} bytes",
            evicted.len()
        );
    }
    match crawl.budget.check(size) {
        StorageVerdict::Exceeded { over_by } => {
            println!("budget: index is {size} bytes, {over_by} over the limit; stopping");
            Ok(false)
        }
        StorageVerdict::NearLimit => {
            println!("budget: index is {size} bytes, near the limit");
            Ok(true)
        }
        StorageVerdict::Ok => Ok(true),
    }
}

fn evict_oldest(index: &LocalIndex, crawl: &Crawl, count: usize) -> Result<Vec<String>, String> {
    let mut meta = crawl.meta.lock().map_err(|_| "url metadata poisoned")?;
    let candidates = crawl.budget.select_eviction_candidates(&meta, count);
    if !candidates.is_empty() {
        for url in &candidates {
            index.remove(url)?;
        }
        index.commit()?;
        index.compact()?;
        for url in &candidates {
            meta.remove(url);
        }
    }
    Ok(candidates)
}

/// Run the sites of a plan, each as its own pass.
///
/// The state file records the next due time, so an external scheduler can
/// start this command as often as it likes: with `--due` only the sites whose
/// interval has elapsed are crawled. Without `--due` every site is crawled and
/// rescheduled, which is the manual "refresh now" form.
fn crawl_plan(options: &Options, client: reqwest::blocking::Client) -> Result<(), String> {
    if options.seeds.is_some() {
        return Err("--plan lists the seeds; do not pass --seeds as well".to_string());
    }
    let plan_path = options
        .plan
        .as_ref()
        .ok_or("crawl needs --seeds <file> or --plan <file>")?;
    let text = std::fs::read_to_string(plan_path)
        .map_err(|error| format!("read {plan_path:?}: {error}"))?;
    let plan = CrawlPlan::parse(&text).map_err(|error| format!("{plan_path:?}: {error}"))?;
    if plan.is_empty() {
        return Err(format!("{plan_path:?} declares no sites"));
    }
    validate_crawl(options)?;
    if let Some(text) = options.since.as_deref() {
        // Check the instant and the flag once, not once per site, so a plan
        // that is not due today still reports a broken command line.
        chrono::DateTime::parse_from_rfc3339(text)
            .map_err(|error| format!("--since is not an RFC 3339 instant ({text}): {error}"))?;
        let sitemaps = |site: &PlannedSite| site.sitemaps.unwrap_or(options.use_sitemaps);
        if !options.auto_sitemaps && !plan.sites().iter().all(sitemaps) {
            return Err(
                "--since needs --sitemaps or --auto-sitemaps for every planned site: only sitemap URLs are skipped, so link discovery keeps working"
                    .into(),
            );
        }
    }
    let mut schedule = Schedule::load(&options.index)?;
    let now = schedule::unix_now();
    for site in plan.sites() {
        schedule.plan_site(&site.name, site.interval_seconds, now);
    }
    let due = plan
        .sites()
        .iter()
        .filter(|site| !options.due || schedule.is_due(&site.name, now))
        .count();
    if due > 0 && !options.dry_run && !interrupt_requested() {
        // Take the index's write lock once before any outcome is recorded. A
        // second crawler has to fail here instead of looking like a site
        // failure, which would push that site's next run out by an interval.
        drop(LocalIndex::open_for_write(&options.index)?);
    }
    println!(
        "plan: {} sites, {} due{}",
        plan.sites().len(),
        due,
        if options.due { "" } else { " (forced run)" }
    );
    let mut failed: Vec<String> = Vec::new();
    for site in plan.sites() {
        if interrupt_requested() {
            break;
        }
        if options.due && !schedule.is_due(&site.name, now) {
            let next_due = schedule
                .get(&site.name)
                .map(|state| state.next_due)
                .unwrap_or(now);
            println!(
                "site {}: waiting until {}",
                site.name,
                format_time(next_due)
            );
            continue;
        }
        let mut site_options = options.clone();
        site_options.plan = None;
        site_options.site = Some(site.name.clone());
        site_options.due = false;
        site_options.seeds = None;
        site_options.use_sitemaps = site.sitemaps.unwrap_or(options.use_sitemaps);
        site_options.max_pages = site.max_pages.unwrap_or(options.max_pages);
        site_options.within_seed_path = site.within_seed_path.unwrap_or(options.within_seed_path);
        // A site's own scope is only meaningful for the deletion pass; a
        // run without --prune-missing ignores it instead of failing.
        if options.prune_missing && !site.scope.is_empty() {
            site_options.scope = site.scope.clone();
        }
        println!(
            "site {}: crawling {} seed(s), interval {}s",
            site.name,
            site.seeds.len(),
            site.interval_seconds
        );
        let started = schedule::unix_now();
        let outcome = crawl_seeds(&site_options, client.clone(), &site.seeds);
        let finished = schedule::unix_now();
        if interrupt_requested()
            || outcome
                .as_ref()
                .is_ok_and(|summary| summary.interrupted || summary.budget_exhausted)
        {
            outcome?;
            break;
        }
        let error = match outcome {
            Ok(summary) if !summary.is_site_failure() => {
                if options.due {
                    // With --due the planned interval adapts to the observed
                    // change rate: a stable site is crawled less often.
                    let state = schedule.plan_site(&site.name, site.interval_seconds, finished);
                    state.record_adaptive_success(
                        finished,
                        site.interval_seconds,
                        summary.changed,
                        summary.checked,
                    );
                } else {
                    schedule.record_success(&site.name, site.interval_seconds, started, finished);
                }
                None
            }
            Ok(summary) => {
                schedule.record_failure(&site.name, site.interval_seconds, started, finished);
                Some(format!(
                    "nothing could be indexed ({} visited, {} failed, {} back-offs)",
                    summary.visited, summary.failed, summary.backoffs
                ))
            }
            Err(error) => {
                schedule.record_failure(&site.name, site.interval_seconds, started, finished);
                Some(error)
            }
        };
        // Save after every site: a crash or a kill mid-plan keeps the outcome
        // of the sites that already ran.
        if !options.dry_run && !interrupt_requested() {
            schedule.save(&options.index)?;
        }
        match error {
            Some(error) => {
                eprintln!("site {}: failed: {error}", site.name);
                failed.push(site.name.clone());
            }
            None => {
                let next_due = schedule
                    .get(&site.name)
                    .map(|state| state.next_due)
                    .unwrap_or(finished);
                println!(
                    "site {}: ok, next crawl at {}",
                    site.name,
                    format_time(next_due)
                );
            }
        }
    }
    if !options.dry_run && !interrupt_requested() {
        schedule.save(&options.index)?;
    }
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "{} of {} sites failed: {}",
            failed.len(),
            plan.sites().len(),
            failed.join(", ")
        ))
    }
}

/// A Unix timestamp as RFC 3339 UTC, for the schedule output.
fn format_time(seconds: u64) -> String {
    chrono::DateTime::<chrono::Utc>::from(std::time::UNIX_EPOCH + Duration::from_secs(seconds))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// Whether the deletion pass covers a URL: one of the `--scope` prefixes, or
/// else the hosts of the seeds (their directories with `--within-seed-path`).
fn prune_covers(url: &str, options: &Options, seeds: &[String]) -> bool {
    if !options.scope.is_empty() {
        return options
            .scope
            .iter()
            .any(|prefix| url.starts_with(prefix.as_str()));
    }
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    seeds.iter().any(|seed| {
        let Ok(origin) = url::Url::parse(seed) else {
            return false;
        };
        same_site(&origin, &parsed)
            && (!options.within_seed_path
                || parsed.path().starts_with(seed_directory(seed).as_str()))
    })
}

/// Delete the documents in scope that this run never visited, printing each
/// URL it removes. With `--dry-run` the list is printed and nothing changes.
fn prune_missing(
    index: &LocalIndex,
    options: &Options,
    seeds: &[String],
    seen: &HashSet<String>,
    crawl: &Crawl,
) -> Result<(), String> {
    let mut missing: Vec<String> = index
        .urls()?
        .into_iter()
        .filter(|url| prune_covers(url, options, seeds) && !seen.contains(url))
        .collect();
    missing.sort();
    if missing.is_empty() {
        println!("prune: no documents missing");
        return Ok(());
    }
    let total = missing.len();
    if options.dry_run {
        println!("would prune {total} documents not seen in this run (dry run):");
        for url in &missing {
            println!("  {url}");
        }
        return Ok(());
    }
    if interrupt_requested() {
        return Ok(());
    }
    for url in &missing {
        if interrupt_requested() {
            return Ok(());
        }
        index.remove(url)?;
    }
    if interrupt_requested() {
        return Ok(());
    }
    index.commit()?;
    let mut meta = crawl.meta.lock().map_err(|_| "url metadata poisoned")?;
    println!("pruned {total} documents not seen in this run:");
    for url in &missing {
        meta.remove(url);
        println!("  {url}");
    }
    meta.save(&options.index)
        .map_err(|error| format!("save url metadata: {error}"))?;
    Ok(())
}

fn queue_links(crawl: &Crawl, links: Vec<String>, depth: usize) {
    let now = schedule::unix_now();
    for link in links {
        if !crawl.in_scope(&link) {
            continue;
        }
        push_entry(crawl, &link, depth, CrawlSource::Link, None, now);
    }
}

/// How long to stay away after a 429/503, from `Retry-After` when it is given
/// in seconds.
fn retry_after(response: &reqwest::blocking::Response) -> Duration {
    response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_BACKOFF)
        .min(MAX_BACKOFF)
}

/// The language of a page: its `lang` attribute, else a script heuristic.
fn page_language(html: &Html, title: &str, body: &str) -> String {
    if let Ok(selector) = Selector::parse("html[lang]") {
        if let Some(lang) = html
            .select(&selector)
            .next()
            .and_then(|element| element.value().attr("lang"))
        {
            let primary = lang.split(['-', '_']).next().unwrap_or("").to_lowercase();
            if (2..=3).contains(&primary.len()) {
                return primary;
            }
        }
    }
    if has_cjk(title) || has_cjk(body) {
        "ja".to_string()
    } else {
        "en".to_string()
    }
}

/// Fetch one page and extract what the index needs.
fn fetch(
    client: &reqwest::blocking::Client,
    url: &str,
    depth: usize,
    max_depth: usize,
    crawl: &Crawl,
    delay: Duration,
) -> Fetch {
    let counters = &crawl.counters;
    let Ok(parsed) = url::Url::parse(url) else {
        counters.failed.fetch_add(1, Ordering::Relaxed);
        return Fetch::Skipped;
    };
    let (validated_hash, if_none_match, if_modified_since) =
        if !crawl.prune_missing && depth >= max_depth {
            let store = crawl.meta.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(meta) = store
                .get(url)
                .filter(|meta| crawl.stored_hash_matches(url, meta.content_hash))
            {
                (
                    Some(meta.content_hash),
                    meta.etag.clone(),
                    meta.last_modified.clone(),
                )
            } else {
                (None, None, None)
            }
        } else {
            (None, None, None)
        };
    let conditional = if_none_match.is_some() || if_modified_since.is_some();
    let response = match crawl.request_validated(
        client,
        parsed,
        delay,
        Resource::Page,
        if_none_match,
        if_modified_since,
    ) {
        Ok(response) => response,
        Err(FetchError::RobotsBlocked) => {
            counters.robots_blocked.fetch_add(1, Ordering::Relaxed);
            return Fetch::Skipped;
        }
        Err(FetchError::Backoff) => return Fetch::Backoff,
        Err(FetchError::Failed) => return Fetch::Transient,
        Err(FetchError::Interrupted) => return Fetch::Interrupted,
    };
    let base = response.url().clone();
    let mut aliases = vec![url.to_string()];
    if base.as_str() != url {
        aliases.push(base.to_string());
    }
    // Read the validators before the body consumes the response.
    let header = |name: reqwest::header::HeaderName| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    };
    let etag = header(reqwest::header::ETAG);
    let last_modified = header(reqwest::header::LAST_MODIFIED);
    if response.status().as_u16() == 304 {
        return match validated_hash {
            Some(hash) if conditional && aliases.len() == 1 => Fetch::Unchanged(PageCheck {
                hash,
                etag,
                last_modified,
                not_modified: true,
            }),
            _ => Fetch::Transient,
        };
    }
    if matches!(response.status().as_u16(), 404 | 410) {
        return Fetch::Remove {
            urls: aliases,
            links: Vec::new(),
        };
    }
    if !response.status().is_success() {
        return Fetch::Transient;
    }
    let mut directives = response
        .headers()
        .get_all("x-robots-tag")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(|value| crawl::header_directives(value, crawl::PRODUCT))
        .fold(Directives::default(), |all, one| Directives {
            noindex: all.noindex || one.noindex,
            nofollow: all.nofollow || one.nofollow,
        });
    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let media_type = content_type.split(';').next().unwrap_or("").trim();
    if !matches!(media_type, "text/html" | "application/xhtml+xml") {
        return if directives.noindex {
            Fetch::Remove {
                urls: aliases,
                links: Vec::new(),
            }
        } else {
            Fetch::Skipped
        };
    }
    if response
        .content_length()
        .is_some_and(|length| length > MAX_BODY_BYTES as u64)
    {
        counters.failed.fetch_add(1, Ordering::Relaxed);
        return if directives.noindex {
            Fetch::Remove {
                urls: aliases,
                links: Vec::new(),
            }
        } else {
            Fetch::Skipped
        };
    }
    let Some(bytes) = read_capped(response, MAX_BODY_BYTES) else {
        counters.failed.fetch_add(1, Ordering::Relaxed);
        return if directives.noindex {
            Fetch::Remove {
                urls: aliases,
                links: Vec::new(),
            }
        } else {
            Fetch::Skipped
        };
    };
    let body = String::from_utf8_lossy(&bytes).into_owned();
    let html = Html::parse_document(&body);
    let meta = crawl::meta_directives(&html, crawl::PRODUCT);
    directives.noindex |= meta.noindex;
    directives.nofollow |= meta.nofollow;

    let found = if depth < max_depth && !directives.nofollow {
        links(&html, &base)
            .into_iter()
            .filter(|link| {
                url::Url::parse(link)
                    .map(|target| {
                        same_site(&base, &target) && rustxng::fetch::is_fetchable(&target)
                    })
                    .unwrap_or(false)
            })
            .collect()
    } else {
        Vec::new()
    };
    if directives.noindex {
        counters.noindex.fetch_add(1, Ordering::Relaxed);
        return Fetch::Remove {
            urls: aliases,
            links: found,
        };
    }
    let title = page_title(&html);
    let text = rustxng::content::main_text_limited(&html, 20_000);
    if title.is_empty() && text.is_empty() {
        return Fetch::Links(found);
    }
    let canonical = crawl::canonical_url(&html, &base)
        .or_else(|| crawl::normalize_url(base.as_str()))
        .unwrap_or_else(|| base.to_string());
    let hash = rustxng::localindex::schema::content_hash(&title, &text);
    let lang = page_language(&html, &title, &text);
    let same_document = crawl::normalize_url(base.as_str()).as_deref() == Some(&canonical);
    Fetch::Page(Fetched {
        url: canonical,
        aliases,
        title,
        body: text,
        lang,
        check: PageCheck {
            hash,
            etag: etag.filter(|_| same_document),
            last_modified: last_modified.filter(|_| same_document),
            not_modified: false,
        },
        links: found,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_scope_is_the_seed_directory() {
        assert_eq!(seed_directory("https://docs.python.org/3/"), "/3/");
        assert_eq!(seed_directory("https://www.sqlite.org/docs.html"), "/");
        assert_eq!(seed_directory("https://go.dev/doc/index.html"), "/doc/");
        let mut crawl = Crawl::new();
        crawl.scope = Some(HashMap::from([(
            host_key("https://docs.python.org/3/"),
            vec!["/3/".to_string()],
        )]));
        assert!(crawl.in_scope("https://docs.python.org/3/library/re.html"));
        assert!(!crawl.in_scope("https://docs.python.org/ja/3/library/re.html"));
        assert!(!crawl.in_scope("https://example.org/3/"));
    }

    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::{SocketAddr, TcpListener, TcpStream};

    fn mock_client(address: SocketAddr, contact: &str) -> reqwest::blocking::Client {
        reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .resolve("example.test", address)
            .resolve("www.example.test", address)
            .user_agent(crawl::user_agent(contact))
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
    }

    struct TestServer {
        address: SocketAddr,
        base: String,
        requests: Arc<Mutex<Vec<(String, String)>>>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl TestServer {
        fn new(handler: impl Fn(&str, &str, &str) -> String + Send + 'static) -> Self {
            Self::with_headers(move |host, path, origin, _| handler(host, path, origin))
        }

        fn with_headers(
            handler: impl Fn(&str, &str, &str, &HashMap<String, String>) -> String + Send + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let base = format!("http://example.test:{}", address.port());
            let requests: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
            let log = Arc::clone(&requests);
            let origin = base.clone();
            let worker = std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut reader = BufReader::new(&stream);
                    let mut request = String::new();
                    if reader.read_line(&mut request).unwrap() == 0 {
                        break;
                    }
                    let path = request.split_whitespace().nth(1).unwrap();
                    let mut headers = HashMap::new();
                    for header in reader.lines() {
                        let header = header.unwrap();
                        if header.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = header.split_once(':') {
                            headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
                        }
                    }
                    let host = headers.get("host").map_or("", String::as_str);
                    log.lock().unwrap().push((host.to_string(), path.into()));
                    let _ = stream.write_all(handler(host, path, &origin, &headers).as_bytes());
                }
            });
            Self {
                address,
                base,
                requests,
                worker: Some(worker),
            }
        }

        fn client(&self) -> reqwest::blocking::Client {
            mock_client(self.address, "")
        }

        fn url(&self, path: &str) -> url::Url {
            url::Url::parse(&format!("{}{path}", self.base)).unwrap()
        }

        fn paths(&self) -> Vec<String> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .map(|(_, path)| path.clone())
                .collect()
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            drop(TcpStream::connect(self.address).unwrap());
            let result = self.worker.take().unwrap().join();
            if !std::thread::panicking() {
                result.unwrap();
            }
        }
    }

    fn reply(status: u16, headers: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn redirects_check_robots_before_reading_the_target() {
        let server = TestServer::new(|_, path, _| match path {
            "/robots.txt" => reply(200, "", "User-agent: *\nDisallow: /private/*$\n"),
            "/start" => reply(302, "Location: /private/secret\r\n", ""),
            _ => panic!("forbidden request: {path}"),
        });
        let state = Crawl::new();
        assert!(matches!(
            state.request(
                &server.client(),
                server.url("/start"),
                Duration::ZERO,
                Resource::Page
            ),
            Err(FetchError::RobotsBlocked)
        ));
        assert_eq!(server.paths(), ["/robots.txt", "/start"]);
    }

    #[test]
    fn redirects_cannot_switch_ports_or_reach_literal_private_addresses() {
        let private = TcpListener::bind("127.0.0.1:0").unwrap();
        private.set_nonblocking(true).unwrap();
        let address = private.local_addr().unwrap();
        let server = TestServer::new(move |_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/port" => reply(
                302,
                &format!(
                    "Location: http://example.test:{}/secret\r\n",
                    address.port()
                ),
                "",
            ),
            "/private" => reply(302, &format!("Location: http://{address}/secret\r\n"), ""),
            _ => panic!("unexpected request: {path}"),
        });
        let state = Crawl::new();
        for path in ["/port", "/private"] {
            assert!(matches!(
                state.request(
                    &server.client(),
                    server.url(path),
                    Duration::ZERO,
                    Resource::Page
                ),
                Err(FetchError::Failed)
            ));
        }
        assert_eq!(
            private.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        assert_eq!(server.paths(), ["/robots.txt", "/port", "/private"]);
    }

    #[test]
    fn a_www_redirect_uses_the_new_origins_robots_policy() {
        let server = TestServer::new(|host, path, base| match path {
            "/robots.txt" if host.starts_with("www.") => {
                reply(200, "", "User-agent: *\nDisallow: /\n")
            }
            "/robots.txt" => reply(200, "", ""),
            "/start" => reply(
                302,
                &format!(
                    "Location: {}/final\r\n",
                    base.replace("example.test", "www.example.test")
                ),
                "",
            ),
            _ => panic!("forbidden request: {path}"),
        });
        assert!(matches!(
            Crawl::new().request(
                &server.client(),
                server.url("/start"),
                Duration::ZERO,
                Resource::Page
            ),
            Err(FetchError::RobotsBlocked)
        ));
        assert_eq!(server.paths(), ["/robots.txt", "/start", "/robots.txt"]);
    }

    #[test]
    fn redirected_pages_resolve_links_against_the_final_address() {
        let server = TestServer::new(|_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/old" => reply(302, "Location: /new/\r\n", ""),
            "/new/" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>New</title><a href='child'>child</a>",
            ),
            _ => panic!("unexpected request: {path}"),
        });
        let state = Crawl::new();
        let Fetch::Page(page) = fetch(
            &server.client(),
            server.url("/old").as_str(),
            0,
            1,
            &state,
            Duration::ZERO,
        ) else {
            panic!("redirected page was not indexed");
        };
        assert_eq!(page.url, server.url("/new/").as_str());
        assert_eq!(page.links, [server.url("/new/child").to_string()]);
    }

    #[test]
    fn unreadable_or_oversized_robots_never_becomes_allow_all() {
        for oversized in [false, true] {
            let server = TestServer::new(move |_, path, _| {
                assert_eq!(path, "/robots.txt");
                if oversized {
                    reply(200, "", &"x".repeat(ROBOTS_MAX_BYTES + 1))
                } else {
                    "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nConnection: close\r\n\r\nshort"
                        .into()
                }
            });
            assert!(matches!(
                Crawl::new().request(
                    &server.client(),
                    server.url("/page"),
                    Duration::ZERO,
                    Resource::Page
                ),
                Err(FetchError::RobotsBlocked)
            ));
            assert_eq!(server.paths(), ["/robots.txt"]);
        }
    }

    #[test]
    fn noindex_headers_remove_entries_even_when_the_body_cannot_be_read() {
        for declared in [100, MAX_BODY_BYTES + 1] {
            let server = TestServer::new(move |_, path, _| {
                if path == "/robots.txt" {
                    return reply(200, "", "");
                }
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nX-Robots-Tag: noindex\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\nshort"
                )
            });
            let outcome = fetch(
                &server.client(),
                server.url("/page").as_str(),
                0,
                1,
                &Crawl::new(),
                Duration::ZERO,
            );
            let Fetch::Remove { urls, links } = outcome else {
                panic!("noindex header was ignored");
            };
            assert_eq!(urls, [server.url("/page").to_string()]);
            assert!(links.is_empty());
        }
    }

    #[test]
    fn sitemaps_cannot_redirect_crawls_to_another_origin() {
        let server = TestServer::new(|_, path, _| {
            assert_eq!(path, "/robots.txt");
            reply(
                200,
                "",
                "Sitemap: http://127.0.0.1/private\nSitemap: https://foreign.test/index.xml\n",
            )
        });
        let mut options = Options::defaults();
        options.delay_ms = 0;
        let urls = sitemap_urls(&server.client(), &Crawl::new(), &server.url("/"), &options);
        assert!(urls.is_empty());
        assert_eq!(server.paths(), ["/robots.txt"]);
    }

    #[test]
    fn sitemap_requests_are_bounded_even_when_no_pages_are_in_scope() {
        let server = TestServer::new(|_, path, base| {
            if path == "/robots.txt" {
                return reply(200, "", &format!("Sitemap: {base}/index.xml\n"));
            }
            let mut xml = format!("<sitemapindex><sitemap><loc>{base}/index.xml</loc></sitemap>");
            for number in 0..100 {
                xml.push_str(&format!(
                    "<sitemap><loc>{base}/map-{number}.xml</loc></sitemap>"
                ));
            }
            xml.push_str("</sitemapindex>");
            reply(200, "", &xml)
        });
        let mut options = Options::defaults();
        options.delay_ms = 0;
        options.max_sitemaps = 4;
        let mut state = Crawl::new();
        state.scope = Some(HashMap::from([(
            host_key(server.url("/").as_str()),
            vec!["/docs/".into()],
        )]));
        assert!(sitemap_urls(&server.client(), &state, &server.url("/docs/"), &options).is_empty());
        let paths = server.paths();
        assert_eq!(
            paths.iter().filter(|path| path.ends_with(".xml")).count(),
            4
        );
        assert_eq!(paths.iter().filter(|path| *path == "/index.xml").count(), 1);
    }

    #[test]
    fn sitemap_page_limits_apply_after_scope_filtering() {
        let server = TestServer::new(|_, path, base| {
            if path == "/robots.txt" {
                return reply(200, "", &format!("Sitemap: {base}/index.xml\n"));
            }
            let mut xml = String::from("<urlset>");
            for number in 0..70 {
                xml.push_str(&format!("<url><loc>{base}/outside/{number}</loc></url>"));
            }
            xml.push_str(&format!("<url><loc>{base}/docs/kept</loc></url></urlset>"));
            reply(200, "", &xml)
        });
        let mut options = Options::defaults();
        options.delay_ms = 0;
        options.max_pages = 1;
        let mut state = Crawl::new();
        state.scope = Some(HashMap::from([(
            host_key(server.url("/").as_str()),
            vec!["/docs/".into()],
        )]));
        assert_eq!(
            sitemap_urls(&server.client(), &state, &server.url("/docs/"), &options),
            [server.url("/docs/kept").to_string()]
        );
    }

    #[test]
    fn the_frontier_bounds_pending_urls_and_deduplicates_cycles() {
        let mut state = Crawl::new();
        state.max_queue = 2;
        let now = schedule::unix_now();
        queue_links(&state, vec!["https://example.test/a".into(); 100], 0);
        queue_links(
            &state,
            vec![
                "https://example.test/b".into(),
                "https://example.test/c".into(),
            ],
            0,
        );
        assert_eq!(state.queue.lock().unwrap().len(), 2);
        assert_eq!(state.counters.queue_capped.load(Ordering::Relaxed), 1);
        let first = state.queue.lock().unwrap().pop_ready(now).unwrap();
        assert_eq!(first.url, "https://example.test/a");
        // A dispatched entry stays scheduled until it is marked visited, so a
        // cycle cannot schedule it twice.
        queue_links(&state, vec![first.url.clone()], 1);
        assert_eq!(state.queue.lock().unwrap().len(), 2);
        state.queue.lock().unwrap().mark_visited(&first.url);
        assert_eq!(state.queue.lock().unwrap().len(), 1);
    }

    #[test]
    fn shutdown_wakes_workers_waiting_for_backoff() {
        let state = Arc::new(Crawl::new());
        state.back_off("example.test", MAX_BACKOFF);
        let waiting = Arc::clone(&state);
        let worker =
            std::thread::spawn(move || waiting.wait_for_host("example.test", Duration::ZERO));
        state.stop();
        assert!(!worker.join().unwrap());
    }

    #[test]
    fn recrawls_update_changed_pages_and_remove_noindex_gone_and_duplicate_content() {
        let stage = Arc::new(AtomicUsize::new(0));
        let current = Arc::clone(&stage);
        let server = TestServer::new(move |_, path, _| {
            if path == "/robots.txt" {
                return reply(200, "", "");
            }
            let second = current.load(Ordering::SeqCst) == 1;
            let (status, body) = match (path, second) {
                ("/", _) => (
                    200,
                    "<title>Root</title><a href='/changed'>changed</a><a href='/hidden'>hidden</a><a href='/gone'>gone</a><a href='/copy'>copy</a>",
                ),
                ("/changed", false) => (200, "<title>Changing</title><p>obsoletevalue</p>"),
                ("/changed", true) => (200, "<title>Changing</title><p>replacementvalue</p>"),
                ("/hidden", false) => (200, "<title>Hidden</title><p>withdrawnvalue</p>"),
                ("/hidden", true) => (
                    200,
                    "<meta name='robots' content='noindex'><title>Hidden</title><p>withdrawnvalue</p>",
                ),
                ("/gone", false) => (200, "<title>Gone</title><p>deletedvalue</p>"),
                ("/gone", true) => (410, "gone"),
                ("/copy", false) => (200, "<title>Copy</title><p>stalevalue</p>"),
                ("/copy", true) => (200, "<title>Copy</title><p>replacementvalue</p>"),
                _ => panic!("unexpected request: {path}"),
            };
            reply(status, "Content-Type: text/html\r\n", body)
        });
        let directory = tempfile::tempdir().unwrap();
        let seeds = directory.path().join("seeds.txt");
        std::fs::write(&seeds, server.url("/").as_str()).unwrap();
        let mut options = Options::defaults();
        options.seeds = Some(seeds);
        options.index = directory.path().join("index");
        options.delay_ms = 0;
        options.workers = 1;
        crawl_with_client(&options, server.client()).unwrap();
        assert_eq!(
            LocalIndex::open(&options.index).unwrap().document_count(),
            5
        );
        stage.store(1, Ordering::SeqCst);
        crawl_with_client(&options, server.client()).unwrap();
        let index = LocalIndex::open(&options.index).unwrap();
        assert_eq!(index.document_count(), 2);
        for old in [
            "obsoletevalue",
            "withdrawnvalue",
            "deletedvalue",
            "stalevalue",
        ] {
            assert!(
                index.search(old, 10).unwrap().is_empty(),
                "stale text: {old}"
            );
        }
        let hits = index.search("replacementvalue", 10).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].url, server.url("/changed").as_str());
    }

    /// A crawl whose seeds are the example.test root.
    fn crawl_options(directory: &tempfile::TempDir, seed: &str) -> Options {
        let seeds = directory.path().join("seeds.txt");
        std::fs::write(&seeds, seed).unwrap();
        let mut options = Options::defaults();
        options.seeds = Some(seeds);
        options.index = directory.path().join("index");
        options.delay_ms = 0;
        options.workers = 1;
        options
    }

    #[test]
    fn the_prune_scope_is_the_seed_host_and_scope_prefixes() {
        let mut options = Options::defaults();
        let seeds = vec!["https://docs.example/3/".to_string()];
        assert!(prune_covers("https://docs.example/3/x", &options, &seeds));
        assert!(!prune_covers("https://other.example/3/x", &options, &seeds));
        options.within_seed_path = true;
        assert!(!prune_covers(
            "https://docs.example/ja/3/x",
            &options,
            &seeds
        ));
        options.scope = vec!["https://other.example/".into()];
        assert!(prune_covers("https://other.example/x", &options, &seeds));
        assert!(!prune_covers("https://docs.example/3/x", &options, &seeds));
    }

    #[test]
    fn new_flags_are_validated_before_crawling() {
        let directory = tempfile::tempdir().unwrap();
        let mut options = crawl_options(&directory, "https://example.test/");
        let client = mock_client("127.0.0.1:9".parse().unwrap(), "");
        options.dry_run = true;
        let error = crawl_with_client(&options, client.clone()).unwrap_err();
        assert!(error.contains("--dry-run needs --prune-missing"), "{error}");

        options.dry_run = false;
        options.prune_missing = true;
        options.skip_indexed = true;
        let error = crawl_with_client(&options, client.clone()).unwrap_err();
        assert!(error.contains("--skip-indexed"), "{error}");

        options.skip_indexed = false;
        options.since = Some("2026-01-01T00:00:00Z".into());
        let error = crawl_with_client(&options, client.clone()).unwrap_err();
        assert!(error.contains("cannot be combined with --since"), "{error}");

        options.prune_missing = false;
        let error = crawl_with_client(&options, client.clone()).unwrap_err();
        assert!(error.contains("--since needs --sitemaps"), "{error}");

        options.use_sitemaps = true;
        options.since = Some("yesterday".into());
        let error = crawl_with_client(&options, client.clone()).unwrap_err();
        assert!(error.contains("not an RFC 3339 instant"), "{error}");

        options.since = None;
        options.prune_missing = true;
        options.scope = vec!["not a url".into()];
        let error = crawl_with_client(&options, client).unwrap_err();
        assert!(error.contains("--scope is not a URL"), "{error}");
    }

    #[test]
    fn prune_missing_removes_documents_the_run_never_visited() {
        let server = TestServer::new(|_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>Root</title><a href='/kept'>kept</a>",
            ),
            "/kept" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>Kept</title><p>keptvalue</p>",
            ),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let mut options = crawl_options(&directory, server.url("/").as_str());
        options.prune_missing = true;
        options.dry_run = true;
        let gone = server.url("/gone").to_string();
        {
            let index = LocalIndex::open_for_write(&options.index).unwrap();
            index
                .add(&Page {
                    url: &gone,
                    title: "Gone",
                    body: "gonevalue",
                    lang: "en",
                    snippet: "",
                })
                .unwrap();
            index.commit().unwrap();
        }
        let mut meta = UrlMetaStore::default();
        meta.record_check(
            &gone,
            1,
            42,
            Some("gone".into()),
            None,
            false,
            None,
            &AdaptivePolicy::default(),
        );
        meta.save(&options.index).unwrap();
        crawl_with_client(&options, server.client()).unwrap();
        assert_eq!(UrlMetaStore::load(&options.index).unwrap(), meta);
        assert!(
            LocalIndex::open(&options.index).unwrap().has_url(&gone),
            "a dry run must not delete"
        );

        options.dry_run = false;
        crawl_with_client(&options, server.client()).unwrap();
        let index = LocalIndex::open(&options.index).unwrap();
        assert!(!index.has_url(&gone));
        assert!(
            UrlMetaStore::load(&options.index)
                .unwrap()
                .get(&gone)
                .is_none()
        );
        assert!(index.has_url(server.url("/").as_str()));
        assert!(index.has_url(server.url("/kept").as_str()));
    }

    #[test]
    fn failed_fetches_skip_pruning() {
        let server = TestServer::new(|_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>Root</title><a href='/failing'>failing</a>",
            ),
            "/failing" => reply(500, "Content-Type: text/html\r\n", "temporary failure"),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let mut options = crawl_options(&directory, server.url("/").as_str());
        options.prune_missing = true;
        let unseen = server.url("/unseen").to_string();
        {
            let index = LocalIndex::open_for_write(&options.index).unwrap();
            index
                .add(&Page {
                    url: &unseen,
                    title: "Unseen",
                    body: "unseenvalue",
                    lang: "en",
                    snippet: "",
                })
                .unwrap();
            index.commit().unwrap();
        }

        crawl_with_client(&options, server.client()).unwrap();

        assert!(
            LocalIndex::open(&options.index).unwrap().has_url(&unseen),
            "a run with failed fetches must not delete unvisited documents"
        );
    }

    #[test]
    fn prune_keeps_documents_whose_address_was_redirected() {
        let server = TestServer::new(|_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/old" => reply(302, "Location: /new\r\n", ""),
            "/new" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>New</title><p>newvalue</p>",
            ),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let mut options = crawl_options(&directory, server.url("/old").as_str());
        options.prune_missing = true;
        crawl_with_client(&options, server.client()).unwrap();
        // The document is stored under /new but was requested as /old; the
        // deletion pass must not read that as "not visited".
        let index = LocalIndex::open(&options.index).unwrap();
        assert_eq!(index.document_count(), 1);
        assert!(index.has_url(server.url("/new").as_str()));
    }

    #[test]
    fn a_truncated_run_never_prunes() {
        let server = TestServer::new(|_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>Root</title><a href='/kept'>kept</a>",
            ),
            "/kept" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>Kept</title><p>keptvalue</p>",
            ),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let mut options = crawl_options(&directory, server.url("/").as_str());
        options.prune_missing = true;
        options.max_pages = 1;
        let gone = server.url("/gone").to_string();
        {
            let index = LocalIndex::open_for_write(&options.index).unwrap();
            index
                .add(&Page {
                    url: &gone,
                    title: "Gone",
                    body: "gonevalue",
                    lang: "en",
                    snippet: "",
                })
                .unwrap();
            index.commit().unwrap();
        }
        crawl_with_client(&options, server.client()).unwrap();
        assert!(
            LocalIndex::open(&options.index).unwrap().has_url(&gone),
            "a run stopped at --max-pages must not delete"
        );
    }

    #[test]
    fn since_skips_documents_that_are_already_fresh() {
        let server = TestServer::new(|_, path, base| match path {
            "/robots.txt" => reply(200, "", &format!("Sitemap: {base}/sitemap.xml\n")),
            "/sitemap.xml" => {
                let mut xml = String::from("<urlset>");
                for page in ["/a", "/b"] {
                    xml.push_str(&format!("<url><loc>{base}{page}</loc></url>"));
                }
                xml.push_str("</urlset>");
                reply(200, "", &xml)
            }
            "/" => reply(200, "Content-Type: text/html\r\n", "<title>Root</title>"),
            "/a" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>A</title><p>avalue</p>",
            ),
            "/b" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>B</title><p>bvalue</p>",
            ),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let mut options = crawl_options(&directory, server.url("/").as_str());
        options.use_sitemaps = true;
        options.max_pages = 10;
        crawl_with_client(&options, server.client()).unwrap();
        let index = LocalIndex::open(&options.index).unwrap();
        assert!(index.has_url(server.url("/a").as_str()));
        assert!(index.has_url(server.url("/b").as_str()));
        drop(index);

        // Fresh: indexed after the cutoff, so neither page is fetched again.
        options.since = Some(
            (chrono::Utc::now() - chrono::Duration::seconds(3600))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        );
        let before = server.paths().len();
        crawl_with_client(&options, server.client()).unwrap();
        let fresh: Vec<String> = server.paths()[before..]
            .iter()
            .filter(|path| path.as_str() == "/a" || path.as_str() == "/b")
            .cloned()
            .collect();
        assert!(fresh.is_empty(), "fresh pages were refetched: {fresh:?}");

        // Stale: indexed before the cutoff, so both pages are refetched.
        options.since = Some(
            (chrono::Utc::now() + chrono::Duration::seconds(3600))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        );
        let before = server.paths().len();
        crawl_with_client(&options, server.client()).unwrap();
        let stale: Vec<String> = server.paths()[before..]
            .iter()
            .filter(|path| path.as_str() == "/a" || path.as_str() == "/b")
            .cloned()
            .collect();
        assert_eq!(stale, ["/a", "/b"]);
    }

    /// Options for a plan run over a temporary index.
    fn plan_options(directory: &tempfile::TempDir, plan: &Path) -> Options {
        let mut options = Options::defaults();
        options.plan = Some(plan.to_path_buf());
        options.index = directory.path().join("index");
        options.delay_ms = 0;
        options.workers = 1;
        options
    }

    fn write_plan(directory: &tempfile::TempDir, text: &str) -> PathBuf {
        let path = directory.path().join("crawl-plan.toml");
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn a_plan_crawls_only_due_sites_and_records_the_next_run() {
        let server = TestServer::new(|_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>Root</title><p>rootvalue</p>",
            ),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let plan = write_plan(
            &directory,
            &format!(
                "[[site]]\nname = \"example\"\nseeds = [\"{}\"]\ninterval = \"24h\"\n",
                server.url("/")
            ),
        );
        let mut options = plan_options(&directory, &plan);
        options.due = true;
        crawl_plan(&options, server.client()).unwrap();
        assert_eq!(
            LocalIndex::open(&options.index).unwrap().document_count(),
            1
        );
        let state = Schedule::load(&options.index).unwrap();
        let site = state.get("example").unwrap();
        assert_eq!(site.interval_seconds, 86_400);
        assert_eq!(site.consecutive_failures, 0);
        assert!(site.last_success.is_some());
        assert!(site.next_due > schedule::unix_now());
        let requests = server.paths().len();
        assert!(requests > 0);

        // A later index commit leaves the schedule file alone: it is not part
        // of the index's managed set.
        {
            let index = LocalIndex::open_for_write(&options.index).unwrap();
            index.commit().unwrap();
        }
        assert!(
            Schedule::load(&options.index)
                .unwrap()
                .get("example")
                .is_some()
        );

        // The interval has not elapsed: the next invocation does nothing.
        crawl_plan(&options, server.client()).unwrap();
        assert_eq!(server.paths().len(), requests);

        // An elapsed interval makes the site due again.
        std::fs::write(
            options.index.join(schedule::SCHEDULE_FILE),
            serde_json::json!({
                "version": 1,
                "sites": {
                    "example": {
                        "interval_seconds": 86_400,
                        "last_attempt": 1,
                        "last_success": 1,
                        "consecutive_failures": 0,
                        "next_due": 0
                    }
                }
            })
            .to_string(),
        )
        .unwrap();
        crawl_plan(&options, server.client()).unwrap();
        assert!(server.paths().len() > requests);
    }

    #[test]
    fn a_failing_site_backs_off_and_a_success_resets_the_interval() {
        let recovered = Arc::new(AtomicBool::new(false));
        let current = Arc::clone(&recovered);
        let server = TestServer::new(move |_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/" if current.load(Ordering::SeqCst) => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>Root</title><p>rootvalue</p>",
            ),
            "/" => reply(500, "", "temporarily unavailable"),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let plan = write_plan(
            &directory,
            &format!(
                "[[site]]\nname = \"example\"\nseeds = [\"{}\"]\ninterval = \"1h\"\n",
                server.url("/")
            ),
        );
        let options = plan_options(&directory, &plan);
        // Every page of the site failed: the site itself is in trouble, so
        // the scheduler has to back off instead of waiting the interval.
        let error = crawl_plan(&options, server.client()).unwrap_err();
        assert!(error.contains("1 of 1 sites failed"), "{error}");
        assert!(!server.paths().is_empty());
        let state = Schedule::load(&options.index).unwrap();
        let site = state.get("example").unwrap();
        assert_eq!(site.consecutive_failures, 1);
        assert!(site.last_success.is_none());
        assert!(site.next_due >= site.last_attempt.unwrap() + 3_600);

        // The same site succeeds next time; the counter and the wait reset.
        recovered.store(true, Ordering::SeqCst);
        crawl_plan(&options, server.client()).unwrap();
        let state = Schedule::load(&options.index).unwrap();
        let site = state.get("example").unwrap();
        assert_eq!(site.consecutive_failures, 0);
        assert_eq!(site.next_due, site.last_success.unwrap() + 3_600);
        assert!(site.last_success.unwrap() >= site.last_attempt.unwrap());
    }

    #[test]
    fn a_planned_pass_prunes_only_inside_its_own_site() {
        let server = TestServer::new(|_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>Root</title><p>rootvalue</p>",
            ),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let plan = write_plan(
            &directory,
            &format!(
                "[[site]]\nname = \"example\"\nseeds = [\"{}\"]\ninterval = \"24h\"\n",
                server.url("/")
            ),
        );
        let mut options = plan_options(&directory, &plan);
        options.prune_missing = true;
        let inside = server.url("/gone").to_string();
        let outside = "https://other.example/gone".to_string();
        {
            let index = LocalIndex::open_for_write(&options.index).unwrap();
            for url in [&inside, &outside] {
                index
                    .add(&Page {
                        url,
                        title: "Gone",
                        body: "gonevalue",
                        lang: "en",
                        snippet: "",
                    })
                    .unwrap();
            }
            index.commit().unwrap();
        }
        crawl_plan(&options, server.client()).unwrap();
        let index = LocalIndex::open(&options.index).unwrap();
        assert!(
            !index.has_url(&inside),
            "an unvisited document of the site is a deletion"
        );
        assert!(
            index.has_url(&outside),
            "another site's documents are out of scope"
        );
    }

    #[test]
    fn a_planned_pass_applies_the_freshness_cutoff() {
        let server = TestServer::new(|_, path, base| match path {
            "/robots.txt" => reply(200, "", &format!("Sitemap: {base}/sitemap.xml\n")),
            "/sitemap.xml" => reply(
                200,
                "",
                &format!(
                    "<urlset><url><loc>{base}/a</loc></url><url><loc>{base}/b</loc></url></urlset>"
                ),
            ),
            "/" => reply(200, "Content-Type: text/html\r\n", "<title>Root</title>"),
            "/a" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>A</title><p>avalue</p>",
            ),
            "/b" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>B</title><p>bvalue</p>",
            ),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let plan = write_plan(
            &directory,
            &format!(
                "[[site]]\nname = \"example\"\nseeds = [\"{}\"]\ninterval = \"24h\"\nsitemaps = true\n",
                server.url("/")
            ),
        );
        let mut options = plan_options(&directory, &plan);
        options.due = true;
        options.max_pages = 10;
        crawl_plan(&options, server.client()).unwrap();
        {
            let index = LocalIndex::open(&options.index).unwrap();
            assert_eq!(index.document_count(), 3);
        }

        // Every page was indexed after this cutoff, so the plan refetches
        // nothing. A plan run without --due runs even though the site is not
        // due, which is how an operator asks for "check again now".
        options.due = false;
        options.since = Some(
            (chrono::Utc::now() - chrono::Duration::seconds(3_600))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        );
        let before = server.paths().len();
        crawl_plan(&options, server.client()).unwrap();
        let fresh: Vec<String> = server.paths()[before..]
            .iter()
            .filter(|path| path.as_str() == "/a" || path.as_str() == "/b")
            .cloned()
            .collect();
        assert!(fresh.is_empty(), "fresh pages were refetched: {fresh:?}");

        // Everything is older than this cutoff, so both pages are fetched
        // again: the cutoff has the same meaning as in a --seeds run.
        options.since = Some(
            (chrono::Utc::now() + chrono::Duration::seconds(3_600))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        );
        let before = server.paths().len();
        crawl_plan(&options, server.client()).unwrap();
        let stale: Vec<String> = server.paths()[before..]
            .iter()
            .filter(|path| path.as_str() == "/a" || path.as_str() == "/b")
            .cloned()
            .collect();
        assert_eq!(stale, ["/a", "/b"]);
    }

    #[test]
    fn plan_mode_rejects_ambiguous_flag_combinations() {
        let directory = tempfile::tempdir().unwrap();
        let client = mock_client("127.0.0.1:9".parse().unwrap(), "");
        let mut options = Options::defaults();
        options.index = directory.path().join("index");
        options.due = true;
        let error = crawl_with_client(&options, client.clone()).unwrap_err();
        assert!(error.contains("--due needs --plan"), "{error}");

        options.due = false;
        let seeds = directory.path().join("seeds.txt");
        std::fs::write(&seeds, "https://example.test/").unwrap();
        options.seeds = Some(seeds);
        let plan = write_plan(
            &directory,
            "[[site]]\nseeds = [\"https://example.test/\"]\ninterval = \"1h\"\n",
        );
        options.plan = Some(plan);
        let error = crawl_plan(&options, client.clone()).unwrap_err();
        assert!(error.contains("do not pass --seeds"), "{error}");

        options.seeds = None;
        // A plan that cannot be parsed fails before any site runs.
        let broken = write_plan(
            &directory,
            "[[site]]\nseeds = [\"https://example.test/\"]\ninterval = \"soon\"\n",
        );
        options.plan = Some(broken);
        let error = crawl_plan(&options, client).unwrap_err();
        assert!(error.contains("interval"), "{error}");
    }

    #[test]
    fn a_plan_refuses_an_index_another_crawler_is_writing() {
        let directory = tempfile::tempdir().unwrap();
        let plan = write_plan(
            &directory,
            "[[site]]\nname = \"example\"\nseeds = [\"https://example.test/\"]\ninterval = \"1h\"\n",
        );
        let options = plan_options(&directory, &plan);
        let held = LocalIndex::open_for_write(&options.index).unwrap();
        let error =
            crawl_plan(&options, mock_client("127.0.0.1:9".parse().unwrap(), "")).unwrap_err();
        assert!(error.contains("writer"), "{error}");
        // The lock conflict is not the site's fault: it must not be recorded
        // as a failure that pushes the next run out by an interval.
        assert!(
            Schedule::load(&options.index)
                .unwrap()
                .get("example")
                .is_none()
        );
        drop(held);
    }

    #[test]
    fn schedule_lines_report_due_and_waiting_sites() {
        let mut schedule = Schedule::default();
        schedule.record_success("fresh.example", 3_600, 1_000, 1_000);
        schedule.record_failure("broken.example", 600, 1_000, 1_000);
        let lines = schedule_lines(&schedule, 2_000);
        assert_eq!(lines.len(), 2);
        assert!(
            lines[0].starts_with("broken.example: interval 600s"),
            "{lines:?}"
        );
        assert!(lines[0].contains("failures 1"), "{lines:?}");
        assert!(lines[0].contains("due now"), "{lines:?}");
        assert!(
            lines[1].starts_with("fresh.example: interval 3600s"),
            "{lines:?}"
        );
        assert!(lines[1].contains("waiting"), "{lines:?}");
    }

    #[test]
    fn literal_private_seeds_never_open_a_connection() {
        let server = TestServer::new(|_, path, _| panic!("unexpected request: {path}"));
        let directory = tempfile::tempdir().unwrap();
        let seeds = directory.path().join("seeds.txt");
        std::fs::write(&seeds, format!("http://{}/", server.address)).unwrap();
        let mut options = Options::defaults();
        options.seeds = Some(seeds);
        options.index = directory.path().join("index");
        let error = crawl_with_client(&options, server.client()).unwrap_err();
        assert!(error.contains("not a public HTTP(S) URL"), "{error}");
        assert!(server.paths().is_empty());
    }

    #[test]
    fn recrawling_a_redirect_removes_its_old_index_entry() {
        let moved = Arc::new(AtomicBool::new(false));
        let current = Arc::clone(&moved);
        let server = TestServer::new(move |_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/old" if current.load(Ordering::SeqCst) => reply(302, "Location: /new\r\n", ""),
            "/old" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>Old</title><p>oldvalue</p>",
            ),
            "/new" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>New</title><p>newvalue</p>",
            ),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let seeds = directory.path().join("seeds.txt");
        std::fs::write(&seeds, server.url("/old").as_str()).unwrap();
        let mut options = Options::defaults();
        options.seeds = Some(seeds);
        options.index = directory.path().join("index");
        options.delay_ms = 0;
        options.workers = 1;
        crawl_with_client(&options, server.client()).unwrap();
        moved.store(true, Ordering::SeqCst);
        crawl_with_client(&options, server.client()).unwrap();
        let index = LocalIndex::open(&options.index).unwrap();
        assert_eq!(index.document_count(), 1);
        assert!(index.search("oldvalue", 5).unwrap().is_empty());
        assert_eq!(
            index.search("newvalue", 5).unwrap()[0].url,
            server.url("/new").as_str()
        );
    }

    #[test]
    fn crawl_follows_links_from_new_and_indexed_pages() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let url = format!("http://example.test:{}/", address.port());
        let directory = tempfile::tempdir().unwrap();
        let seeds = directory.path().join("seeds.txt");
        std::fs::write(&seeds, &url).unwrap();
        let mut cases = Vec::new();
        for name in ["fresh", "resumed"] {
            let mut options = Options::defaults();
            options.seeds = Some(seeds.clone());
            options.index = directory.path().join(name);
            options.workers = 1;
            options.delay_ms = 0;
            options.max_pages = 3;
            options.max_depth = 2;
            if name == "resumed" {
                let index = LocalIndex::open_for_write(&options.index).unwrap();
                index
                    .add(&Page {
                        url: &url,
                        title: "Root",
                        body: "Child",
                        lang: "en",
                        snippet: "",
                    })
                    .unwrap();
                index.commit().unwrap();
            }
            cases.push(options);
        }

        let server = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut request = String::new();
                if reader.read_line(&mut request).unwrap() == 0 {
                    break;
                }
                for header in reader.lines() {
                    if header.unwrap().is_empty() {
                        break;
                    }
                }
                let body = match request.split_whitespace().nth(1).unwrap() {
                    "/" => "<title>Root</title><a href='/child'>Child</a>",
                    "/child" => "<title>Child</title><a href='/grandchild'>Grandchild</a>",
                    "/grandchild" => "<title>Grandchild</title><p>The last page</p>",
                    _ => "",
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let results: Vec<_> = cases
            .iter()
            .map(|options| {
                crawl_with_client(options, mock_client(address, &options.contact))?;
                LocalIndex::open(&options.index).map(|index| index.document_count())
            })
            .collect();
        drop(TcpStream::connect(address).unwrap());
        server.join().unwrap();
        assert_eq!(results, vec![Ok(3), Ok(3)]);
    }

    #[test]
    fn crawl_obeys_robots_noindex_nofollow_and_announces_itself() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let seeds = directory.path().join("seeds.txt");
        std::fs::write(&seeds, format!("http://example.test:{}/", address.port())).unwrap();
        let mut options = Options::defaults();
        options.seeds = Some(seeds);
        options.index = directory.path().join("index");
        options.workers = 1;
        options.delay_ms = 0;
        options.max_pages = 20;
        options.max_depth = 3;
        options.contact = "ops@example.org".into();

        let requests: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let log = Arc::clone(&requests);
        let server = std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut request = String::new();
                if reader.read_line(&mut request).unwrap() == 0 {
                    break;
                }
                let path = request.split_whitespace().nth(1).unwrap().to_string();
                let mut agent = String::new();
                for header in reader.lines() {
                    let header = header.unwrap();
                    if header.is_empty() {
                        break;
                    }
                    if let Some(value) = header.to_lowercase().strip_prefix("user-agent:") {
                        agent = value.trim().to_string();
                    }
                }
                log.lock().unwrap().push((path.clone(), agent));
                let (kind, extra, body) = match path.as_str() {
                    "/robots.txt" => (
                        "text/plain",
                        "",
                        "User-agent: *\nDisallow: /private\n".to_string(),
                    ),
                    "/" => (
                        "text/html",
                        "",
                        "<title>Root</title><a href='/ok'>ok</a><a href='/private/secret'>p</a>\
                         <a href='/hidden'>h</a><a rel='nofollow' href='/nofollowed'>n</a>\
                         <a href='/header-noindex'>x</a>"
                            .to_string(),
                    ),
                    "/ok" => (
                        "text/html",
                        "",
                        "<title>Fine</title><p>fine page</p>".to_string(),
                    ),
                    "/hidden" => (
                        "text/html",
                        "",
                        "<meta name='robots' content='noindex'><title>Hidden</title>\
                         <a href='/after-hidden'>a</a>"
                            .to_string(),
                    ),
                    "/after-hidden" => (
                        "text/html",
                        "",
                        "<title>After</title><p>reachable through a noindex page</p>".to_string(),
                    ),
                    "/header-noindex" => (
                        "text/html",
                        "X-Robots-Tag: noindex\r\n",
                        "<title>Header</title><p>never indexed</p>".to_string(),
                    ),
                    _ => ("text/html", "", String::new()),
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });

        crawl_with_client(&options, mock_client(address, &options.contact)).unwrap();
        drop(TcpStream::connect(address).unwrap());
        server.join().unwrap();

        let index = LocalIndex::open(&options.index).unwrap();
        let mut found: Vec<String> = ["Root", "Fine", "After", "Hidden", "Header", "never"]
            .iter()
            .flat_map(|word| index.search(word, 5).unwrap())
            .map(|hit| hit.title)
            .collect();
        found.sort();
        found.dedup();
        assert_eq!(found, vec!["After", "Fine", "Root"], "indexed titles");

        let requests = requests.lock().unwrap();
        let paths: Vec<&str> = requests.iter().map(|(path, _)| path.as_str()).collect();
        assert!(
            !paths.contains(&"/private/secret"),
            "robots.txt ignored: {paths:?}"
        );
        assert!(
            !paths.contains(&"/nofollowed"),
            "rel=nofollow ignored: {paths:?}"
        );
        assert!(
            paths.contains(&"/after-hidden"),
            "links of a noindex page are followed"
        );
        for (path, agent) in requests.iter() {
            assert!(
                agent.starts_with("rustxng-index/") && agent.contains("ops@example.org"),
                "{path} was fetched as {agent:?}"
            );
        }
    }

    #[test]
    fn a_ready_host_is_served_before_a_cooling_crowded_one() {
        let state = Crawl::new();
        let now = schedule::unix_now();
        for page in 0..5 {
            push_entry(
                &state,
                &format!("https://busy.example/{page}"),
                0,
                CrawlSource::Link,
                None,
                now,
            );
        }
        push_entry(
            &state,
            "https://quiet.example/",
            0,
            CrawlSource::Link,
            None,
            now,
        );
        let busy = state
            .politeness
            .try_acquire("busy.example", now_ms())
            .unwrap();
        let (quiet, _permit) = state.claim(10).unwrap();
        assert_eq!(quiet.url, "https://quiet.example/");
        assert!(state.claim(10).is_none());
        drop(busy);
        let (first, _permit) = state.claim(10).unwrap();
        assert_eq!(first.url, "https://busy.example/0");
        assert!(state.claim(10).is_none());
        assert_eq!(state.queue.lock().unwrap().len(), 6);
    }

    #[test]
    fn ready_hosts_take_turns() {
        let state = Crawl::new();
        let now = schedule::unix_now();
        for page in 0..2 {
            push_entry(
                &state,
                &format!("https://a.example/{page}"),
                0,
                CrawlSource::Link,
                None,
                now,
            );
            push_entry(
                &state,
                &format!("https://b.example/{page}"),
                0,
                CrawlSource::Link,
                None,
                now,
            );
        }
        let mut queue = state.queue.lock().unwrap();
        let order: Vec<String> = (0..4).map(|_| queue.pop_ready(now).unwrap().url).collect();
        assert_eq!(
            order,
            [
                "https://a.example/0",
                "https://b.example/0",
                "https://a.example/1",
                "https://b.example/1"
            ]
        );
        assert!(queue.pop_ready(now).is_none());
        for url in &order {
            queue.mark_visited(url);
        }
        assert_eq!(queue.len(), 0);
    }

    #[test]
    fn a_truncated_crawl_checkpoints_and_resume_finishes_it() {
        let server = TestServer::new(|_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>Root</title><a href='/a'>a</a><a href='/b'>b</a><a href='/c'>c</a>",
            ),
            "/a" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>A</title><p>avalue</p>",
            ),
            "/b" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>B</title><p>bvalue</p>",
            ),
            "/c" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>C</title><p>cvalue</p>",
            ),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let mut options = crawl_options(&directory, server.url("/").as_str());
        options.max_pages = 1;
        crawl_with_client(&options, server.client()).unwrap();
        let checkpoint_path = options.index.join(FRONTIER_CHECKPOINT_FILE);
        assert!(
            checkpoint_path.is_file(),
            "the truncated run saved a checkpoint"
        );
        let checkpoint: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&checkpoint_path).unwrap()).unwrap();
        let mut pending: Vec<_> = checkpoint["ready"]
            .as_array()
            .unwrap()
            .iter()
            .chain(checkpoint["delayed"].as_array().unwrap())
            .map(|entry| entry["url"].as_str().unwrap())
            .collect();
        pending.sort_unstable();
        assert_eq!(
            pending,
            [
                server.url("/a").as_str(),
                server.url("/b").as_str(),
                server.url("/c").as_str()
            ]
        );
        assert_eq!(
            LocalIndex::open(&options.index).unwrap().urls().unwrap(),
            [server.url("/").as_str()]
        );
        assert_eq!(
            UrlMetaStore::load(&options.index)
                .unwrap()
                .entries()
                .count(),
            1
        );
        options.max_pages = 10;
        options.resume = true;
        crawl_with_client(&options, server.client()).unwrap();
        assert_eq!(
            LocalIndex::open(&options.index).unwrap().urls().unwrap(),
            ["/", "/a", "/b", "/c"].map(|path| server.url(path).to_string()),
        );
        assert!(!checkpoint_path.exists());
    }

    #[test]
    fn a_304_keeps_the_document_and_updates_the_metadata() {
        let sent_validators: Arc<Mutex<Vec<bool>>> = Arc::default();
        let log = Arc::clone(&sent_validators);
        let server = TestServer::with_headers(move |_, path, _, headers| {
            if path == "/robots.txt" {
                return reply(200, "", "");
            }
            let conditional = headers.contains_key("if-none-match");
            log.lock().unwrap().push(conditional);
            if conditional {
                reply(304, "ETag: \"v1\"\r\n", "")
            } else {
                html_with_etag("<title>Stable</title><p>stablevalue</p>")
            }
        });
        let directory = tempfile::tempdir().unwrap();
        let url = server.url("/page").to_string();
        let mut options = crawl_options(&directory, &url);
        options.max_depth = 0;
        crawl_with_client(&options, server.client()).unwrap();
        let first_indexed_at = LocalIndex::open(&options.index)
            .unwrap()
            .indexed_at(&url)
            .unwrap();
        let summary = crawl_with_client(&options, server.client()).unwrap();
        assert_eq!(*sent_validators.lock().unwrap(), [false, true]);
        assert_eq!(summary.indexed, 0);
        assert_eq!(summary.checked, 1);
        let index = LocalIndex::open(&options.index).unwrap();
        assert_eq!(index.indexed_at(&url).unwrap(), first_indexed_at);
        let meta = UrlMetaStore::load(&options.index).unwrap();
        let entry = meta.get(&url).unwrap();
        assert_eq!(entry.check_count, 2);
        assert_eq!(entry.unchanged_streak, 1);
        assert_eq!(entry.etag.as_deref(), Some("\"v1\""));

        for replacement in [None, Some("Outdated replacement")] {
            let index = LocalIndex::open_for_write(&options.index).unwrap();
            if let Some(title) = replacement {
                index
                    .upsert_page(&Page {
                        url: &url,
                        title,
                        body: "outdatedvalue",
                        lang: "en",
                        snippet: "",
                    })
                    .unwrap();
            } else {
                index.delete_url(&url).unwrap();
            }
            drop(index);
            let summary = crawl_with_client(&options, server.client()).unwrap();
            assert_eq!(summary.indexed, 1);
            let meta = UrlMetaStore::load(&options.index).unwrap();
            assert_eq!(
                LocalIndex::open(&options.index)
                    .unwrap()
                    .content_hash(&url)
                    .unwrap(),
                Some(meta.get(&url).unwrap().content_hash),
            );
        }
        assert_eq!(
            *sent_validators.lock().unwrap(),
            [false, true, false, false]
        );
    }

    fn html_with_etag(body: &str) -> String {
        reply(200, "ETag: \"v1\"\r\nContent-Type: text/html\r\n", body)
    }

    #[test]
    fn the_storage_budget_stops_the_crawl_cleanly() {
        let server = TestServer::new(|_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>Root</title><a href='/a'>a</a><a href='/b'>b</a>",
            ),
            "/a" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>A</title><p>avalue</p>",
            ),
            "/b" => reply(
                200,
                "Content-Type: text/html\r\n",
                "<title>B</title><p>bvalue</p>",
            ),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let mut options = crawl_options(&directory, server.url("/").as_str());
        // Any written index is larger than one byte.
        options.max_index_bytes = Some(1);
        let summary = crawl_with_client(&options, server.client()).unwrap();
        assert_eq!(
            summary.indexed, 0,
            "the existing index already exceeds the budget"
        );
        assert!(options.index.join(FRONTIER_CHECKPOINT_FILE).is_file());

        let mut options = crawl_options(&directory, server.url("/").as_str());
        options.index = directory.path().join("index-evict");
        let seed = server.url("/a").to_string();
        let index = LocalIndex::open_for_write(&options.index).unwrap();
        index
            .upsert_page(&Page {
                url: &seed,
                title: "A",
                body: "avalue",
                lang: "en",
                snippet: "",
            })
            .unwrap();
        drop(index);
        let mut meta = UrlMetaStore::default();
        meta.record_check(
            &seed,
            1,
            42,
            None,
            None,
            false,
            None,
            &AdaptivePolicy::default(),
        );
        meta.save(&options.index).unwrap();

        options.max_index_bytes = Some(1);
        options.evict_on_budget = true;
        let summary = crawl_with_client(&options, server.client()).unwrap();
        assert_eq!(summary.indexed, 0);
        assert!(summary.budget_exhausted);
        assert!(options.index.join(FRONTIER_CHECKPOINT_FILE).is_file());
        assert!(!LocalIndex::open(&options.index).unwrap().has_url(&seed));
        assert!(
            UrlMetaStore::load(&options.index)
                .unwrap()
                .get(&seed)
                .is_none()
        );
        assert!(server.paths().is_empty());
    }
    #[test]
    fn prune_recrawl_reads_links_from_a_root_with_validators() {
        let validator_seen = Arc::new(AtomicBool::new(false));
        let sent = Arc::clone(&validator_seen);
        let server = TestServer::with_headers(move |_, path, _, headers| match path {
            "/robots.txt" => reply(200, "", ""),
            "/" if headers.contains_key("if-none-match") => {
                sent.store(true, Ordering::SeqCst);
                reply(304, "", "")
            }
            "/" => html_with_etag("<title>Root</title><a href='/child'>Child</a>"),
            "/child" => html_with_etag("<title>Child</title><p>childvalue</p>"),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let mut options = crawl_options(&directory, server.url("/").as_str());
        crawl_with_client(&options, server.client()).unwrap();
        options.prune_missing = true;
        let before = server.paths().len();
        let summary = crawl_with_client(&options, server.client()).unwrap();
        assert_eq!(summary.indexed, 0);
        assert_eq!(summary.checked, 2);
        assert_eq!(server.paths()[before..], ["/robots.txt", "/", "/child"]);
        assert!(!validator_seen.load(Ordering::SeqCst));
        assert_eq!(
            LocalIndex::open(&options.index).unwrap().urls().unwrap(),
            [server.url("/").as_str(), server.url("/child").as_str()]
        );
    }

    #[test]
    fn exhausted_backoffs_keep_unvisited_descendants() {
        for code in [429, 503] {
            let overloaded = Arc::new(AtomicBool::new(false));
            let active = Arc::clone(&overloaded);
            let server = TestServer::new(move |_, path, _| match path {
                "/robots.txt" => reply(200, "", ""),
                "/parent" if active.load(Ordering::SeqCst) => reply(code, "Retry-After: 0\r\n", ""),
                "/parent" => html_with_etag("<title>Parent</title><a href='/child'>child</a>"),
                "/child" => html_with_etag("<title>Child</title><p>childvalue</p>"),
                _ => panic!("unexpected request: {path}"),
            });
            let directory = tempfile::tempdir().unwrap();
            let mut options = crawl_options(&directory, server.url("/parent").as_str());
            crawl_with_client(&options, server.client()).unwrap();
            overloaded.store(true, Ordering::SeqCst);
            options.prune_missing = true;
            options.max_retries = 0;
            let summary = crawl_with_client(&options, server.client()).unwrap();
            assert_eq!(summary.failed, 1, "{code}");
            assert_eq!(summary.backoffs, 1, "{code}");
            assert_eq!(
                LocalIndex::open(&options.index).unwrap().urls().unwrap(),
                [
                    server.url("/child").as_str(),
                    server.url("/parent").as_str()
                ],
            );
        }
    }

    #[test]
    fn a_retry_reuses_its_host_quota_and_backs_off_once() {
        let attempts = Arc::new(AtomicUsize::new(0));
        let requests = Arc::clone(&attempts);
        let server = TestServer::new(move |_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/" if requests.fetch_add(1, Ordering::SeqCst) == 0 => {
                reply(429, "Retry-After: 0\r\n", "")
            }
            "/" => html_with_etag("<title>Recovered</title><p>recoveredvalue</p>"),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let mut options = crawl_options(&directory, server.url("/").as_str());
        options.max_per_host = 1;
        options.max_retries = 1;
        let summary = crawl_with_client(&options, server.client()).unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert_eq!(
            (summary.indexed, summary.failed, summary.backoffs),
            (1, 0, 1)
        );

        let state = Crawl::new();
        let target = server.url("/");
        let host = target.host_str().unwrap();
        let requested = schedule::unix_now();
        assert!(push_entry(
            &state,
            target.as_str(),
            0,
            CrawlSource::Seed,
            None,
            requested
        ));
        let (entry, permit) = state.claim(1).unwrap();
        state.back_off(host, Duration::ZERO);
        drop(permit);
        retry_entry(&state, entry, true);
        assert!(state.politeness.is_host_available(host, now_ms() + 1_500));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !state.politeness.is_host_available(host, now_ms()) {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        state
            .request(
                &server.client(),
                target.clone(),
                Duration::ZERO,
                Resource::Page,
            )
            .unwrap();
        let after = now_ms();
        state.back_off(host, Duration::ZERO);
        assert!(state.politeness.is_host_available(host, after + 1_500));
    }

    #[test]
    fn unchanged_canonical_content_removes_and_completes_only_the_alias() {
        let server = TestServer::new(|_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/alias" => html_with_etag(
                "<link rel='canonical' href='/canonical'><title>Same</title><p>samevalue</p><a href='/canonical'></a>",
            ),
            "/canonical" => html_with_etag("<title>Same</title><p>samevalue</p>"),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let canonical = server.url("/canonical").to_string();
        let alias = server.url("/alias").to_string();
        let options = crawl_options(&directory, &canonical);
        crawl_with_client(&options, server.client()).unwrap();
        let index = LocalIndex::open_for_write(&options.index).unwrap();
        index
            .upsert_page(&Page {
                url: &alias,
                title: "Old alias",
                body: "oldvalue",
                lang: "en",
                snippet: "",
            })
            .unwrap();
        drop(index);

        std::fs::write(options.seeds.as_ref().unwrap(), &alias).unwrap();
        let before = server.paths().len();
        let summary = crawl_with_client(&options, server.client()).unwrap();
        assert_eq!(summary.indexed, 0);
        assert_eq!(summary.checked, 2);
        assert_eq!(
            server.paths()[before..],
            ["/robots.txt", "/alias", "/canonical"]
        );
        assert_eq!(
            LocalIndex::open(&options.index).unwrap().urls().unwrap(),
            [canonical]
        );
        assert!(!options.index.join(FRONTIER_CHECKPOINT_FILE).exists());
    }

    #[test]
    fn writer_keeps_the_frontier_and_metadata_pending_until_commit() {
        let server = TestServer::new(|_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/" => html_with_etag("<title>Root</title><p>durablevalue</p>"),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let url = server.url("/").to_string();
        let options = crawl_options(&directory, &url);
        let index = LocalIndex::open_for_write(&options.index).unwrap();
        let mut state = Crawl::new();
        state
            .configure(&options, std::slice::from_ref(&url))
            .unwrap();
        assert!(push_entry(
            &state,
            &url,
            0,
            CrawlSource::Seed,
            None,
            schedule::unix_now()
        ));
        let (_entry, _permit) = state.claim(1).unwrap();
        state.submitted.store(1, Ordering::SeqCst);
        let fetch = fetch(&server.client(), &url, 0, 0, &state, Duration::ZERO);
        let mut writer = CrawlWriter::default();
        writer
            .stage(
                Some(&index),
                &state,
                IndexUpdate {
                    url: url.clone(),
                    fetch,
                },
            )
            .unwrap();
        assert!(writer.commit(None, &state).is_err());
        save_checkpoints(&state, &options.index, false).unwrap();
        assert!(
            !PriorityFrontier::load_checkpoint(state.checkpoint_path.as_ref().unwrap())
                .unwrap()
                .is_visited(&url)
        );
        assert!(
            UrlMetaStore::load(&options.index)
                .unwrap()
                .get(&url)
                .is_none()
        );
        assert!(!index.has_url(&url));

        writer.commit(Some(&index), &state).unwrap();
        save_checkpoints(&state, &options.index, false).unwrap();
        assert!(
            PriorityFrontier::load_checkpoint(state.checkpoint_path.as_ref().unwrap())
                .unwrap()
                .is_visited(&url)
        );
        assert_eq!(
            index.content_hash(&url).unwrap(),
            UrlMetaStore::load(&options.index)
                .unwrap()
                .get(&url)
                .map(|meta| meta.content_hash)
        );
    }

    #[test]
    fn checkpoint_and_metadata_save_errors_fail_the_crawl() {
        let directory = tempfile::tempdir().unwrap();
        let options = crawl_options(&directory, "https://example.test/");
        drop(LocalIndex::open_for_write(&options.index).unwrap());
        let checkpoint = options.index.join(FRONTIER_CHECKPOINT_FILE);
        std::fs::create_dir(&checkpoint).unwrap();
        let client = mock_client("127.0.0.1:9".parse().unwrap(), "");
        let error = crawl_with_client(&options, client.clone()).unwrap_err();
        assert!(error.contains("save checkpoint"), "{error}");
        std::fs::remove_dir(&checkpoint).unwrap();

        let server = TestServer::new(|_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/" => reply(
                200,
                &format!("ETag: {}\r\nContent-Type: text/html\r\n", "x".repeat(8193)),
                "<title>Root</title>",
            ),
            _ => panic!("unexpected request: {path}"),
        });
        std::fs::write(options.seeds.as_ref().unwrap(), server.url("/").as_str()).unwrap();
        let error = crawl_with_client(&options, server.client()).unwrap_err();
        assert!(error.contains("save url metadata"), "{error}");
        assert!(
            !PriorityFrontier::load_checkpoint(&checkpoint)
                .unwrap()
                .is_visited(server.url("/").as_str())
        );
    }

    #[test]
    fn plan_checkpoints_are_per_site_and_retired_after_resume() {
        let server = TestServer::new(|_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/one" => html_with_etag("<title>One</title><a href='/child'>Child</a>"),
            "/two" => html_with_etag("<title>Two</title><p>twovalue</p>"),
            "/child" => html_with_etag("<title>Child</title><p>childvalue</p>"),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let plan = write_plan(&directory, &two_site_plan(&server, "max_pages = 1\n"));
        let mut options = plan_options(&directory, &plan);
        crawl_plan(&options, server.client()).unwrap();
        let files = plan_checkpoints(&options.index);
        assert_eq!(files.len(), 1);
        assert_eq!(
            PriorityFrontier::load_checkpoint(&files[0]).unwrap().len(),
            1
        );
        assert!(
            !LocalIndex::open(&options.index)
                .unwrap()
                .has_url(server.url("/child").as_str())
        );
        write_plan(&directory, &two_site_plan(&server, "max_pages = 10\n"));
        options.resume = true;
        let before = server.paths().len();
        crawl_plan(&options, server.client()).unwrap();
        assert_eq!(
            server.paths()[before..],
            ["/robots.txt", "/child", "/robots.txt", "/two"]
        );
        assert!(plan_checkpoints(&options.index).is_empty());
        assert_eq!(
            LocalIndex::open(&options.index).unwrap().urls().unwrap(),
            ["/child", "/one", "/two"].map(|path| server.url(path).to_string())
        );
    }

    fn two_site_plan(server: &TestServer, first_options: &str) -> String {
        format!(
            r#"[[site]]
name = "one"
seeds = ["{}"]
interval = "24h"
{first_options}
[[site]]
name = "two"
seeds = ["{}"]
interval = "24h"
"#,
            server.url("/one"),
            server.url("/two"),
        )
    }

    fn plan_checkpoints(index: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(index)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("crawl-frontier-"))
            })
            .collect()
    }

    #[test]
    fn plan_dry_run_leaves_no_index_or_schedule_and_skips_eviction() {
        let server = TestServer::new(|_, path, _| match path {
            "/robots.txt" => reply(200, "", ""),
            "/one" | "/two" => html_with_etag(&format!("<title>{path}</title>")),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let plan = write_plan(&directory, &two_site_plan(&server, ""));
        let mut options = plan_options(&directory, &plan);
        options.prune_missing = true;
        options.dry_run = true;
        options.evict_on_budget = true;
        options.max_index_bytes = Some(1);
        crawl_plan(&options, server.client()).unwrap();
        assert!(!options.index.exists());
        options.dry_run = false;
        options.max_index_bytes = None;
        options.evict_on_budget = false;
        options.prune_missing = false;
        crawl_plan(&options, server.client()).unwrap();
        let snapshot = || {
            let files = std::fs::read_dir(&options.index).unwrap();
            files
                .map(|entry| {
                    let path = entry.unwrap().path();
                    (
                        path.file_name().unwrap().to_owned(),
                        std::fs::read(path).unwrap(),
                    )
                })
                .collect::<HashMap<_, _>>()
        };
        let before = snapshot();
        let dry = Options {
            prune_missing: true,
            dry_run: true,
            evict_on_budget: true,
            max_index_bytes: Some(1),
            ..options.clone()
        };
        crawl_plan(&dry, server.client()).unwrap();
        assert_eq!(snapshot(), before);
    }

    #[cfg(unix)]
    #[test]
    fn interrupted_plan_child() {
        let Ok(address) = std::env::var("RUSTXNG_TEST_INTERRUPT_ADDRESS") else {
            return;
        };
        install_interrupt_hook().unwrap();
        let directory = PathBuf::from(std::env::var_os("RUSTXNG_TEST_INTERRUPT_ROOT").unwrap());
        let options = Options {
            plan: Some(directory.join("crawl-plan.toml")),
            index: directory.join("index"),
            delay_ms: 30_000,
            workers: 2,
            prune_missing: true,
            ..Options::defaults()
        };
        crawl_plan(&options, mock_client(address.parse().unwrap(), "")).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn signals_preserve_index_and_checkpoint_without_advancing_the_plan() {
        use std::process::{Command, Stdio};

        for signal in ["-INT", "-TERM"] {
            let server = TestServer::new(|_, path, _| match path {
                "/robots.txt" => reply(200, "", ""),
                "/one" | "/two" => html_with_etag(&format!("<title>{path}</title>")),
                _ => panic!("unexpected request: {path}"),
            });
            let directory = tempfile::tempdir().unwrap();
            let plan = write_plan(&directory, &two_site_plan(&server, ""));
            let options = plan_options(&directory, &plan);
            let old = server.url("/old").to_string();
            let index = LocalIndex::open_for_write(&options.index).unwrap();
            index
                .upsert_page(&Page {
                    url: &old,
                    title: "Old",
                    body: "oldvalue",
                    lang: "en",
                    snippet: "",
                })
                .unwrap();
            drop(index);

            let mut process = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "tests::interrupted_plan_child", "--nocapture"])
                .env("RUSTXNG_TEST_INTERRUPT_ADDRESS", server.address.to_string())
                .env("RUSTXNG_TEST_INTERRUPT_ROOT", directory.path())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while server.paths().is_empty() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if server.paths().is_empty() {
                let _ = process.kill();
                let output = process.wait_with_output().unwrap();
                panic!("crawler did not start: {output:?}");
            }
            assert!(
                Command::new("kill")
                    .args([signal, &process.id().to_string()])
                    .status()
                    .unwrap()
                    .success()
            );
            let deadline = Instant::now() + Duration::from_secs(3);
            while process.try_wait().unwrap().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            if process.try_wait().unwrap().is_none() {
                process.kill().unwrap();
            }
            let output = process.wait_with_output().unwrap();
            assert!(output.status.success(), "{output:?}");
            assert!(
                String::from_utf8_lossy(&output.stdout)
                    .contains("interrupted: index committed, checkpoints saved")
            );
            assert_eq!(server.paths(), ["/robots.txt"]);
            assert!(!options.index.join(schedule::SCHEDULE_FILE).exists());
            assert_eq!(
                LocalIndex::open(&options.index).unwrap().urls().unwrap(),
                [old]
            );
            let files = plan_checkpoints(&options.index);
            assert_eq!(files.len(), 1);
            let mut frontier = PriorityFrontier::load_checkpoint(&files[0]).unwrap();
            let entry = frontier.pop_ready(schedule::unix_now()).unwrap();
            assert_eq!(entry.url, server.url("/one").as_str());
            assert_eq!(entry.retries, 0);
        }
    }
    #[test]
    fn auto_sitemaps_keep_hints_and_work_with_since_and_sitemaps() {
        let server = TestServer::new(|_, path, base| match path {
            "/robots.txt" => reply(200, "", &format!("Sitemap: {base}/sitemap.xml\n")),
            "/sitemap.xml" => reply(
                200,
                "",
                &format!(
                    "<urlset><url><loc>{base}/low</loc><priority>0.1</priority></url><url><loc>{base}/low</loc></url><url><loc>{base}/high</loc><priority>0.9</priority><changefreq>hourly</changefreq></url></urlset>",
                ),
            ),
            "/" | "/low" | "/high" => {
                html_with_etag(&format!("<title>{path}</title><p>content {path}</p>"))
            }
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let mut options = crawl_options(&directory, server.url("/").as_str());
        options.auto_sitemaps = true;
        options.use_sitemaps = true;
        options.max_pages = 2;
        options.since = Some("1970-01-01T00:00:00Z".into());
        crawl_with_client(&options, server.client()).unwrap();
        assert_eq!(
            server
                .paths()
                .iter()
                .filter(|path| *path == "/sitemap.xml")
                .count(),
            1
        );
        let index = LocalIndex::open(&options.index).unwrap();
        assert_eq!(
            index.urls().unwrap(),
            [server.url("/").as_str(), server.url("/high").as_str()]
        );
        assert!(
            UrlMetaStore::load(&options.index)
                .unwrap()
                .get(server.url("/high").as_str())
                .is_some()
        );
        drop(index);

        options.use_sitemaps = false;
        let before = server.paths().len();
        crawl_with_client(&options, server.client()).unwrap();
        assert!(!server.paths()[before..].contains(&"/high".to_string()));
        assert!(
            LocalIndex::open(&options.index)
                .unwrap()
                .has_url(server.url("/low").as_str())
        );
    }

    #[test]
    fn plan_treats_unchanged_checks_as_site_success() {
        let server = TestServer::with_headers(|_, path, _, headers| match path {
            "/robots.txt" => reply(200, "", ""),
            "/stable" if headers.contains_key("if-none-match") => reply(304, "", ""),
            "/stable" => html_with_etag("<title>Stable</title><p>stablevalue</p>"),
            "/busy" => reply(503, "Retry-After: 0\r\n", ""),
            _ => panic!("unexpected request: {path}"),
        });
        let directory = tempfile::tempdir().unwrap();
        let plan = write_plan(
            &directory,
            &format!(
                "[[site]]\nname = \"example\"\nseeds = [\"{}\", \"{}\"]\ninterval = \"24h\"\n",
                server.url("/stable"),
                server.url("/busy"),
            ),
        );
        let mut options = plan_options(&directory, &plan);
        options.max_depth = 0;
        options.max_retries = 0;
        crawl_plan(&options, server.client()).unwrap();
        crawl_plan(&options, server.client()).unwrap();
        let schedule = Schedule::load(&options.index).unwrap();
        assert_eq!(schedule.get("example").unwrap().consecutive_failures, 0);
        let meta = UrlMetaStore::load(&options.index).unwrap();
        assert_eq!(
            meta.get(server.url("/stable").as_str())
                .unwrap()
                .unchanged_streak,
            1
        );
    }
}
