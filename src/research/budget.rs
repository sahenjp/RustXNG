//! Time, request and token budgets plus cooperative cancellation.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use super::{ResearchOptions, ResearchReport, ResearchSource, ResearchStatus};
use crate::content::truncate;
use crate::evidence::{EvidenceBundle, char_prefix};
use crate::mcp::PayloadTokenizer;
use crate::query::MAX_QUERY_CHARS;
use crate::settings::MAX_RESEARCH_DEADLINE;

/// Content kept per source before whole sources are dropped.
const CONTENT_FLOOR: usize = 200;
const SOURCES_FLOOR: usize = 3;
const QUOTES_FLOOR: usize = 3;

/// Renders a report as the JSON its transport sends, for token counting.
pub(crate) type WireJson = fn(&ResearchReport) -> String;

/// The compact JSON of HTTP answers and streamed events.
pub(crate) fn report_json(report: &ResearchReport) -> String {
    serde_json::to_string(report).expect("serializable research report")
}

/// Why a run stopped early. Later variants win when several apply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum StopReason {
    TokenBudget = 1,
    RequestBudget = 2,
    Timeout = 3,
    Cancelled = 4,
}

impl StopReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TokenBudget => "token_budget",
            Self::RequestBudget => "request_budget",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Cancels the run that holds the matching [`CancelToken`].
#[derive(Debug)]
pub struct CancelHandle(watch::Sender<bool>);

impl CancelHandle {
    pub fn new() -> (Self, CancelToken) {
        let (sender, receiver) = watch::channel(false);
        (Self(sender), CancelToken(receiver))
    }

    pub fn cancel(&self) {
        self.0.send_replace(true);
    }
}

/// Observes a [`CancelHandle`]. Dropping the handle alone does not cancel.
#[derive(Debug, Clone)]
pub struct CancelToken(watch::Receiver<bool>);

impl CancelToken {
    /// A token that never fires.
    pub fn never() -> Self {
        CancelHandle::new().1
    }

    pub fn is_cancelled(&self) -> bool {
        *self.0.borrow()
    }

