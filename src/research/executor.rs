//! Runs the research stages over the instance's own search, page reading,
//! extraction and site mapping.
//!
//! All page access goes through [`PageReader`], so destination checks,
//! robots.txt and body limits apply exactly as on `/scrape` and `/map`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use futures::stream::{FuturesUnordered, StreamExt};
use scraper::Html;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use url::Url;

use super::budget::{WireJson, report_json};
use super::planner::{self, LLMClient};
use super::{
    CancelToken, EventSink, ResearchBudget, ResearchEvent, ResearchOptions, ResearchReport,
    ResearchSource, StageState,
};
use crate::aggregator::{SearchRequest, SearchResponse, Searcher};
use crate::content::truncate;
use crate::evidence::{
    EvidenceBundle, MAX_DOCUMENT_CHARS, SourceDocument, SourceTimestamps, build_evidence_bundle,
    char_prefix, now_rfc3339, verify_inline_citations,
};
use crate::fetch::{AcceptLanguage, ConditionalHeaders, PageReader, ServedBody};
use crate::query::Query;
use crate::settings::SearchMode;

/// Rank constant of reciprocal rank fusion.
const FUSION_K: f64 = 60.0;
/// Results taken per query; deeper runs may take more to fill their sources.
const RESULTS_PER_QUERY: usize = 5;
const MAX_RESULTS_PER_QUERY: usize = 20;
/// Pages read at once, matching the page reader's own permits.
const READ_CONCURRENCY: usize = 4;
/// Leading sources inspected for follow-up queries.
const FOLLOW_UP_SOURCES: usize = 10;
/// Structured records kept per page and per report.
const MAX_PAGE_RECORDS: usize = 8;
const MAX_REPORT_RECORDS: usize = 100;
/// Sites mapped in the last stage and URLs reported per site.
const MAX_MAPPED_SITES: usize = 2;
const MAX_MAPPED_URLS: usize = 10;
/// URLs read per map: one sitemap holds many, and picking relevant pages
/// needs more than the first few. A larger number would fetch more sitemaps.
const MAP_SCAN_URLS: usize = 50;
const MAP_TIMEOUT: Duration = Duration::from_secs(15);
/// Pages crawled from the mapped sites.
const MAX_CRAWLED_PAGES: usize = 3;
/// Same-origin links remembered per read page as crawl candidates.
const MAX_PAGE_LINKS: usize = 200;
const MAX_QUOTES: usize = 20;
static FINALIZATION_SLOTS: Semaphore = Semaphore::const_new(4);
const EXCERPT_CHARS: usize = 240;

/// Runs one research request and returns everything it gathered.
///
/// Budget exhaustion and cancellation end the run early but never fail it.
pub async fn execute(
    searcher: &Searcher,
    options: &ResearchOptions,
    cancel: CancelToken,
    events: EventSink,
) -> ResearchReport {
    execute_with_progress(searcher, options, cancel, events, report_json)
        .await
        .0
}

/// Like [`execute`], fitting the token budget to the JSON `wire` renders, and
/// also telling whether the run gathered anything before trimming.
pub(crate) async fn execute_with_progress(
    searcher: &Searcher,
    options: &ResearchOptions,
    cancel: CancelToken,
    events: EventSink,
    wire: WireJson,
) -> (ResearchReport, bool) {
    let budget = Arc::new(ResearchBudget::new(options, cancel).with_wire(wire));
    let local_only = searcher.settings.search.default_mode() == SearchMode::LocalOnly;
    let settings = &searcher.settings.research;
    let llm = (!local_only && settings.enabled && !settings.api_key.is_empty())
        .then(|| {
            LLMClient::new(
                &settings.base_url,
                &settings.api_key,
                &settings.model,
                Duration::from_secs(settings.timeout),
            )
            .ok()
        })
        .flatten();

    let mut run = Run {
        searcher,
        options,
        budget: &budget,
        events: &events,
        local_only,
        queries: Vec::new(),
        candidates: Vec::new(),
        by_key: HashMap::new(),
        selected: Vec::new(),
        mapped_urls: Vec::new(),
    };
    let (queries, planned_with_llm) = run.plan(llm.as_ref()).await;
    let stages_completed = run.stages(queries).await;
    run.finish(llm.as_ref(), planned_with_llm, stages_completed)
        .await
}

