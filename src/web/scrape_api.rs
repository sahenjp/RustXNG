//! `/scrape`: one page as agent-ready output in a single call.
//!
//! `/extract` answers with structured records only and `/map` with URLs
//! only; `/scrape` returns the formats an agent actually reads — the page's
//! main text, semantic chunks of it, its same-origin links, its structured
//! records, the served markup and a content fingerprint — all derived from
//! one fetch and one parse. `POST /scrape` runs the same pipeline over a
//! small batch of URLs. `max_tokens` bounds the serialised answer exactly.
//!
//! Pages are read through the shared checked page reader: destinations are
//! validated (no private addresses, no unvalidated redirects), robots.txt is
//! honoured and the body is size-bounded. The limiter applies like every
//! other fetch route.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use futures::stream::FuturesUnordered;
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

use super::AppState;
use super::extract_api::{error, flag_enabled, url_argument};
use super::limiter::ClientAddr;
use crate::budget::{TokenBudget, Tokenizer};
use crate::content::{ContentChunk, chunk_markdown};
use crate::extract::{MAX_RECORDS, Record};
use crate::fetch::{AcceptLanguage, PageCache, PageReader};
use crate::research::{MAX_TOKENS, MIN_TOKENS};

/// Characters of `markdown` (and `raw`) when the caller does not ask for a
/// number — the same default MCP `read_page` uses.
const DEFAULT_CHARS: usize = 4_000;
/// Most characters `max_chars` may ask for — the `read_page` cap.
const MAX_CHARS: usize = 20_000;
/// Most URLs one `POST /scrape` accepts: a batch is bounded work.
const MAX_BATCH_URLS: usize = 16;
/// Pages of one batch fetched at the same time, like the renderer pool.
const BATCH_CONCURRENCY: usize = 4;
/// Whole-batch budget: the cost of one request must not grow with its URL
/// count, the same reason `/research` runs under a deadline.
const BATCH_DEADLINE: Duration = Duration::from_secs(60);
const DEFAULT_CHUNK_TOKENS: usize = 512;
const DEFAULT_CHUNK_OVERLAP: usize = 64;
/// Text each page keeps under a token budget before whole pages are dropped.
const PAGE_FLOOR_CHARS: usize = 200;

/// An output format `/scrape` derives from the fetched document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    /// The main content as Markdown (`content::main_markdown`).
    Markdown,
    /// Same-origin links (`crawl::page_links`).
    Links,
    /// Structured records (`extract::records_from_document`).
    Records,
    /// The served markup, capped at `max_chars`.
    Raw,
    /// Semantic chunks of the Markdown (`content::chunk_markdown`).
    Chunks,
}

impl Format {
    fn named(name: &str) -> Option<Self> {
        match name {
            "markdown" => Some(Self::Markdown),
            "links" => Some(Self::Links),
            "records" => Some(Self::Records),
            "raw" => Some(Self::Raw),
            "chunks" => Some(Self::Chunks),
            _ => None,
        }
    }
}

/// The requested formats, deduplicated, in the order the caller named them.
/// `markdown` is the default: it is the one format every caller wants. An
/// unknown name is an error naming the bad value, not a silent skip.
pub(crate) fn formats<'a>(names: impl Iterator<Item = &'a str>) -> Result<Vec<Format>, String> {
    let mut formats = Vec::new();
    for name in names {
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let Some(format) = Format::named(name) else {
            return Err(format!(
                "unknown format {name:?} (expected markdown, links, records, raw or chunks)"
            ));
        };
        if !formats.contains(&format) {
            formats.push(format);
        }
    }
    if formats.is_empty() {
        formats.push(Format::Markdown);
    }
    Ok(formats)
}

/// How a page's Markdown is split into chunks.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Chunking {
    tokens: usize,
    overlap: usize,
    tokenizer: Tokenizer,
}

impl Chunking {
    /// Omitted sizes take the defaults; others are clamped to the bounds.
    pub(crate) fn new(tokens: Option<usize>, overlap: Option<usize>, tokenizer: Tokenizer) -> Self {
        Self {
            tokens: tokens.unwrap_or(DEFAULT_CHUNK_TOKENS).clamp(64, 4_096),
            overlap: overlap.unwrap_or(DEFAULT_CHUNK_OVERLAP).min(512),
            tokenizer,
        }
    }

    pub(crate) fn split(self, markdown: &str) -> Vec<ContentChunk> {
        chunk_markdown(markdown, self.tokens, self.overlap, self.tokenizer)
    }
}

/// What a PDF's extracted text yields for `/scrape` and `/crawl`.
pub(crate) struct PdfContent {
    pub(crate) markdown: String,
    pub(crate) truncated: bool,
    pub(crate) chunks: Option<Vec<ContentChunk>>,
    /// Fingerprint of the whole text, before `max_chars` cut it.
    pub(crate) fingerprint: String,
}

impl PdfContent {
    /// Extracts and derives off the async workers; chunking counts tokens.
    pub(crate) async fn extract(
        bytes: Vec<u8>,
        max_chars: usize,
        chunking: Option<Chunking>,
    ) -> Result<Self, String> {
        let text = crate::fetch::pdf::extract(bytes, usize::MAX).await?;
        tokio::task::spawn_blocking(move || {
            let markdown = crate::content::truncate(&text, max_chars);
            Self {
                truncated: text.chars().count() > max_chars,
                chunks: chunking.map(|chunking| chunking.split(&markdown)),
                fingerprint: format!("{:016x}", crate::crawl::content_fingerprint(&text)),
                markdown,
            }
        })
        .await
        // A join error can carry the panic payload; keep it out of the answer.
        .map_err(|_| "the page could not be processed".to_string())
    }
}