    /// Resolves once the run is cancelled.
    pub async fn cancelled(&self) {
        let mut receiver = self.0.clone();
        if receiver.wait_for(|cancelled| *cancelled).await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// The limits one research run shares across its stages.
#[derive(Debug)]
pub struct ResearchBudget {
    started_at: Instant,
    deadline: Instant,
    requests_used: AtomicUsize,
    max_requests: usize,
    tokenizer: PayloadTokenizer,
    wire: WireJson,
    max_tokens: Option<usize>,
    cancel: CancelToken,
    /// Highest-priority limit that refused work; 0 while none has.
    stopped: AtomicU8,
}

impl ResearchBudget {
    pub fn new(options: &ResearchOptions, cancel: CancelToken) -> Self {
        let started_at = Instant::now();
        Self {
            started_at,
            deadline: started_at
                .checked_add(
                    options
                        .timeout
                        .min(Duration::from_secs(MAX_RESEARCH_DEADLINE)),
                )
                .unwrap_or(started_at),
            requests_used: AtomicUsize::new(0),
            max_requests: options.max_requests,
            tokenizer: options.tokenizer,
            wire: report_json,
            max_tokens: options.max_tokens.map(|max| max.max(super::MIN_TOKENS)),
            cancel,
            stopped: AtomicU8::new(0),
        }
    }

    /// Counts tokens in the JSON `wire` renders instead of [`report_json`].
    pub(crate) fn with_wire(mut self, wire: WireJson) -> Self {
        self.wire = wire;
        self
    }

    pub fn elapsed(&self) -> Duration {
        self.started_at.elapsed()
    }

    pub fn remaining_time(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }

    pub fn requests_used(&self) -> usize {
        self.requests_used.load(Ordering::Relaxed)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub(crate) fn cancel_token(&self) -> &CancelToken {
        &self.cancel
    }

    /// Claims one outbound request; a refusal becomes the stop reason.
    pub fn try_consume_request(&self) -> bool {
        if self.interrupted() {
            return false;
        }
        let mut used = self.requests_used();
        let claimed = loop {
            if used >= self.max_requests {
                break false;
            }
            match self.requests_used.compare_exchange_weak(
                used,
                used + 1,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break true,
                Err(current) => used = current,
            }
        };
        if !claimed {
            self.stop(StopReason::RequestBudget);
        }
        claimed
    }

    /// Whether the run was cancelled or ran out of time.
    pub fn interrupted(&self) -> bool {
        if self.is_cancelled() {
            self.stop(StopReason::Cancelled);
            return true;
        }
        let expired = self.remaining_time().is_zero();
        if expired {
            self.stop(StopReason::Timeout);
        }
        expired
    }

    /// Runs `work` until it finishes, the deadline passes or the run is
    /// cancelled; `None` means it was cut off. Finished work wins over an
    /// expired deadline, so results that already arrived are never lost.
    pub async fn run<F: Future>(&self, work: F) -> Option<F::Output> {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => {
                self.stop(StopReason::Cancelled);
                None
            }
            output = work => Some(output),
            () = tokio::time::sleep_until(self.deadline) => {
                self.stop(StopReason::Timeout);
                None
            }
        }
    }

    /// The limit that cut the run short, if any did.
    pub fn stop_reason(&self) -> Option<&'static str> {
        self.stopped().map(StopReason::as_str)
    }

    pub(crate) fn stopped(&self) -> Option<StopReason> {
        if self.is_cancelled() {
            return Some(StopReason::Cancelled);
        }
        match self.stopped.load(Ordering::Relaxed) {
            1 => Some(StopReason::TokenBudget),
            2 => Some(StopReason::RequestBudget),
            3 => Some(StopReason::Timeout),
            4 => Some(StopReason::Cancelled),
            _ => None,
        }
    }

    fn stop(&self, reason: StopReason) {
        self.stopped.fetch_max(reason as u8, Ordering::Relaxed);
    }

    fn prepare(&self, report: &mut ResearchReport) {
        report.elapsed_ms = self.elapsed().as_millis() as u64;
        report.budget_usage.elapsed_ms = report.elapsed_ms;
        report.budget_usage.requests_used = self.requests_used();
        report.budget_usage.max_requests = self.max_requests;
        report.budget_usage.max_tokens = self.max_tokens;
        if let Some(reason) = self.stopped() {
            mark_stopped(report, reason);
        }
    }

    pub(crate) fn finish(
        &self,
        mut report: ResearchReport,
        evidence_for: impl Fn(usize) -> Option<EvidenceBundle>,
    ) -> Option<ResearchReport> {
        self.prepare(&mut report);
        self.fit(report, evidence_for, || self.interrupted())
    }

    pub(crate) fn finish_partial(&self, full: &ResearchReport) -> ResearchReport {
        let mut report = ResearchReport {
            question: shorten(&full.question, MAX_QUERY_CHARS),
            queries: full
                .queries
                .iter()
                .take(2)
                .map(|query| shorten(query, 256))
                .collect(),
            sources: full
                .sources
                .iter()
                .take(8)
                .filter(|source| source.url.len() <= 2048)
                .map(|source| ResearchSource {
                    url: source.url.clone(),
                    title: shorten(&source.title, 256),
                    content: shorten(&source.content, 512),
                    query: shorten(&source.query, 256),
                    source_id: source.source_id.clone(),
                    stage: source.stage,
                    published: source.published.as_deref().map(|date| shorten(date, 80)),
                    modified: source.modified.as_deref().map(|date| shorten(date, 80)),
                    fetched_at: source.fetched_at.clone(),
                })
                .collect(),
            mapped_urls: full
                .mapped_urls
                .iter()
                .filter(|url| url.len() <= 2048)
                .take(20)
                .cloned()
                .collect(),
            extracted_records: full
                .extracted_records
                .iter()
                .take(8)
                .filter(|record| serde_json::to_writer(SizeLimit(1024), record).is_ok())
                .cloned()
                .collect(),
            llm_used: full.llm_used,
            depth: full.depth,
            stages_completed: full.stages_completed,
            ..ResearchReport::default()
        };
        self.interrupted();
        self.prepare(&mut report);
        self.fit(report, |_| None, || false)
            .expect("bounded fallback")
    }

    fn fit(
        &self,
        mut report: ResearchReport,
        evidence_for: impl Fn(usize) -> Option<EvidenceBundle>,
        interrupted: impl Fn() -> bool,
    ) -> Option<ResearchReport> {
        loop {
            report = fit_report_with_measure(
                report,
                |report| measure(report, self.tokenizer, self.wire),
                &evidence_for,
                &interrupted,
            )?;
            self.update_elapsed(&mut report);
            if interrupted() {
                return None;
            }
            if self
                .max_tokens
                .is_none_or(|max| report.budget_usage.tokens_used <= max)
            {
                return Some(report);
            }
        }
    }

    fn update_elapsed(&self, report: &mut ResearchReport) {
        let elapsed = self.elapsed().as_millis() as u64;
        if elapsed == report.elapsed_ms {
            return;
        }
        // JSON punctuation isolates decimal tokens in both supported encodings.
        let count = |value: u64| self.tokenizer.count(&value.to_string());
        let old = count(report.elapsed_ms);
        let new = count(elapsed);
        report.elapsed_ms = elapsed;
        report.budget_usage.elapsed_ms = elapsed;
        if old != new {
            let previous = report.budget_usage.tokens_used;
            let base = previous - self.tokenizer.count(&previous.to_string()) - 2 * old + 2 * new;
            report.budget_usage.tokens_used = with_count(base, self.tokenizer);
        }
    }
}

struct SizeLimit(usize);

impl io::Write for SizeLimit {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0 = self
            .0
            .checked_sub(buf.len())
            .ok_or(io::ErrorKind::FileTooLarge)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn mark_stopped(report: &mut ResearchReport, reason: StopReason) {
    report.truncated = true;
    report.stop_reason = Some(reason.as_str().to_string());
    if reason == StopReason::Cancelled {
        report.status = ResearchStatus::Cancelled;
    } else {
        report.status = ResearchStatus::Partial;
        report.budget_usage.budget_exhausted = true;
    }
}

/// How much of each report part survives trimming.
#[derive(Debug, Clone, Copy)]
struct Keep {
    content: usize,
    records: usize,
    mapped: usize,
    topics: usize,
    conflicts: usize,
    quotes: usize,
    sources: usize,
    evidence: usize,
    citations: usize,
    report: usize,
    queries: usize,
    question: usize,
}

type Field = fn(&mut Keep) -> &mut usize;

impl Keep {
    fn all(report: &ResearchReport) -> Self {
        let evidence = report.evidence.as_ref();
        Self {
            content: report
                .sources
                .iter()
                .map(|source| source.content.chars().count())
                .max()
                .unwrap_or(0),
            records: report.extracted_records.len(),
            mapped: report.mapped_urls.len(),
            topics: evidence.map_or(0, |e| e.comparisons.len()),
            conflicts: evidence.map_or(0, |e| e.conflicts.len()),
            quotes: evidence.map_or(0, |e| e.quotes.len()),
            sources: report.sources.len(),
            evidence: usize::from(evidence.is_some()),
            citations: report.citation_checks.len(),
            report: report.report.as_ref().map_or(0, |r| r.chars().count()),
            queries: report.queries.len(),
            question: report.question.chars().count(),
        }
    }
}

/// Trims the report to its token budget, keeping quotes and citations valid.
///
/// `measure` records and returns the exact token count of the sent report.
fn fit_report_with_measure(
    mut full: ResearchReport,
    measure: impl Fn(&mut ResearchReport) -> usize,
    evidence_for: impl Fn(usize) -> Option<EvidenceBundle>,
    interrupted: &impl Fn() -> bool,
) -> Option<ResearchReport> {
    if interrupted() {
        return None;
    }
    let tokens = measure(&mut full);
    let Some(max_tokens) = full.budget_usage.max_tokens else {
        return Some(full);
    };
    if tokens <= max_tokens {
        return Some(full);
    }
    if full.stop_reason.is_none() {
        mark_stopped(&mut full, StopReason::TokenBudget);
    }
    full.budget_usage.budget_exhausted = true;

    let mut bundles: HashMap<usize, Option<EvidenceBundle>> = HashMap::new();
    let mut render = |keep: &Keep| -> Option<ResearchReport> {
        if interrupted() {
            return None;
        }
        let evidence = if keep.evidence == 0 {
            None
        } else if keep.sources >= full.sources.len() {
            full.evidence.clone()
        } else {
            bundles
                .entry(keep.sources)
                .or_insert_with(|| evidence_for(keep.sources))
                .clone()
        };
        if interrupted() {
            return None;
        }
        let mut trimmed = trim(&full, keep, evidence);
        (measure(&mut trimmed) <= max_tokens).then_some(trimmed)
    };

    let mut keep = Keep::all(&full);
    let full_content = keep.content;
    let cited = full
        .citation_checks
        .iter()
        .filter(|check| check.in_range)
        .map(|check| check.source_index)
        .max()
        .unwrap_or(0);
    // Cheapest losses first. Sources a report cites outlive the report itself.
    let steps: [(Field, usize); 14] = [
        (|k| &mut k.content, CONTENT_FLOOR),
        (|k| &mut k.records, 0),
        (|k| &mut k.mapped, 0),
        (|k| &mut k.topics, 0),
        (|k| &mut k.conflicts, 0),
        (|k| &mut k.sources, SOURCES_FLOOR.max(cited)),
        (|k| &mut k.quotes, QUOTES_FLOOR),
        (|k| &mut k.content, 0),
        (|k| &mut k.evidence, 0),
        (|k| &mut k.citations, 0),
        (|k| &mut k.report, 0),
        (|k| &mut k.sources, 0),
        (|k| &mut k.queries, 0),
        (|k| &mut k.question, 0),
    ];
    for (field, floor) in steps {
        if interrupted() {
            return None;
        }
        if *field(&mut keep) <= floor {
            continue;
        }
        if let Some(best) = largest_fit(&mut keep, field, floor, &mut render) {
            // Dropping a large part can leave room to give content back.
            let floor = keep.content;
            if floor >= full_content {
                return Some(best);
            }
            keep.content = full_content + 1;
            return Some(
                largest_fit(&mut keep, |k| &mut k.content, floor, &mut render).unwrap_or(best),
            );
        }
        *field(&mut keep) = floor;
    }
    if interrupted() {
        return None;
    }
    let mut minimal = trim(&full, &keep, None);
    if measure(&mut minimal) > max_tokens {
        minimal.sources.clear();
        minimal.queries.clear();
        minimal.extracted_records.clear();
        minimal.mapped_urls.clear();
        minimal.report = None;
        minimal.citation_checks.clear();
        minimal.question.clear();
        measure(&mut minimal);
    }
    Some(minimal)
}

/// Lowers `field` to the largest value from `floor` up that fits, given that
/// its current value does not.
fn largest_fit(
    keep: &mut Keep,
    field: Field,
    floor: usize,
    render: &mut impl FnMut(&Keep) -> Option<ResearchReport>,
) -> Option<ResearchReport> {
    let mut high = *field(keep);
    *field(keep) = floor;
    let mut best = render(keep)?;
    let mut low = floor;
    while low + 1 < high {
        let middle = low + (high - low) / 2;
        *field(keep) = middle;
        match render(keep) {
            Some(report) => (low, best) = (middle, report),
            None => high = middle,
        }
    }
    *field(keep) = low;
    Some(best)
}

fn shorten(text: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut prefix = char_prefix(text, max).to_owned();
    if prefix.len() < text.len() {
        prefix.push('…');
    }
    prefix
}

fn trim(full: &ResearchReport, keep: &Keep, evidence: Option<EvidenceBundle>) -> ResearchReport {
    ResearchReport {
        question: shorten(&full.question, keep.question),
        queries: full.queries.iter().take(keep.queries).cloned().collect(),
        sources: full
            .sources
            .iter()
            .take(keep.sources)
            .map(|source| super::ResearchSource {
                content: shorten(&source.content, keep.content),
                ..source.clone()
            })
            .collect(),
        report: full
            .report
            .as_ref()
            .filter(|_| keep.report > 0)
            .map(|report| truncate(report, keep.report)),
        extracted_records: full
            .extracted_records
            .iter()
            .take(keep.records)
            .cloned()
            .collect(),
        mapped_urls: full.mapped_urls.iter().take(keep.mapped).cloned().collect(),
        evidence: evidence.map(|mut evidence| {
            evidence.comparisons.truncate(keep.topics);
            for topic in &mut evidence.comparisons {
                topic
                    .excerpts
                    .retain(|claim| claim.char_end <= keep.content);
            }
            evidence
                .comparisons
                .retain(|topic| !topic.excerpts.is_empty());
            evidence.conflicts.retain(|conflict| {
                conflict.claim_a.char_end <= keep.content
                    && conflict.claim_b.char_end <= keep.content
            });
            evidence.conflicts.truncate(keep.conflicts);
            evidence
                .quotes
                .retain(|quote| quote.char_end <= keep.content);
            evidence.quotes.truncate(keep.quotes);
            evidence
        }),
        citation_checks: full
            .citation_checks
            .iter()
            .take(keep.citations)
            .cloned()
            .collect(),
        llm_used: full.llm_used,
        elapsed_ms: full.elapsed_ms,
        status: full.status,
        truncated: full.truncated,
        stop_reason: full.stop_reason.clone(),
        depth: full.depth,
        stages_completed: full.stages_completed,
        budget_usage: full.budget_usage.clone(),
    }
}

/// Counts the report's own JSON, including the count it is about to store.
fn measure(report: &mut ResearchReport, tokenizer: PayloadTokenizer, wire: WireJson) -> usize {
    let json = wire(report);
    let digits = tokenizer.count(&report.budget_usage.tokens_used.to_string());
    let count = with_count(tokenizer.count(&json) - digits, tokenizer);
    report.budget_usage.tokens_used = count;
    count
}

fn with_count(base: usize, tokenizer: PayloadTokenizer) -> usize {
    let mut count = base;
    loop {
        let next = base + tokenizer.count(&count.to_string());
        if next == count {
            return count;
        }
        count = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evidence::{
        SourceDocument, SourceTimestamps, build_evidence_bundle, verify_inline_citations,
    };
    use crate::research::{MIN_TOKENS, ResearchRequest, ResearchSource};
    use crate::settings::ResearchSettings;

    fn budget(request: ResearchRequest, cancel: CancelToken) -> ResearchBudget {
        let options = ResearchRequest {
            question: "q".into(),
            ..request
        }
        .resolve(&ResearchSettings::default())
        .unwrap();
        ResearchBudget::new(&options, cancel)
    }

    fn requests(max_requests: usize, cancel: CancelToken) -> ResearchBudget {
        budget(
            ResearchRequest {
                max_requests: Some(max_requests),
                ..Default::default()
            },
            cancel,
        )
    }

    #[test]
    fn unchecked_timeouts_still_have_a_safe_deadline() {
        let mut options = ResearchRequest {
            question: "q".into(),
            ..Default::default()
        }
        .resolve(&ResearchSettings::default())
        .unwrap();
        options.timeout = Duration::MAX;
        let budget = ResearchBudget::new(&options, CancelToken::never());
        assert_eq!(
            budget.deadline.duration_since(budget.started_at),
            Duration::from_secs(MAX_RESEARCH_DEADLINE)
        );
    }

    #[test]
    fn requests_stop_at_the_limit_and_explain_why() {
        let budget = requests(2, CancelToken::never());
        assert!(budget.try_consume_request());
        assert!(budget.try_consume_request());
        assert_eq!(budget.stop_reason(), None, "a fully used budget is fine");
        assert!(!budget.try_consume_request());
        assert_eq!(budget.requests_used(), 2);
        assert_eq!(budget.stop_reason(), Some("request_budget"));
    }

    #[tokio::test]
    async fn cancellation_interrupts_running_work_and_outranks_other_reasons() {
        let (handle, token) = CancelHandle::new();
        let budget = requests(1, token);
        budget.try_consume_request();
        assert!(!budget.try_consume_request());
        let work = budget.run(std::future::pending::<()>());
        let (output, ()) = tokio::join!(work, async { handle.cancel() });
        assert!(output.is_none());
        assert!(budget.is_cancelled());
        assert_eq!(budget.stop_reason(), Some("cancelled"));
    }

    #[tokio::test]
    async fn a_dropped_handle_does_not_cancel() {
        let (handle, token) = CancelHandle::new();
        drop(handle);
        let budget = requests(1, token);
        assert_eq!(budget.run(async { 7 }).await, Some(7));
        assert!(!budget.is_cancelled());
    }

    #[tokio::test]
    async fn the_deadline_keeps_finished_work() {
        let budget = budget(
            ResearchRequest {
                timeout_secs: Some(1),
                ..Default::default()
            },
            CancelToken::never(),
        );
        assert!(budget.run(std::future::pending::<()>()).await.is_none());
        assert_eq!(budget.stop_reason(), Some("timeout"));
        assert!(budget.remaining_time().is_zero());
        assert_eq!(budget.run(async { 7 }).await, Some(7));
    }

    fn fit_tokens(
        report: ResearchReport,
        tokenizer: PayloadTokenizer,
        evidence_for: impl Fn(usize) -> Option<EvidenceBundle>,
    ) -> ResearchReport {
        fit_wire(report, tokenizer, report_json, evidence_for)
    }

    fn fit_wire(
        report: ResearchReport,
        tokenizer: PayloadTokenizer,
        wire: WireJson,
        evidence_for: impl Fn(usize) -> Option<EvidenceBundle>,
    ) -> ResearchReport {
        let measure = |report: &mut ResearchReport| measure(report, tokenizer, wire);
        fit_report_with_measure(report, measure, evidence_for, &|| false).unwrap()
    }

    fn documents(count: usize) -> Vec<SourceDocument> {
        (1..=count)
            .map(|n| SourceDocument {
                id: format!("s{n}"),
                url: format!("https://site{n}.example/page"),
                canonical_url: None,
                title: format!("Page {n}"),
                text: format!("Rust release {n} shipped with 所有権 notes. ").repeat(60),
                timestamps: SourceTimestamps::new(None, None, "2026-01-01".into()),
                merged_sources: Vec::new(),
            })
            .collect()
    }

    fn sample_report(documents: &[SourceDocument]) -> ResearchReport {
        ResearchReport {
            question: "rust release".into(),
            queries: vec!["rust release".into()],
            sources: documents
                .iter()
                .map(|document| ResearchSource {
                    url: document.url.clone(),
                    title: document.title.clone(),
                    content: document.text.clone(),
                    source_id: document.id.clone(),
                    ..Default::default()
                })
                .collect(),
            extracted_records: vec![serde_json::json!({"name": "record"}); 20],
            evidence: Some(build_evidence_bundle("rust release", documents, 8)),
            ..Default::default()
        }
    }

    #[test]
    fn reports_fit_every_token_budget_exactly() {
        let documents = documents(8);
        for tokenizer in [PayloadTokenizer::Cl100kBase, PayloadTokenizer::O200kBase] {
            for max_tokens in [MIN_TOKENS, 600, 1_500, 4_000, 6_000] {
                let mut report = sample_report(&documents);
                report.budget_usage.max_tokens = Some(max_tokens);
                let fitted = fit_tokens(report, tokenizer, |n| {
                    Some(build_evidence_bundle("rust release", &documents[..n], 8))
                });
                let json = serde_json::to_string(&fitted).unwrap();
                let tokens = tokenizer.count(&json);
                assert!(tokens <= max_tokens, "{tokens} > {max_tokens}");
                assert_eq!(fitted.budget_usage.tokens_used, tokens);
                assert!(fitted.truncated);
                assert_eq!(fitted.status, ResearchStatus::Partial);
                assert_eq!(fitted.stop_reason.as_deref(), Some("token_budget"));
                if let Some(evidence) = &fitted.evidence {
                    assert_eq!(evidence.sources.len(), fitted.sources.len());
                    assert!(evidence.quotes.iter().all(|quote| quote.verified));
                }
                if let Some(first) = fitted.sources.first() {
                    assert_eq!(first.source_id, "s1", "the best source goes last");
                }
            }
        }
    }

    #[test]
    fn another_wire_form_keeps_evidence_and_citations_valid() {
        let wire: WireJson = |report| serde_json::to_value(report).unwrap().to_string();
        let documents = documents(8);
        let text = "Rust release 1 shipped [1]. Rust release 2 shipped [2]. ".repeat(20);
        for tokenizer in [PayloadTokenizer::Cl100kBase, PayloadTokenizer::O200kBase] {
            for max_tokens in [MIN_TOKENS, 900, 2_000, 4_000, 6_000] {
                let mut report = sample_report(&documents);
                report.citation_checks = verify_inline_citations(&text, &documents);
                report.report = Some(text.clone());
                report.budget_usage.max_tokens = Some(max_tokens);
                let fitted = fit_wire(report, tokenizer, wire, |n| {
                    Some(build_evidence_bundle("rust release", &documents[..n], 8))
                });
                let tokens = tokenizer.count(&wire(&fitted));
                assert!(tokens <= max_tokens, "{tokens} > {max_tokens}");
                assert_eq!(fitted.budget_usage.tokens_used, tokens);
                for check in &fitted.citation_checks {
                    assert!((1..=fitted.sources.len()).contains(&check.source_index));
                }
                let Some(evidence) = &fitted.evidence else {
                    continue;
                };
                assert_eq!(evidence.sources.len(), fitted.sources.len());
                for quote in &evidence.quotes {
                    let source = fitted
                        .sources
                        .iter()
                        .find(|source| source.source_id == quote.source_id)
                        .expect("a quoted source is kept");
                    let length = quote.char_end - quote.char_start;
                    let span = source.content.chars().skip(quote.char_start).take(length);
                    assert_eq!(span.collect::<String>(), quote.quote);
                }
            }
        }
    }

    #[test]
    fn trimming_prunes_quotes_beyond_the_retained_text() {
        let mut documents = documents(1);
        let first = "Rust release notes discuss 所有権.";
        documents[0].text = format!(
            "{first}\n\n{}\n\nRust release history ends here.",
            "Historical context. ".repeat(20)
        );
        let report = sample_report(&documents);
        let evidence = report.evidence.clone().unwrap();
        let mut keep = Keep::all(&report);
        keep.content = first.chars().count();
        assert!(
            evidence
                .quotes
                .iter()
                .any(|quote| quote.char_end > keep.content)
        );

        let trimmed = trim(&report, &keep, Some(evidence));
        let quotes = &trimmed.evidence.unwrap().quotes;
        assert!(!quotes.is_empty());
        for quote in quotes {
            let span: String = trimmed.sources[0]
                .content
                .chars()
                .skip(quote.char_start)
                .take(quote.char_end - quote.char_start)
                .collect();
            assert_eq!(span, quote.quote);
        }
    }

    #[test]
    fn elapsed_updates_keep_exact_counts_across_number_widths() {
        let budget = requests(1, CancelToken::never());
        let mut report = sample_report(&documents(1));
        report.elapsed_ms = 1001;
        report.budget_usage.elapsed_ms = report.elapsed_ms;
        measure(&mut report, budget.tokenizer, budget.wire);
        budget.update_elapsed(&mut report);
        assert_eq!(
            report.budget_usage.tokens_used,
            budget
                .tokenizer
                .count(&serde_json::to_string(&report).unwrap()),
        );
    }

    #[test]
    fn room_left_by_a_dropped_part_goes_back_to_content() {
        let documents = documents(8);
        let mut report = sample_report(&documents);
        report.budget_usage.max_tokens = Some(400);
        let fitted = fit_tokens(report, PayloadTokenizer::Cl100kBase, |n| {
            Some(build_evidence_bundle("rust release", &documents[..n], 8))
        });
        assert!(fitted.evidence.is_none());
        assert!(!fitted.sources[0].content.is_empty());
        assert!(fitted.budget_usage.tokens_used > 360, "{fitted:?}");
    }

    #[test]
    fn the_longest_question_still_fits_the_smallest_budget() {
        let mut report = sample_report(&documents(2));
        report.question = "所有権😀".repeat(500);
        report.queries = vec![report.question.clone(); 10];
        report.budget_usage.max_tokens = Some(MIN_TOKENS);
        let fitted = fit_tokens(report, PayloadTokenizer::Cl100kBase, |_| None);
        assert!(fitted.budget_usage.tokens_used <= MIN_TOKENS);
        assert!(!fitted.question.is_empty());
    }

    #[test]
    fn a_fitting_report_is_left_alone() {
        let mut report = sample_report(&documents(1));
        report.budget_usage.max_tokens = Some(60_000);
        let fitted = fit_tokens(report, PayloadTokenizer::Cl100kBase, |_| None);
        assert!(!fitted.truncated);
        assert_eq!(fitted.status, ResearchStatus::Complete);
        assert_eq!(fitted.extracted_records.len(), 20);
    }
}