/// One page found during the run.
#[derive(Default)]
struct Candidate {
    url: String,
    title: String,
    content: String,
    query: String,
    /// Best (query, rank) position; keeps ties and attribution independent of
    /// the order in which searches finish.
    position: (usize, usize),
    score: f64,
    stage: u8,
    /// When the search snippet or the page was retrieved.
    retrieved_at: String,
    fetched: bool,
    read_attempted: bool,
    published: Option<String>,
    modified: Option<String>,
    canonical: Option<String>,
    merged_sources: Vec<String>,
    records: Vec<serde_json::Value>,
    links: Vec<String>,
    /// Origin a crawled page must stay on, redirects included.
    boundary: Option<Url>,
}

/// What reading one page produced.
#[derive(Default)]
struct PageRead {
    /// Address the page was served from, when the reader reports it.
    url: Option<String>,
    title: Option<String>,
    text: String,
    canonical: Option<String>,
    published: Option<String>,
    modified: Option<String>,
    records: Vec<serde_json::Value>,
    links: Vec<String>,
}

struct Run<'a> {
    searcher: &'a Searcher,
    options: &'a ResearchOptions,
    budget: &'a Arc<ResearchBudget>,
    events: &'a EventSink,
    /// A local-only instance must not fetch pages.
    local_only: bool,
    queries: Vec<String>,
    candidates: Vec<Candidate>,
    by_key: HashMap<String, usize>,
    /// Candidates that will be reported, in admission order.
    selected: Vec<usize>,
    mapped_urls: Vec<String>,
}

impl<'a> Run<'a> {
    async fn emit(&self, event: ResearchEvent) {
        self.events.emit(self.budget, event).await;
    }

    async fn warn(&self, message: String) {
        self.emit(ResearchEvent::Warning { message }).await;
    }

    async fn stage_event(&self, stage: u8, name: &'static str, state: StageState) {
        self.emit(ResearchEvent::Stage { stage, name, state }).await;
    }

    /// First-stage queries, and whether an LLM planned them.
    async fn plan(&self, llm: Option<&LLMClient>) -> (Vec<String>, bool) {
        if let Some(queries) = &self.options.queries {
            return (queries.clone(), false);
        }
        let (question, max) = (&self.options.question, self.options.max_queries);
        if let Some(llm) = llm.filter(|_| self.budget.try_consume_request()) {
            match self
                .budget
                .run(planner::plan_with_llm(llm, question, max))
                .await
            {
                Some(Ok(queries)) if !queries.is_empty() => {
                    return (planner::distinct_queries(queries, max), true);
                }
                Some(Err(error)) => self.warn(format!("query planning: {error}")).await,
                _ => {}
            }
        }
        (planner::fallback_queries(question, max), false)
    }

    /// Runs the stages up to the requested depth; returns how many finished.
    async fn stages(&mut self, queries: Vec<String>) -> u8 {
        let max_sources = self.options.max_sources;
        let depth = self.options.depth;
        // Later stages need room for what they find; unused room is refilled
        // from earlier results at the end.
        let share = max_sources / 4;
        let follow_up_reserve = if depth >= 2 { share } else { 0 };
        let crawl_reserve = if depth >= 3 {
            share.min(MAX_CRAWLED_PAGES)
        } else {
            0
        };
        let mut completed = 0;

        self.stage_event(1, "search", StageState::Started).await;
        self.search(queries, 1).await;
        self.admit(max_sources - follow_up_reserve - crawl_reserve);
        if depth == 1 {
            self.read_selected().await;
        }
        if self.budget.stopped().is_some() {
            return completed;
        }
        completed = 1;
        self.stage_event(1, "search", StageState::Completed).await;

        if depth >= 2 {
            self.stage_event(2, "read", StageState::Started).await;
            self.read_selected().await;
            let follow_ups = self.follow_up_queries();
            if !follow_ups.is_empty() && self.budget.stopped().is_none() {
                self.search(follow_ups, 2).await;
            }
            self.admit(max_sources - crawl_reserve);
            self.read_selected().await;
            if self.budget.stopped().is_some() {
                return completed;
            }
            completed = 2;
            self.stage_event(2, "read", StageState::Completed).await;
        }

        if depth >= 3 {
            self.stage_event(3, "map", StageState::Started).await;
            self.map_and_crawl().await;
            if self.budget.stopped().is_some() {
                return completed;
            }
            completed = 3;
            self.stage_event(3, "map", StageState::Completed).await;
        }
        completed
    }