/// What to derive from each scraped page.
#[derive(Debug, Clone)]
pub(crate) struct ScrapeOptions {
    pub(crate) formats: Vec<Format>,
    pub(crate) max_chars: usize,
    pub(crate) include_fingerprint: bool,
    pub(crate) chunking: Chunking,
}

impl ScrapeOptions {
    fn wants(&self, format: Format) -> bool {
        self.formats.contains(&format)
    }
}

/// Parses `tokenizer` and `max_tokens`; an empty tokenizer is `cl100k_base`.
///
/// Without `max_tokens` the tokenizer only counts chunks and the budget is
/// unlimited.
pub(crate) fn token_budget(
    tokenizer: Option<&str>,
    max_tokens: Option<usize>,
) -> Result<(Tokenizer, TokenBudget), String> {
    if max_tokens.is_some_and(|max| !(MIN_TOKENS..=MAX_TOKENS).contains(&max)) {
        return Err(format!(
            "max_tokens must be between {MIN_TOKENS} and {MAX_TOKENS}"
        ));
    }
    let name = match tokenizer.map(str::trim) {
        None | Some("") => "cl100k_base",
        Some(name) => name,
    };
    let budget = TokenBudget::parse(name, max_tokens.unwrap_or(MAX_TOKENS))?;
    let tokenizer = budget
        .info()
        .map_or(Tokenizer::Cl100kBase, |info| info.tokenizer);
    Ok((
        tokenizer,
        max_tokens.map_or_else(TokenBudget::default, |_| budget),
    ))
}

/// When the body that `reader` just returned for `url` left its origin.
///
/// Only an unconditional read (`cacheable`) can have been answered from the
/// page cache, and then its entry is still fresh; any other read is current.
pub(crate) fn fetched_at(
    reader: &PageReader,
    url: &str,
    language: &AcceptLanguage,
    cacheable: bool,
) -> String {
    let cached = reqwest::Url::parse(url)
        .ok()
        .filter(|_| cacheable)
        .and_then(|url| {
            let key = PageCache::key(&url, language.as_str());
            reader.page_cache().lookup(&key, true)
        });
    match cached {
        Some((page, _)) => crate::evidence::normalize_timestamp(&page.fetched_at),
        None => crate::evidence::now_rfc3339(),
    }
}

/// The largest value in `low..=high` that `render` accepts, with its output.
///
/// Token counts are not strictly monotonic, so only accepted renderings are
/// ever returned.
pub(crate) fn largest_fit<R>(
    low: usize,
    high: usize,
    mut render: impl FnMut(usize) -> Result<Option<R>, String>,
) -> Result<Option<(usize, R)>, String> {
    let Some(mut best) = render(low)?.map(|output| (low, output)) else {
        return Ok(None);
    };
    let mut high = high.max(low) + 1;
    while best.0 + 1 < high {
        let middle = best.0 + (high - best.0) / 2;
        match render(middle)? {
            Some(output) => best = (middle, output),
            None => high = middle,
        }
    }
    Ok(Some(best))
}

/// The parts of a page that a token budget may shorten.
pub(crate) struct PageParts<'a> {
    pub(crate) markdown: Option<&'a mut String>,
    pub(crate) raw: Option<&'a mut String>,
    pub(crate) chunks: Option<&'a mut Vec<ContentChunk>>,
    pub(crate) links: Option<&'a mut Vec<String>>,
    pub(crate) records: Option<&'a mut Vec<Record>>,
    pub(crate) truncated: &'a mut bool,
}

fn record_chars(record: &Record) -> usize {
    let fields = record.fields.iter();
    let fields: usize = fields
        .map(|(key, value)| (key.chars().chain(value.chars())).count())
        .sum();
    fields + record.path.chars().count()
}

/// Keeps the leading items that together hold at most `max` characters.
fn keep_items<T>(items: &mut Vec<T>, max: usize, chars: impl Fn(&T) -> usize) -> bool {
    let mut total = 0;
    let fitting = items.iter().take_while(|item| {
        total += chars(item).max(1);
        total <= max
    });
    let kept = fitting.count();
    let cut = kept < items.len();
    items.truncate(kept);
    cut
}

impl PageParts<'_> {
    /// The smallest `max` at which [`Self::keep`] cuts nothing.
    fn extent(self) -> usize {
        let chars = |text: &String| text.chars().count();
        [
            self.markdown.map(|text| chars(text)),
            self.raw.map(|text| chars(text)),
            self.chunks
                .map(|chunks| chunks.last().map_or(0, |chunk| chunk.char_end)),
            self.links
                .map(|links| links.iter().map(|link| chars(link).max(1)).sum()),
            self.records
                .map(|records| records.iter().map(|r| record_chars(r).max(1)).sum()),
        ]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(0)
    }

    /// Holds every part to `max` characters, so each covers the same lead.
    fn keep(mut self, max: usize, chunking: Chunking) {
        let mut cut = false;
        if let Some(markdown) = self.markdown
            && markdown.chars().count() > max
        {
            *markdown = crate::content::truncate_markdown(markdown, max);
            // The cut may move fences and drop a partial line, so offsets into
            // the longer Markdown no longer hold.
            if let Some(chunks) = self.chunks.take() {
                *chunks = chunking.split(markdown);
            }
            cut = true;
        }
        if let Some(raw) = self.raw
            && let Some((end, _)) = raw.char_indices().nth(max)
        {
            raw.truncate(end);
            cut = true;
        }
        if let Some(chunks) = self.chunks {
            let kept = chunks.partition_point(|chunk| chunk.char_start < max);
            cut |= kept < chunks.len();
            chunks.truncate(kept);
            // Overlap lets more than the last chunk cross the limit.
            for chunk in chunks.iter_mut().filter(|chunk| chunk.char_end > max) {
                chunk.text = chunk.text.chars().take(max - chunk.char_start).collect();
                chunk.char_end = max;
                chunk.token_count = chunking.tokenizer.count(&chunk.text);
                cut = true;
            }
        }
        if let Some(links) = self.links {
            cut |= keep_items(links, max, |link| link.chars().count());
        }
        if let Some(records) = self.records {
            cut |= keep_items(records, max, record_chars);
        }
        *self.truncated |= cut;
    }
}