    async fn search(&mut self, queries: Vec<String>, stage: u8) {
        let max_results = if self.options.depth == 1 {
            RESULTS_PER_QUERY
        } else {
            self.options
                .max_sources
                .div_ceil(queries.len().max(1))
                .clamp(RESULTS_PER_QUERY, MAX_RESULTS_PER_QUERY)
        };
        let searcher = self.searcher;
        let mut pending = FuturesUnordered::new();
        for query in planner::distinct_queries(queries, usize::MAX) {
            if !self.budget.try_consume_request() {
                break;
            }
            let request = SearchRequest {
                max_results: Some(max_results),
                ..SearchRequest::new(Query::parse(&query, &searcher.registry, &[]))
            };
            let index = self.queries.len();
            self.queries.push(query.clone());
            pending.push(async move { (index, searcher.search(request).await) });
            self.emit(ResearchEvent::Query { stage, query }).await;
        }
        while let Some(Some((index, response))) = self.budget.run(pending.next()).await {
            self.absorb(index, response, stage).await;
        }
    }

    /// Fuses one query's results into the candidates.
    async fn absorb(&mut self, query: usize, response: SearchResponse, stage: u8) {
        if let Some(error) = response.error {
            self.warn(format!("search {:?}: {error}", self.queries[query]))
                .await;
        }
        let retrieved_at = now_rfc3339();
        let mut counted = HashSet::new();
        for (rank, result) in response.results.into_iter().enumerate() {
            let key = source_key(&result.url);
            // Two spellings of one page in one result list are one vote.
            if !counted.insert(key.clone()) {
                continue;
            }
            let score = 1.0 / (FUSION_K + rank as f64 + 1.0);
            let position = (query, rank);
            let found = self.by_key.get(&key).copied();
            if let Some(index) = found {
                let candidate = &mut self.candidates[index];
                candidate.score += score;
                if position >= candidate.position || candidate.fetched {
                    continue;
                }
            }
            let hit = Candidate {
                url: result.url,
                title: result.title,
                content: result.content,
                query: self.queries[query].clone(),
                position,
                score,
                stage,
                retrieved_at: retrieved_at.clone(),
                published: result.published_date,
                merged_sources: result.merged_sources,
                ..Candidate::default()
            };
            match found {
                Some(index) => {
                    let candidate = &mut self.candidates[index];
                    *candidate = Candidate {
                        score: candidate.score,
                        stage: candidate.stage,
                        read_attempted: candidate.read_attempted,
                        ..hit
                    };
                }
                None => {
                    self.by_key.insert(key, self.candidates.len());
                    self.candidates.push(hit);
                    self.emit(source_event(&self.candidates[self.candidates.len() - 1]))
                        .await;
                }
            }
        }
    }

    /// Indices by descending score, ties in search order.
    fn ranked(&self, mut indices: Vec<usize>) -> Vec<usize> {
        indices.sort_by(|&a, &b| {
            let (a, b) = (&self.candidates[a], &self.candidates[b]);
            b.score
                .total_cmp(&a.score)
                .then_with(|| a.position.cmp(&b.position))
        });
        indices
    }

    /// Selects the best unselected candidates until `limit` are selected.
    fn admit(&mut self, limit: usize) {
        let free: Vec<usize> = (0..self.candidates.len())
            .filter(|index| !self.selected.contains(index))
            // Crawl candidates are admitted one by one, with their pages.
            .filter(|&index| self.candidates[index].boundary.is_none())
            .filter(|&index| !self.is_alias(index))
            .collect();
        let room = limit.saturating_sub(self.selected.len());
        let admitted = self.ranked(free);
        self.selected.extend(admitted.into_iter().take(room));
    }

    /// Whether a page turned out to be another candidate's page.
    fn is_alias(&self, index: usize) -> bool {
        self.by_key.get(&source_key(&self.candidates[index].url)) != Some(&index)
    }

    /// Reads every selected page that was not tried yet.
    async fn read_selected(&mut self) {
        if self.local_only {
            return;
        }
        let mut queue: VecDeque<usize> = self
            .ranked(self.selected.clone())
            .into_iter()
            .filter(|&index| !self.candidates[index].read_attempted)
            .collect();
        let reader = &self.searcher.page_reader;
        let structured = self.options.depth >= 2;
        let max_chars = self.searcher.settings.search.raw_content_chars.max(1);
        let mut pending = FuturesUnordered::new();
        loop {
            while pending.len() < READ_CONCURRENCY && !queue.is_empty() {
                if !self.budget.try_consume_request() {
                    queue.clear();
                    break;
                }
                let Some(index) = queue.pop_front() else {
                    break;
                };
                let candidate = &mut self.candidates[index];
                candidate.read_attempted = true;
                let (url, boundary) = (candidate.url.clone(), candidate.boundary.clone());
                pending.push(async move {
                    let page = read_page(reader, &url, boundary.as_ref(), structured, max_chars);
                    (index, page.await)
                });
            }
            match self.budget.run(pending.next()).await {
                Some(Some((index, page))) => self.settle(index, page).await,
                Some(None) | None => break,
            }
        }
    }

    /// Stores one read page, or keeps the snippet when the read failed.
    async fn settle(&mut self, index: usize, page: Result<PageRead, String>) {
        let page = match page {
            Ok(page) => page,
            Err(error) => {
                let url = &self.candidates[index].url;
                self.warn(format!("{url}: {error}")).await;
                return;
            }
        };
        let mut target = index;
        if let Some(url) = &page.url {
            // A redirect can land on a page another candidate already names.
            target = *self.by_key.entry(source_key(url)).or_insert(index);
            if target != index {
                let alias = source_key(&self.candidates[index].url);
                self.by_key.insert(alias, target);
                self.candidates[target].score += self.candidates[index].score;
                let duplicate = self.selected.contains(&target);
                self.selected.retain(|&i| !(duplicate && i == index));
                if let Some(slot) = self.selected.iter_mut().find(|i| **i == index) {
                    *slot = target;
                }
                if self.candidates[target].fetched {
                    return;
                }
                self.candidates[target].read_attempted = true;
            }
        }
        let candidate = &mut self.candidates[target];
        if let Some(url) = page.url {
            candidate.url = url;
        }
        if let Some(title) = page.title.filter(|_| candidate.title.trim().is_empty()) {
            candidate.title = title;
        }
        if !page.text.trim().is_empty() {
            candidate.content = page.text;
        }
        candidate.canonical = page.canonical;
        candidate.published = page.published.or(candidate.published.take());
        candidate.modified = page.modified;
        candidate.records = page.records;
        candidate.links = page.links;
        candidate.fetched = true;
        candidate.retrieved_at = now_rfc3339();
        self.emit(source_event(&self.candidates[target])).await;
    }

    fn follow_up_queries(&self) -> Vec<String> {
        let top = self.ranked(self.selected.clone());
        let sources: Vec<(&str, &str)> = top
            .iter()
            .take(FOLLOW_UP_SOURCES)
            .map(|&index| {
                let candidate = &self.candidates[index];
                (candidate.title.as_str(), candidate.content.as_str())
            })
            .collect();
        planner::follow_up_queries(
            &self.options.question,
            &sources,
            &self.queries,
            planner::MAX_FOLLOW_UPS,
        )
    }