/// A page entry that can be shortened to fit a token budget.
pub(crate) trait BudgetedPage: Clone {
    fn parts(&mut self) -> PageParts<'_>;
    /// Drops descriptive metadata, keeping identity, status and content.
    fn drop_metadata(&mut self);
}

/// Builds the report around as much of `pages` as the budget allows.
///
/// Text, chunks, links and records shrink together first; trailing pages go
/// next, down to `min_pages`. `envelope` receives the kept pages and whether
/// the budget cut anything. Shortened Markdown is chunked again by `chunking`.
pub(crate) fn fit_pages<P: BudgetedPage, R: Serialize>(
    mut pages: Vec<P>,
    min_pages: usize,
    budget: TokenBudget,
    chunking: Chunking,
    envelope: impl Fn(Vec<P>, bool) -> R,
) -> Result<R, String> {
    if budget.info().is_none() {
        return Ok(envelope(pages, false));
    }
    let fitting = |report: R| -> Result<Option<R>, String> {
        let fits = budget.fits(&report, usize::MAX, usize::MAX)?;
        Ok(fits.then_some(report))
    };
    if let Some(report) = fitting(envelope(pages.clone(), false))? {
        return Ok(report);
    }
    let extent = pages.iter_mut().map(|page| page.parts().extent()).max();
    let extent = extent.unwrap_or(0);
    let render = |count: usize, max_chars: usize, bare: bool| {
        let mut kept = pages[..count].to_vec();
        for page in &mut kept {
            if bare {
                page.drop_metadata();
            }
            page.parts().keep(max_chars, chunking);
        }
        fitting(envelope(kept, true))
    };
    if !pages.is_empty() {
        let counted = largest_fit(1, pages.len(), |count| {
            render(count, PAGE_FLOOR_CHARS, false)
        })?;
        let count = counted.map_or(1, |(count, _)| count);
        for bare in [false, true] {
            let fitted = largest_fit(0, extent, |max_chars| render(count, max_chars, bare))?;
            if let Some((_, report)) = fitted {
                return Ok(report);
            }
        }
    }
    if min_pages == 0
        && let Some(report) = render(0, 0, true)?
    {
        return Ok(report);
    }
    Err("max_tokens is too small for the URL and its required fields".into())
}

/// Answers with the fitted report, built off the async workers.
pub(crate) async fn budgeted_response<P, R>(
    pages: Vec<P>,
    min_pages: usize,
    budget: TokenBudget,
    chunking: Chunking,
    envelope: impl Fn(Vec<P>, bool) -> R + Send + 'static,
) -> Response
where
    P: BudgetedPage + Send + 'static,
    R: Serialize + 'static,
{
    if budget.info().is_none() {
        return Json(envelope(pages, false)).into_response();
    }
    let fitted = tokio::task::spawn_blocking(move || {
        let report = fit_pages(pages, min_pages, budget, chunking, envelope)?;
        // The budget counts this representation, so send exactly it.
        serde_json::to_value(report).map_err(|error| error.to_string())
    })
    .await;
    match fitted {
        Ok(Ok(report)) => Json(report).into_response(),
        Ok(Err(message)) => error(StatusCode::BAD_REQUEST, &message),
        Err(_) => error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "the response could not be prepared",
        ),
    }
}

/// Schema of [`ContentChunk`], which does not describe itself.
fn chunks_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "array",
        "items": {
            "type": "object",
            "required": [
                "id", "index", "heading_path", "kind", "text",
                "char_start", "char_end", "token_count"
            ],
            "properties": {
                "id": { "type": "string" },
                "index": { "type": "integer", "minimum": 0 },
                "heading_path": { "type": "array", "items": { "type": "string" } },
                "kind": { "type": "string", "enum": ["Prose", "Code", "Table", "List", "Mixed"] },
                "text": { "type": "string" },
                "char_start": { "type": "integer", "minimum": 0 },
                "char_end": { "type": "integer", "minimum": 0 },
                "token_count": { "type": "integer", "minimum": 0 }
            }
        }
    })
}

/// What one URL produced. Only the requested fields are serialised, so the
/// answer carries exactly what the caller asked for — and on failure only
/// `status` and `error`, never a half-filled record.
#[derive(Debug, Clone, Default, Serialize, JsonSchema)]
pub struct ScrapeResult {
    pub url: String,
    /// `ok` when the page was fetched and parsed, `error` otherwise.
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Machine-readable class of `error` (robots/ssrf/timeout/upstream/
    /// redirect/body/fetch) — for retry-or-drop decisions without parsing
    /// the message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<&'static str>,
    /// Seconds the site's numeric `Retry-After` hint asked for — an agent
    /// can schedule its retry without parsing the message text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_secs: Option<u64>,
    pub elapsed_ms: u64,
    /// The `markdown` or `raw` text hit `max_chars`, or a token budget cut
    /// something.
    pub truncated: bool,
    /// `max_tokens` shortened this answer; absent otherwise.
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated_by_budget: bool,
    /// When the body was fetched or last revalidated (RFC 3339 UTC); older
    /// than the request when the page cache answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<String>,
    /// `<title>` or `og:title` of the served page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// `meta[name=description]` or `og:description` of the served page.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `link[rel=canonical]` resolved against the served URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical: Option<String>,
    /// The page's lead image (`og:image` or the social variants),
    /// resolved against the served URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// The page's `<html lang>` value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// `pdf` when the served body was a document rather than markup — the
    /// metadata/links fields are then empty by nature, not by failure.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_type: Option<&'static str>,
    /// `Last-Modified` of the final response, when the server sent one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    /// `ETag` of the final response — feed it back for conditional
    /// re-fetching later.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// `sha256:` hex of the body the pipeline consumed (decoded markup,
    /// raw PDF bytes) — unlike `fingerprint` it catches changes anywhere
    /// in what was served, not only in the readable text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// Declared author (`meta[name=author]` and friends).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Declared publication time (`article:published_time` and friends).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
    /// Declared modification time (`article:modified_time` and friends).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<String>,
    /// Syndication feeds the page advertises (`link[rel=alternate]` with an
    /// RSS/Atom/JSON-Feed type), resolved against the served URL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feeds: Option<Vec<String>>,
    /// Indexing restrictions the page asks for, merged from
    /// `<meta name=robots>` and `X-Robots-Tag` (e.g. `"noindex,nofollow"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub robots: Option<String>,
    /// `link[rel=alternate][hreflang]` language variants, resolved against
    /// the served URL — the page's declared translations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alternates: Option<std::collections::BTreeMap<String, String>>,
    /// `rel=next`/`rel=prev` from the `Link:` response header, resolved
    /// against the served URL — docs series and paginated APIs advertise
    /// their neighbours there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prev: Option<String>,
    /// Redirect hops followed to reach `url`; absent when the request was
    /// served directly. Part of the answer's provenance.
    #[serde(skip_serializing_if = "no_redirects")]
    pub redirects: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub links: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub records: Option<Vec<Record>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
    /// Semantic chunks of the Markdown cut at `max_chars`; `char_start` and
    /// `char_end` are Unicode character offsets into it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(schema_with = "chunks_schema")]
    pub chunks: Option<Vec<ContentChunk>>,
    /// `content_fingerprint` of the full readable text as 16 lowercase hex
    /// digits: stable across serialisation and `max_chars`, easy to store.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
}

pub(crate) fn is_false(flag: &bool) -> bool {
    !flag
}

/// `redirects` stays out of the answer when the page was served directly.
fn no_redirects(hops: &u16) -> bool {
    *hops == 0
}

impl ScrapeResult {
    /// A result for a URL that could not be scraped: batches report it per
    /// entry instead of failing the whole request.
    fn failed(url: &str, message: String, started: Instant) -> Self {
        let error_kind = Some(crate::crawl::error_kind(&message));
        let retry_after_secs = crate::crawl::retry_after_secs(&message);
        Self {
            url: url.to_string(),
            status: "error",
            error: Some(message),
            error_kind,
            retry_after_secs,
            elapsed_ms: started.elapsed().as_millis() as u64,
            ..Self::default()
        }
    }
}

impl BudgetedPage for ScrapeResult {
    fn parts(&mut self) -> PageParts<'_> {
        PageParts {
            markdown: self.markdown.as_mut(),
            raw: self.raw.as_mut(),
            chunks: self.chunks.as_mut(),
            links: self.links.as_mut(),
            records: self.records.as_mut(),
            truncated: &mut self.truncated,
        }
    }

    fn drop_metadata(&mut self) {
        let full = std::mem::take(self);
        *self = Self {
            url: full.url,
            status: full.status,
            error_kind: full.error_kind,
            retry_after_secs: full.retry_after_secs,
            elapsed_ms: full.elapsed_ms,
            truncated: true,
            fetched_at: full.fetched_at,
            redirects: full.redirects,
            markdown: full.markdown,
            links: full.links,
            records: full.records,
            raw: full.raw,
            chunks: full.chunks,
            ..Self::default()
        };
    }
}