    /// Maps the top sites and reads their most relevant unseen pages.
    async fn map_and_crawl(&mut self) {
        let reader = &self.searcher.page_reader;
        if self.local_only || !reader.is_direct() {
            return;
        }
        let sites = self.top_sites();
        let mut pending = FuturesUnordered::new();
        for (order, (seed, _)) in sites.iter().enumerate() {
            if !self.budget.try_consume_request() {
                break;
            }
            let seed = seed.to_string();
            let deadline = self.budget.deadline().min(Instant::now() + MAP_TIMEOUT);
            let cancel = self.budget.cancel_token();
            pending.push(async move {
                let outcome = crate::extract::map_site_with_deadline(
                    reader,
                    &seed,
                    MAP_SCAN_URLS,
                    false,
                    deadline,
                    cancel,
                )
                .await;
                (order, outcome)
            });
        }
        let mut maps = Vec::new();
        while let Some((order, outcome)) = pending.next().await {
            match outcome {
                Ok(report) => {
                    if let Some(error) = report.errors.first()
                        && (report.urls.is_empty() || report.truncated)
                    {
                        self.warn(format!("map {}: {error}", report.origin)).await;
                    }
                    maps.push((order, report));
                }
                Err(error) => self.warn(format!("map {}: {error}", sites[order].0)).await,
            }
        }
        drop(pending);
        maps.sort_by_key(|(order, _)| *order);

        let terms = planner::focus_terms(&self.options.question);
        let mut mapped: Vec<Vec<String>> = vec![Vec::new(); sites.len()];
        for (order, report) in maps {
            let sitemap_urls: Vec<String> =
                report.urls.into_iter().map(|entry| entry.url).collect();
            let (seed, parent) = &sites[order];
            let mut reported: Vec<&String> = if sitemap_urls.is_empty() {
                self.candidates[*parent]
                    .links
                    .iter()
                    .filter(|url| {
                        Url::parse(url).is_ok_and(|url| crate::crawl::same_origin(seed, &url))
                    })
                    .collect()
            } else {
                sitemap_urls.iter().collect()
            };
            reported.sort_by_key(|url| std::cmp::Reverse(url_relevance(url, &terms)));
            self.mapped_urls
                .extend(reported.into_iter().take(MAX_MAPPED_URLS).cloned());
            mapped[order] = sitemap_urls;
        }

        if self.budget.interrupted() {
            return;
        }

        let mut discovered: Vec<(usize, Candidate)> = Vec::new();
        let mut seen = HashSet::new();
        for ((seed, parent), urls) in sites.iter().zip(mapped) {
            let parent = &self.candidates[*parent];
            for url in urls.iter().chain(&parent.links) {
                let relevance = url_relevance(url, &terms);
                let key = source_key(url);
                let same_site =
                    Url::parse(url).is_ok_and(|url| crate::crawl::same_origin(seed, &url));
                if relevance == 0
                    || !same_site
                    || self.by_key.contains_key(&key)
                    || !seen.insert(key)
                {
                    continue;
                }
                let candidate = Candidate {
                    url: url.clone(),
                    query: parent.query.clone(),
                    position: parent.position,
                    // Never searched for, so it ranks below its parent.
                    score: parent.score / 2.0,
                    stage: 3,
                    boundary: Some(seed.clone()),
                    ..Candidate::default()
                };
                discovered.push((relevance, candidate));
            }
        }
        discovered.sort_by_key(|(relevance, _)| std::cmp::Reverse(*relevance));
        let room = self
            .options
            .max_sources
            .saturating_sub(self.selected.len())
            .min(MAX_CRAWLED_PAGES);
        for (_, candidate) in discovered.into_iter().take(room) {
            let index = self.candidates.len();
            self.by_key.insert(source_key(&candidate.url), index);
            self.candidates.push(candidate);
            self.selected.push(index);
        }
        self.read_selected().await;
        // The URL only hinted at relevance; the text has to confirm it.
        let candidates = &self.candidates;
        self.selected.retain(|&index| {
            let candidate = &candidates[index];
            candidate.boundary.is_none() || {
                let text = candidate.content.to_lowercase();
                terms.iter().any(|term| planner::mentions(&text, term))
            }
        });
    }

    /// The best read page of each leading origin, as map seeds.
    fn top_sites(&self) -> Vec<(Url, usize)> {
        let mut sites: Vec<(Url, usize, f64)> = Vec::new();
        for index in self.ranked(self.selected.clone()) {
            let candidate = &self.candidates[index];
            let Some(url) = Url::parse(&candidate.url)
                .ok()
                .filter(|_| candidate.fetched)
            else {
                continue;
            };
            match sites
                .iter_mut()
                .find(|(seed, ..)| crate::crawl::same_origin(seed, &url))
            {
                Some((_, _, score)) => *score += candidate.score,
                None => sites.push((url, index, candidate.score)),
            }
        }
        sites.sort_by(|a, b| b.2.total_cmp(&a.2));
        sites
            .into_iter()
            .take(MAX_MAPPED_SITES)
            .map(|(seed, index, _)| (seed, index))
            .collect()
    }