/// Fetch `url` once and derive every requested format from the one parsed
/// document. Errors land in the result so a bad URL cannot sink a batch.
/// Shared with the MCP `scrape_page` tool: it runs the same pipeline under
/// that session's page reader and URL policy.
pub(crate) async fn scrape_one(
    reader: &PageReader,
    url: &str,
    options: &ScrapeOptions,
    language: &AcceptLanguage,
    conditional: &crate::fetch::ConditionalHeaders,
) -> ScrapeResult {
    let started = Instant::now();
    // A `<meta http-equiv=refresh>` may soft-redirect the page once — like
    // an HTTP redirect it is followed, re-checked end to end, and folded
    // into `redirects`. The caller's validators describe the first
    // document only, so they never ride the follow-up fetch.
    let mut url = url.to_string();
    let mut conditional = conditional.clone();
    let mut meta_followed = false;
    let mut total_hops = 0u16;
    loop {
        // The answer is labelled with the URL the page was finally served
        // from and its links resolve against it — redirects would
        // otherwise misattribute content to the requested address and
        // mis-resolve every relative href.
        let (served, final_url, hops) =
            match reader.served_resolved(&url, language, &conditional).await {
                Ok(served) => served,
                Err(message) => return ScrapeResult::failed(&url, message, started),
            };
        total_hops = total_hops.saturating_add(hops);
        let fetched_at = fetched_at(reader, &url, language, conditional.is_unconditional());
        // The caller's validators still hold — no body was served to parse.
        // (`fetch` itself rejects a 304 it never sent validators for, so a
        // `NotModified` reaching this arm is always an authorised answer.)
        if let crate::fetch::ServedBody::NotModified {
            last_modified,
            etag,
        } = served
        {
            return ScrapeResult {
                url: final_url,
                status: "not_modified",
                elapsed_ms: started.elapsed().as_millis() as u64,
                fetched_at: Some(fetched_at),
                last_modified,
                etag,
                redirects: total_hops,
                ..ScrapeResult::default()
            };
        }
        if let crate::fetch::ServedBody::Pdf {
            bytes,
            last_modified,
            etag,
        } = served
        {
            // A PDF has no markup to parse: the `markdown` field carries the
            // extracted text, and formats that need markup stay absent.
            let digest = crate::crawl::body_digest(&bytes);
            let chunking = options.wants(Format::Chunks).then_some(options.chunking);
            return match PdfContent::extract(bytes, options.max_chars, chunking).await {
                Ok(content) => ScrapeResult {
                    url: final_url,
                    status: "ok",
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    truncated: content.truncated,
                    fetched_at: Some(fetched_at),
                    media_type: Some("pdf"),
                    last_modified,
                    etag,
                    digest: Some(digest),
                    redirects: total_hops,
                    chunks: content.chunks,
                    markdown: options.wants(Format::Markdown).then_some(content.markdown),
                    fingerprint: options.include_fingerprint.then_some(content.fingerprint),
                    ..ScrapeResult::default()
                },
                Err(message) => ScrapeResult::failed(&final_url, message, started),
            };
        }
        let crate::fetch::ServedBody::Markup {
            body,
            x_robots_tag,
            last_modified,
            etag,
            link_header,
        } = served
        else {
            unreachable!("non-PDF bodies are markup")
        };
        // Digest the body as consumed (decoded, post-render) so a caller
        // can spot any upstream change, not only readable-text churn.
        let digest = crate::crawl::body_digest(body.as_bytes());
        // RFC 8288 `Link:` targets resolve against the request URI — the
        // served URL — never the page's declared `<base href>`.
        let (next, prev) = link_header
            .as_deref()
            .zip(url::Url::parse(&final_url).ok())
            .map(|(header, base)| crate::content::pagination_links(header, &base))
            .unwrap_or_default();
        let owned_url = final_url.clone();
        let options = options.clone();
        // Parsing several MiB of markup is CPU work; like the reader's own text
        // extraction it runs off the async workers, which matters when a batch
        // scrapes several pages at once.
        let derived = tokio::task::spawn_blocking(move || {
            let document = scraper::Html::parse_document(&body);
            // Metadata and links resolve against the URL the page was served
            // from — or the `<base href>` it declares — so a redirect cannot
            // mislabel canonicals or relative hrefs.
            let base = crate::content::document_base(&document, &owned_url);
            let refresh = crate::content::meta_refresh_target(&document, base.as_ref());
            let mut result = ScrapeResult {
                url: owned_url,
                status: "ok",
                fetched_at: Some(fetched_at),
                title: crate::content::page_title(&document),
                description: crate::content::meta_description(&document),
                canonical: crate::content::canonical_url(&document, base.as_ref()),
                image: crate::content::lead_image(&document, base.as_ref()),
                language: crate::content::page_language(&document),
                last_modified,
                etag,
                digest: Some(digest),
                author: crate::content::page_author(&document),
                published: crate::content::page_published(&document),
                modified: crate::content::page_modified(&document),
                feeds: {
                    let feeds = crate::content::feed_links(&document, base.as_ref());
                    (!feeds.is_empty()).then_some(feeds)
                },
                robots: {
                    let mut directives =
                        crate::crawl::meta_directives(&document, crate::crawl::WEB_AGENT);
                    if let Some(value) = x_robots_tag.as_deref() {
                        directives.merge(crate::crawl::header_directives(
                            value,
                            crate::crawl::WEB_AGENT,
                        ));
                    }
                    directives.label()
                },
                alternates: {
                    let alternates = crate::content::language_alternates(&document, base.as_ref());
                    (!alternates.is_empty()).then_some(alternates)
                },
                next,
                prev,
                redirects: total_hops,
                ..ScrapeResult::default()
            };
            // The fingerprint hashes the *whole* readable text, so it is stable
            // across `max_chars` choices and two pages cannot collide by sharing
            // a prefix; the markdown field is then capped separately.
            if options.include_fingerprint {
                let full = crate::content::main_text_limited(&document, usize::MAX);
                result.fingerprint =
                    Some(format!("{:016x}", crate::crawl::content_fingerprint(&full)));
            }
            if options.wants(Format::Markdown) || options.wants(Format::Chunks) {
                let full = crate::content::main_markdown(&document, base.as_ref(), usize::MAX);
                result.truncated |= full.chars().count() > options.max_chars;
                let capped = crate::content::truncate_markdown(&full, options.max_chars);
                if options.wants(Format::Chunks) {
                    result.chunks = Some(options.chunking.split(&capped));
                }
                result.markdown = options.wants(Format::Markdown).then_some(capped);
            }
            for format in &options.formats {
                match format {
                    Format::Markdown | Format::Chunks => {}
                    Format::Links => {
                        // `body` only returns for a parseable URL, so the None
                        // arm here is an empty list, never a panic.
                        result.links = Some(
                            base.as_ref()
                                .map(|base| {
                                    crate::crawl::page_links_limited(
                                        &document,
                                        base,
                                        crate::crawl::MAX_PAGE_LINKS,
                                    )
                                })
                                .unwrap_or_default(),
                        );
                    }
                    Format::Records => {
                        result.records = Some(crate::extract::records_from_document(
                            &result.url,
                            &document,
                            MAX_RECORDS,
                        ));
                    }
                    Format::Raw => {
                        result.truncated |= body.chars().count() > options.max_chars;
                        result.raw = Some(crate::content::truncate(&body, options.max_chars));
                    }
                }
            }
            (result, refresh)
        })
        .await;
        match derived {
            Ok((mut result, refresh)) => {
                // One meta-refresh hop, counting like an HTTP redirect. A
                // same-URL target would just re-fetch this page — treated as
                // served instead of looping.
                if !meta_followed
                    && let Some(target) = refresh
                    && target != final_url
                {
                    meta_followed = true;
                    url = target;
                    conditional = crate::fetch::ConditionalHeaders::NONE;
                    total_hops += 1;
                    continue;
                }
                result.redirects = total_hops;
                result.elapsed_ms = started.elapsed().as_millis() as u64;
                return result;
            }
            Err(_join) => {
                return ScrapeResult::failed(
                    &final_url,
                    // A join error can carry the panic payload — do not let
                    // internal details leak into the client-visible error.
                    "the page could not be processed".to_string(),
                    started,
                );
            }
        }
    }
}