    async fn finish(
        mut self,
        llm: Option<&LLMClient>,
        planned_with_llm: bool,
        stages_completed: u8,
    ) -> (ResearchReport, bool) {
        // A crawled page without its text was never evidence of anything.
        let candidates = &self.candidates;
        self.selected.retain(|&index| {
            let candidate = &candidates[index];
            candidate.boundary.is_none() || candidate.fetched
        });
        self.admit(self.options.max_sources);

        let mut records = Vec::new();
        let mut sources = Vec::new();
        let mut documents = Vec::new();
        for index in self.ranked(self.selected.clone()) {
            let candidate = std::mem::take(&mut self.candidates[index]);
            let source_id = format!("s{}", sources.len() + 1);
            documents.push(SourceDocument {
                id: source_id.clone(),
                url: candidate.url.clone(),
                canonical_url: candidate.canonical,
                title: candidate.title.clone(),
                text: String::new(),
                timestamps: SourceTimestamps::new(
                    candidate.published.clone(),
                    candidate.modified.clone(),
                    candidate.retrieved_at.clone(),
                ),
                merged_sources: candidate.merged_sources,
            });
            records.extend(candidate.records);
            sources.push(ResearchSource {
                url: candidate.url,
                title: candidate.title,
                content: candidate.content,
                query: candidate.query,
                source_id,
                stage: candidate.stage,
                published: candidate.published,
                modified: candidate.modified,
                fetched_at: candidate.fetched.then_some(candidate.retrieved_at),
            });
        }
        records.truncate(MAX_REPORT_RECORDS);
        let question = self.options.question.clone();
        let mut report = None;
        if let Some(llm) = llm.filter(|_| self.budget.try_consume_request()) {
            match self
                .budget
                .run(planner::synthesise(llm, &question, &sources))
                .await
            {
                Some(Ok(text)) => report = Some(text),
                Some(Err(error)) => self.warn(format!("report synthesis: {error}")).await,
                None => {}
            }
        }

        let full = ResearchReport {
            llm_used: planned_with_llm || report.is_some(),
            question,
            queries: self.queries,
            sources,
            report,
            depth: self.options.depth,
            stages_completed,
            extracted_records: records,
            mapped_urls: self.mapped_urls,
            ..ResearchReport::default()
        };
        let has_progress = !full.sources.is_empty()
            || !full.extracted_records.is_empty()
            || !full.mapped_urls.is_empty();
        let report = finalize(
            self.budget,
            full,
            documents,
            self.options.include_evidence,
            &FINALIZATION_SLOTS,
        )
        .await;
        if let Some(evidence) = &report.evidence {
            self.events.try_emit(ResearchEvent::Evidence {
                sources: evidence.sources.len(),
                independent_sources: evidence.independence.independent_clusters,
                quotes: evidence.quotes.len(),
                conflicts: evidence.conflicts.len(),
            });
        }
        (report, has_progress)
    }
}

async fn finalize(
    budget: &Arc<ResearchBudget>,
    full: ResearchReport,
    mut documents: Vec<SourceDocument>,
    include_evidence: bool,
    slots: &'static Semaphore,
) -> ResearchReport {
    let full = Arc::new(full);
    let task = async {
        let permit = slots.acquire().await.expect("open semaphore");
        let budget = Arc::clone(budget);
        let full = Arc::clone(&full);
        off_thread(move || {
            let _permit = permit;
            if budget.interrupted() {
                return None;
            }
            let mut full = (*full).clone();
            if include_evidence || full.report.is_some() {
                for (document, source) in documents.iter_mut().zip(&full.sources) {
                    if budget.interrupted() {
                        return None;
                    }
                    document.text = char_prefix(&source.content, MAX_DOCUMENT_CHARS).to_string();
                }
            }
            if include_evidence {
                full.evidence = Some(evidence_bundle(&full.question, &documents));
            }
            if budget.interrupted() {
                return None;
            }
            if let Some(text) = &full.report {
                full.citation_checks = verify_inline_citations(text, &documents);
            }
            let question = full.question.clone();
            budget.finish(full, |count| {
                Some(evidence_bundle(&question, &documents[..count]))
            })
        })
        .await
    };
    match budget.run(task).await.flatten() {
        Some(report) => report,
        None => budget.finish_partial(&full),
    }
}

/// Runs CPU-bound work off the async workers, passing panics through.
async fn off_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::task::spawn_blocking(work).await {
        Ok(output) => output,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

fn evidence_bundle(question: &str, documents: &[SourceDocument]) -> EvidenceBundle {
    build_evidence_bundle(question, documents, (documents.len() * 2).min(MAX_QUOTES))
}

fn source_event(candidate: &Candidate) -> ResearchEvent {
    ResearchEvent::Source {
        stage: candidate.stage,
        url: candidate.url.clone(),
        title: candidate.title.clone(),
        query: candidate.query.clone(),
        excerpt: truncate(&candidate.content, EXCERPT_CHARS),
        fetched: candidate.fetched,
    }
}

/// Identity of a page across queries: its normalised URL, where http and
/// https and a trailing slash make no difference.
fn source_key(url: &str) -> String {
    let normalised = crate::crawl::normalize_url(url).unwrap_or_else(|| url.trim().to_string());
    normalised
        .split_once("://")
        .map_or(normalised.as_str(), |(_, rest)| rest)
        .trim_end_matches('/')
        .to_string()
}

/// How many question terms the path names; 0 for anything but a page.
fn url_relevance(url: &str, terms: &[String]) -> usize {
    const ASSETS: &[&str] = &[
        "css", "gif", "gz", "ico", "jpeg", "jpg", "js", "json", "mp3", "mp4", "png", "svg", "webp",
        "xml", "zip",
    ];
    let Ok(url) = Url::parse(url) else {
        return 0;
    };
    let target = format!("{} {}", url.path(), url.query().unwrap_or_default());
    let target = percent_encoding::percent_decode_str(&target)
        .decode_utf8_lossy()
        .to_lowercase()
        .replace('_', "-");
    let extension = url.path().rsplit_once('.').map_or("", |(_, ext)| ext);
    if ASSETS.contains(&extension.to_ascii_lowercase().as_str()) {
        return 0;
    }
    terms
        .iter()
        .filter(|term| planner::mentions(&target, term))
        .count()
}

/// Reads one page as text, with its metadata, records and links when
/// `structured`. With a `boundary`, every redirect must stay on its origin.
async fn read_page(
    reader: &PageReader,
    url: &str,
    boundary: Option<&Url>,
    structured: bool,
    max_chars: usize,
) -> Result<PageRead, String> {
    // External page providers return text only and never serve markup.
    if !structured || !reader.is_direct() {
        let page = reader.read(url, max_chars).await?;
        return Ok(PageRead {
            text: page.text.to_string(),
            ..PageRead::default()
        });
    }
    let language = AcceptLanguage::default();
    let mut url = url.to_string();
    let mut refreshed = false;
    loop {
        let conditional = ConditionalHeaders::NONE;
        let (served, final_url, _) = match boundary {
            Some(origin) => {
                reader
                    .served_resolved_same_origin(&url, origin, &language, &conditional)
                    .await?
            }
            None => {
                reader
                    .served_resolved(&url, &language, &conditional)
                    .await?
            }
        };
        let (body, x_robots_tag, last_modified) = match served {
            ServedBody::Markup {
                body,
                x_robots_tag,
                last_modified,
                ..
            } => (body, x_robots_tag, last_modified),
            ServedBody::Pdf {
                bytes,
                last_modified,
                ..
            } => {
                return Ok(PageRead {
                    url: Some(final_url),
                    text: crate::fetch::pdf::extract(bytes, max_chars).await?,
                    modified: last_modified,
                    ..PageRead::default()
                });
            }
            ServedBody::NotModified { .. } => {
                return Err("the page answered 304 Not Modified".into());
            }
        };
        let (page, refresh) = off_thread(move || {
            dissect(
                &body,
                final_url,
                x_robots_tag.as_deref(),
                last_modified,
                max_chars,
            )
        })
        .await;
        // Like /scrape, follow one `<meta http-equiv=refresh>` hop.
        if let Some(target) = refresh
            && !refreshed
            && page.url.as_deref() != Some(target.as_str())
        {
            refreshed = true;
            url = target;
            continue;
        }
        if page.text.trim().is_empty() && page.records.is_empty() {
            return Err("the page has no readable text".into());
        }
        return Ok(page);
    }
}

/// Derives everything research needs from one served document, plus the
/// target of a page-declared refresh.
fn dissect(
    body: &str,
    url: String,
    x_robots_tag: Option<&str>,
    last_modified: Option<String>,
    max_chars: usize,
) -> (PageRead, Option<String>) {
    let document = Html::parse_document(body);
    let base = crate::content::document_base(&document, &url);
    let mut directives = crate::crawl::meta_directives(&document, crate::crawl::WEB_AGENT);
    if let Some(value) = x_robots_tag {
        directives.merge(crate::crawl::header_directives(
            value,
            crate::crawl::WEB_AGENT,
        ));
    }
    let links = match &base {
        Some(base) if !directives.nofollow => {
            crate::crawl::crawlable_links_limited(&document, base, MAX_PAGE_LINKS)
        }
        _ => Vec::new(),
    };
    let records = crate::extract::records_from_document(&url, &document, MAX_PAGE_RECORDS)
        .into_iter()
        // The prose fallback would only repeat the page text.
        .filter(|record| record.source != "document")
        .filter_map(|record| {
            let mut value = serde_json::to_value(record).ok()?;
            value["url"] = url.as_str().into();
            Some(value)
        })
        .collect();
    let refresh = crate::content::meta_refresh_target(&document, base.as_ref());
    let page = PageRead {
        title: crate::content::page_title(&document),
        text: crate::content::main_markdown(&document, base.as_ref(), max_chars),
        canonical: crate::content::canonical_url(&document, base.as_ref()),
        published: crate::content::page_published(&document),
        modified: crate::content::page_modified(&document).or(last_modified),
        records,
        links,
        url: Some(url),
    };
    (page, refresh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn finalization_wait_respects_the_whole_run_deadline() {
        use crate::mcp::PayloadTokenizer;
        use crate::research::{ResearchRequest, ResearchStatus};

        static SLOTS: Semaphore = Semaphore::const_new(0);
        let mut options = ResearchRequest {
            question: "rust".into(),
            max_tokens: Some(super::super::MIN_TOKENS),
            ..ResearchRequest::default()
        }
        .resolve(&crate::settings::ResearchSettings::default())
        .unwrap();
        options.timeout = Duration::from_millis(30);
        let budget = Arc::new(ResearchBudget::new(&options, CancelToken::never()));
        let full = ResearchReport {
            question: options.question.clone(),
            sources: vec![ResearchSource {
                url: "https://example.test/ownership".into(),
                content: "ownership ".repeat(100_000),
                ..ResearchSource::default()
            }],
            ..ResearchReport::default()
        };
        let report = tokio::time::timeout(
            Duration::from_secs(3),
            finalize(&budget, full, Vec::new(), true, &SLOTS),
        )
        .await
        .expect("finalization must stop at the deadline");
        assert_eq!(report.status, ResearchStatus::Partial);
        assert_eq!(report.stop_reason.as_deref(), Some("timeout"));
        assert_eq!(report.sources.len(), 1);
        assert!(report.evidence.is_none());
        assert!(report.elapsed_ms >= 30);
        assert_eq!(report.budget_usage.elapsed_ms, report.elapsed_ms);
        let count = PayloadTokenizer::Cl100kBase.count(&serde_json::to_string(&report).unwrap());
        assert_eq!(report.budget_usage.tokens_used, count);
        assert!(count <= super::super::MIN_TOKENS);
    }

    #[test]
    fn source_keys_join_spellings_of_one_page() {
        let key = source_key("https://example.com/docs");
        for url in [
            "http://example.com/docs/",
            "https://example.com/docs?utm_source=x",
            "https://EXAMPLE.com/docs#top",
        ] {
            assert_eq!(source_key(url), key, "{url}");
        }
        assert_ne!(source_key("https://example.com/docs?page=2"), key);
    }

    #[test]
    fn url_relevance_reads_the_path_only() {
        let terms = ["ownership".to_string(), "所有権".to_string()];
        let relevance = |url| url_relevance(url, &terms);
        assert_eq!(relevance("https://a.test/rust_ownership.html"), 1);
        assert_eq!(
            relevance("https://a.test/%E6%89%80%E6%9C%89%E6%A8%A9?t=ownership"),
            2
        );
        assert_eq!(relevance("https://ownership.test/other"), 0);
        assert_eq!(relevance("https://a.test/ownership.png"), 0);
    }

    #[test]
    fn nofollow_pages_offer_no_crawl_candidates() {
        let page = |head: &str| {
            let body = format!(
                "<html><head>{head}</head><body><main><p>Text</p>\
                 <a href='/next'>next</a></main></body></html>"
            );
            dissect(&body, "https://a.test/".into(), None, None, 100).0
        };
        assert_eq!(page("").links, ["https://a.test/next"]);
        let nofollow = page("<meta name='robots' content='nofollow'>");
        assert!(nofollow.links.is_empty());
        assert!(nofollow.records.is_empty(), "prose is not a record");
    }
}