/// The URL argument as an absolute http(s) URL, or the message behind the
/// 400 both `/map` and `/extract` answer when `url` is missing, blank or of
/// another scheme.
pub(crate) fn scrape_url(url: &Option<String>) -> Result<String, &'static str> {
    let Some(url) = url_argument(url) else {
        return Err("url is required and must be an absolute http(s) URL");
    };
    match reqwest::Url::parse(&url) {
        Ok(parsed) if matches!(parsed.scheme(), "http" | "https") => Ok(url),
        _ => Err("url is required and must be an absolute http(s) URL"),
    }
}

/// Query parameters of `GET /scrape`.
#[derive(Debug, Deserialize)]
pub struct ScrapeParams {
    pub url: Option<String>,
    /// Comma-separated output formats; `markdown` when absent.
    pub formats: Option<String>,
    /// Most characters of `markdown`/`raw`; clamped to `MAX_CHARS`.
    pub max_chars: Option<usize>,
    /// Flag: present and not an explicit off value enables `fingerprint`.
    pub include_fingerprint: Option<String>,
    /// Explicit Accept-Language preference for the upstream fetch.
    pub accept_language: Option<String>,
    /// Conditional re-fetch: `If-Modified-Since` validator.
    pub if_modified_since: Option<String>,
    /// Conditional re-fetch: `If-None-Match` validator.
    pub if_none_match: Option<String>,
    /// Target tokens per chunk, clamped to 64-4096; default 512.
    pub chunk_tokens: Option<usize>,
    /// Tokens repeated between neighbouring chunks, at most 512; default 64.
    pub chunk_overlap: Option<usize>,
    /// `cl100k_base` (default) or `o200k_base`.
    pub tokenizer: Option<String>,
    /// Bound of the serialised JSON answer, 256-64000.
    pub max_tokens: Option<usize>,
}

/// `GET /scrape`: one page as agent-ready output.
pub async fn scrape(
    State(state): State<AppState>,
    Query(params): Query<ScrapeParams>,
    peer: ClientAddr,
    headers: HeaderMap,
) -> Response {
    let url = match scrape_url(&params.url) {
        Ok(url) => url,
        Err(message) => return error(StatusCode::BAD_REQUEST, message),
    };
    if let Some(response) = super::handlers::limiter_response(
        &state,
        "json",
        state.limiter.check(peer.0, &headers, "json"),
    ) {
        return response;
    }
    let formats = match formats(params.formats.as_deref().unwrap_or_default().split(',')) {
        Ok(formats) => formats,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let (tokenizer, budget) = match token_budget(params.tokenizer.as_deref(), params.max_tokens) {
        Ok(parsed) => parsed,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let language = match crate::fetch::AcceptLanguage::parse(
        params.accept_language.as_deref().unwrap_or_default(),
    ) {
        Ok(language) => language,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let conditional = match crate::fetch::ConditionalHeaders::parse(
        params.if_modified_since.as_deref(),
        params.if_none_match.as_deref(),
    ) {
        Ok(conditional) => conditional,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let options = ScrapeOptions {
        formats,
        max_chars: params
            .max_chars
            .unwrap_or(DEFAULT_CHARS)
            .clamp(1, MAX_CHARS),
        include_fingerprint: flag_enabled(&params.include_fingerprint),
        chunking: Chunking::new(params.chunk_tokens, params.chunk_overlap, tokenizer),
    };
    let result = scrape_one(
        &state.searcher.page_reader,
        &url,
        &options,
        &language,
        &conditional,
    )
    .await;
    if result.status == "ok" || result.status == "not_modified" {
        budgeted_response(vec![result], 1, budget, options.chunking, single_result).await
    } else {
        (
            StatusCode::BAD_GATEWAY,
            Json(serde_json::json!({
                "error": result
                    .error
                    .as_deref()
                    .unwrap_or("the page could not be scraped"),
                "error_kind": result.error_kind,
            })),
        )
            .into_response()
    }
}

/// The one page of a single scrape, flagged when the budget cut it.
pub(crate) fn single_result(pages: Vec<ScrapeResult>, cut: bool) -> ScrapeResult {
    let page = pages.into_iter().next().unwrap_or_default();
    ScrapeResult {
        truncated: page.truncated || cut,
        truncated_by_budget: cut,
        ..page
    }
}

/// JSON body of `POST /scrape`.
#[derive(Debug, Deserialize)]
pub struct BatchRequest {
    /// Absolute http(s) URLs to scrape: 1 to `MAX_BATCH_URLS`. `default` so
    /// a missing field is the same 400 as an empty list.
    #[serde(default)]
    pub urls: Vec<String>,
    /// Output formats; `["markdown"]` when absent.
    #[serde(default)]
    pub formats: Vec<String>,
    /// Most characters of `markdown`/`raw` per page.
    #[serde(default)]
    pub max_chars: Option<usize>,
    /// Include the content fingerprint of each page.
    #[serde(default)]
    pub include_fingerprint: bool,
    /// Explicit Accept-Language preference for every fetch in the batch.
    #[serde(default)]
    pub accept_language: String,
    /// Conditional re-fetch: `If-Modified-Since` for every URL in the batch.
    #[serde(default)]
    pub if_modified_since: Option<String>,
    /// Conditional re-fetch: `If-None-Match` for every URL in the batch.
    #[serde(default)]
    pub if_none_match: Option<String>,
    /// Target tokens per chunk, clamped to 64-4096; default 512.
    #[serde(default)]
    pub chunk_tokens: Option<usize>,
    /// Tokens repeated between neighbouring chunks, at most 512; default 64.
    #[serde(default)]
    pub chunk_overlap: Option<usize>,
    /// `cl100k_base` (default) or `o200k_base`.
    #[serde(default)]
    pub tokenizer: Option<String>,
    /// Bound of the whole serialised answer, 256-64000.
    #[serde(default)]
    pub max_tokens: Option<usize>,
}

/// The `POST /scrape` answer: one entry per requested URL, in request order.
#[derive(Debug, Serialize)]
pub struct BatchReport {
    pub results: Vec<ScrapeResult>,
    /// `max_tokens` shortened entries or dropped trailing ones; absent
    /// otherwise.
    #[serde(skip_serializing_if = "is_false")]
    pub truncated_by_budget: bool,
    /// Wall time for the whole batch — parity with `CrawlReport`.
    pub elapsed_ms: u64,
}

/// `POST /scrape`: the same pipeline over a small batch of URLs.
///
/// One failing URL must not sink the batch — its entry carries
/// `status: "error"` and the reason — but the batch as a whole stays
/// bounded: at most `BATCH_CONCURRENCY` pages in flight and a
/// `BATCH_DEADLINE` budget. Entries the deadline interrupts are reported
/// as errors rather than silently dropped.
pub async fn scrape_batch(
    State(state): State<AppState>,
    peer: ClientAddr,
    headers: HeaderMap,
    body: Result<Json<BatchRequest>, JsonRejection>,
) -> Response {
    let started = Instant::now();
    let request = match body {
        Ok(Json(request)) => request,
        Err(rejection) => {
            // A field of the wrong type is as invalid as one out of range.
            let status = match rejection.status() {
                StatusCode::UNPROCESSABLE_ENTITY => StatusCode::BAD_REQUEST,
                status => status,
            };
            return error(status, &rejection.body_text());
        }
    };
    if request.urls.is_empty() {
        return error(
            StatusCode::BAD_REQUEST,
            "urls is required: a non-empty list of absolute http(s) URLs",
        );
    }
    if request.urls.len() > MAX_BATCH_URLS {
        return error(
            StatusCode::BAD_REQUEST,
            &format!("at most {MAX_BATCH_URLS} urls per request"),
        );
    }
    // One limiter check per request, like the other fetch routes: the batch
    // is one caller action even though it touches several pages.
    if let Some(response) = super::handlers::limiter_response(
        &state,
        "json",
        state.limiter.check(peer.0, &headers, "json"),
    ) {
        return response;
    }
    // Elements may carry a comma-separated list too — the same spelling
    // `GET ?formats=a,b` accepts — so a client need not care which wire
    // shape it chose.
    let formats = match formats(request.formats.iter().flat_map(|f| f.split(','))) {
        Ok(formats) => formats,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let (tokenizer, budget) = match token_budget(request.tokenizer.as_deref(), request.max_tokens) {
        Ok(parsed) => parsed,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let options = ScrapeOptions {
        formats,
        max_chars: request
            .max_chars
            .unwrap_or(DEFAULT_CHARS)
            .clamp(1, MAX_CHARS),
        include_fingerprint: request.include_fingerprint,
        chunking: Chunking::new(request.chunk_tokens, request.chunk_overlap, tokenizer),
    };
    let language = match crate::fetch::AcceptLanguage::parse(&request.accept_language) {
        Ok(language) => language,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    let conditional = match crate::fetch::ConditionalHeaders::parse(
        request.if_modified_since.as_deref(),
        request.if_none_match.as_deref(),
    ) {
        Ok(conditional) => conditional,
        Err(message) => return error(StatusCode::BAD_REQUEST, &message),
    };
    // One fetch per distinct URL: `canonical` maps each slot to the index
    // of the URL's first occurrence, so a repeated entry shares the fetch.
    let mut first_of: std::collections::HashMap<String, usize> =
        std::collections::HashMap::with_capacity(request.urls.len());
    let canonical: Vec<usize> = request
        .urls
        .iter()
        .enumerate()
        .map(|(index, url)| *first_of.entry(url.trim().to_string()).or_insert(index))
        .collect();
    let semaphore = Arc::new(tokio::sync::Semaphore::new(BATCH_CONCURRENCY));
    let mut pending = FuturesUnordered::new();
    for (index, url) in request.urls.iter().enumerate() {
        if canonical[index] != index {
            continue;
        }
        let reader = state.searcher.page_reader.clone();
        let semaphore = semaphore.clone();
        let options = options.clone();
        let language = language.clone();
        let conditional = conditional.clone();
        let url = url.trim().to_string();
        pending.push(async move {
            // The URL check the GET applies runs here too: an invalid entry
            // is a caller error (`validation`), never a fetch — and so the
            // semaphore is not spent on it either.
            if let Err(message) = scrape_url(&Some(url.clone())) {
                return (
                    index,
                    ScrapeResult::failed(&url, message.to_string(), Instant::now()),
                );
            }
            // The permit lives inside the held `Result` until the scrape is
            // done; a closed semaphore cannot happen and would only mean the
            // bound is not enforced, never a panic.
            let permit = semaphore.acquire_owned().await;
            let result = scrape_one(&reader, &url, &options, &language, &conditional).await;
            drop(permit);
            (index, result)
        });
    }
    let mut slots: Vec<Option<ScrapeResult>> = vec![None; request.urls.len()];
    let collect = async {
        while let Some((index, result)) = pending.next().await {
            slots[index] = Some(result);
        }
    };
    let _ = tokio::time::timeout(BATCH_DEADLINE, collect).await;
    // A deadline expiry drops the futures still waiting in `pending`; their
    // slots stay None and are reported as errors below. Repeated URLs take
    // the result their first occurrence fetched.
    drop(pending);
    let results = request
        .urls
        .iter()
        .enumerate()
        .map(|(index, url)| match slots[canonical[index]].clone() {
            Some(result) => result,
            None => ScrapeResult::failed(
                // Report the URL as it was fetched — trimmed — and no
                // elapsed time: a slot the deadline dropped never ran.
                url.trim(),
                format!(
                    "the batch did not finish within {}s",
                    BATCH_DEADLINE.as_secs()
                ),
                Instant::now(),
            ),
        })
        .collect();
    let elapsed_ms = started.elapsed().as_millis() as u64;
    budgeted_response(results, 0, budget, options.chunking, move |results, cut| {
        BatchReport {
            results,
            truncated_by_budget: cut,
            elapsed_ms,
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_default_to_markdown_and_reject_unknown_names() {
        assert_eq!(formats("".split(',')).unwrap(), [Format::Markdown]);
        assert_eq!(
            formats("markdown,links,records,raw,chunks".split(',')).unwrap(),
            [
                Format::Markdown,
                Format::Links,
                Format::Records,
                Format::Raw,
                Format::Chunks
            ]
        );
        // Whitespace and repeats collapse to one entry.
        assert_eq!(
            formats(" links , links ".split(',')).unwrap(),
            [Format::Links]
        );
        let message = formats("markdown,wat".split(',')).unwrap_err();
        assert!(message.contains("\"wat\""), "{message}");
    }

    #[test]
    fn include_fingerprint_is_a_flag() {
        assert!(!flag_enabled(&None));
        assert!(flag_enabled(&Some(String::new())));
        assert!(flag_enabled(&Some("1".into())));
        assert!(flag_enabled(&Some("true".into())));
        for off in ["0", "false", "no", "off", " FALSE "] {
            assert!(!flag_enabled(&Some(off.into())), "{off}");
        }
    }

    #[test]
    fn the_url_must_be_absolute_http() {
        for bad in [
            None,
            Some(String::new()),
            Some("   ".to_string()),
            Some("ftp://example.com/x".to_string()),
            Some("not a url".to_string()),
            Some("/relative/path".to_string()),
        ] {
            let Err(message) = scrape_url(&bad) else {
                panic!("{bad:?} must be rejected");
            };
            assert!(message.contains("http(s)"), "{bad:?}");
        }
        assert_eq!(
            scrape_url(&Some("  https://example.com/a  ".to_string())).ok(),
            Some("https://example.com/a".to_string())
        );
    }

    #[test]
    fn a_result_carries_only_the_requested_formats() {
        let result = ScrapeResult {
            url: "https://example.com/".into(),
            status: "ok",
            elapsed_ms: 3,
            title: Some("Example".into()),
            markdown: Some("readable text".into()),
            fingerprint: Some("0123456789abcdef".into()),
            ..ScrapeResult::default()
        };
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(value["status"], "ok");
        assert_eq!(value["markdown"], "readable text");
        assert_eq!(value["fingerprint"], "0123456789abcdef");
        for absent in [
            "links",
            "records",
            "raw",
            "chunks",
            "error",
            "fetched_at",
            "truncated_by_budget",
        ] {
            assert!(value.get(absent).is_none(), "{absent} must be skipped");
        }
    }
}
