use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, HashSet, VecDeque};
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::crawl::normalize_url;
use crate::localindex::files::read_bounded;

use super::save_json;

pub const FRONTIER_FILE: &str = "crawl-frontier.json";
const CHECKPOINT_VERSION: u32 = 1;
pub const MAX_CHECKPOINT_BYTES: u64 = 64 * 1024 * 1024;
const RETRY_PENALTY: u32 = 100;
const SCORED_RETRIES: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CrawlSource {
    Seed,
    Sitemap,
    Link,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontierEntry {
    pub url: String,
    pub host: String,
    pub depth: usize,
    pub priority: u32,
    pub retries: u32,
    pub not_before: u64,
    pub source: CrawlSource,
}

impl FrontierEntry {
    pub fn new(
        url: &str,
        depth: usize,
        source: CrawlSource,
        sitemap_priority: Option<f32>,
        overdue_ratio: f64,
    ) -> Option<Self> {
        let (url, host) = url_and_host(url)?;
        Some(Self {
            url,
            host,
            depth,
            priority: compute_priority(source, depth, sitemap_priority, overdue_ratio, 0),
            retries: 0,
            not_before: 0,
            source,
        })
    }
}

fn url_and_host(url: &str) -> Option<(String, String)> {
    let url = normalize_url(url)?;
    let parsed = Url::parse(&url).ok()?;
    let host = parsed.host_str()?.trim_end_matches('.').to_owned();
    Some((url, host))
}

pub fn compute_priority(
    source: CrawlSource,
    depth: usize,
    sitemap_priority: Option<f32>,
    overdue_ratio: f64,
    retries: u32,
) -> u32 {
    let source_score = match source {
        CrawlSource::Seed => 10_000,
        CrawlSource::Sitemap => {
            let priority = sitemap_priority.filter(|value| value.is_finite());
            5_000 + (priority.unwrap_or(0.5).clamp(0.0, 1.0) * 1_000.0) as u32
        }
        CrawlSource::Link => 1_000,
    };
    let overdue_bonus = (overdue_ratio.clamp(0.0, 4.0) * 250.0) as u32;
    let depth_penalty = depth.min(24) as u32 * 25;
    let retry_penalty = retries.min(SCORED_RETRIES) * RETRY_PENALTY;
    source_score + overdue_bonus - depth_penalty - retry_penalty
}

#[derive(Debug)]
struct ReadyEntry(FrontierEntry);

impl PartialEq for ReadyEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for ReadyEntry {}

impl PartialOrd for ReadyEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ReadyEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0
            .priority
            .cmp(&other.0.priority)
            .then_with(|| other.0.url.cmp(&self.0.url))
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontierStats {
    pub enqueued: u64,
    pub dispatched: u64,
    pub visited: u64,
    pub retries: u64,
    pub exhausted: u64,
}

#[derive(Debug)]
pub struct PriorityFrontier {
    max_queue: usize,
    ready: HashMap<String, BinaryHeap<ReadyEntry>>,
    rotation: VecDeque<String>,
    delayed: BTreeMap<u64, Vec<FrontierEntry>>,
    in_flight: BTreeMap<String, FrontierEntry>,
    scheduled: HashSet<String>,
    visited: BTreeSet<String>,
    stats: FrontierStats,
}

impl PriorityFrontier {
    pub fn new(max_queue: usize) -> Self {
        Self {
            max_queue,
            ready: HashMap::new(),
            rotation: VecDeque::new(),
            delayed: BTreeMap::new(),
            in_flight: BTreeMap::new(),
            scheduled: HashSet::new(),
            visited: BTreeSet::new(),
            stats: FrontierStats::default(),
        }
    }

    /// Counts all unfinished entries, including in-flight work.
    pub fn len(&self) -> usize {
        self.scheduled.len()
    }

    pub fn is_empty(&self) -> bool {
        self.scheduled.is_empty()
    }

    pub fn stats(&self) -> FrontierStats {
        self.stats
    }

    pub fn is_visited(&self, url: &str) -> bool {
        normalize_url(url).is_some_and(|url| self.visited.contains(&url))
    }

    /// Schedules an entry against a Unix timestamp in seconds.
    pub fn push(&mut self, mut entry: FrontierEntry, now: u64) -> bool {
        let Some((url, host)) = url_and_host(&entry.url) else {
            return false;
        };
        entry.url = url;
        entry.host = host;
        if !self.reserve(&entry.url) {
            return false;
        }
        self.queue(entry, now);
        self.stats.enqueued = self.stats.enqueued.saturating_add(1);
        true
    }

    pub fn pop_ready(&mut self, now: u64) -> Option<FrontierEntry> {
        self.pop_ready_matching(now, |_| true)
    }

    /// Dispatches the best entry from the next eligible host in rotation.
    pub fn pop_ready_matching(
        &mut self,
        now: u64,
        mut host_available: impl FnMut(&str) -> bool,
    ) -> Option<FrontierEntry> {
        self.promote_due(now);
        loop {
            let index = self.rotation.iter().position(|host| host_available(host))?;
            let host = self.rotation.remove(index)?;
            let queue = self.ready.get_mut(&host)?;
            let ReadyEntry(entry) = queue.pop()?;
            if queue.is_empty() {
                self.ready.remove(&host);
            } else {
                self.rotation.push_back(host);
            }
            if entry.not_before > now {
                self.delay(entry);
                continue;
            }
            self.in_flight.insert(entry.url.clone(), entry.clone());
            self.stats.dispatched = self.stats.dispatched.saturating_add(1);
            return Some(entry);
        }
    }

    /// Finishes a dispatched entry and prevents rediscovery in this crawl.
    pub fn mark_visited(&mut self, url: &str) -> bool {
        let Some(url) = normalize_url(url) else {
            return false;
        };
        if self.in_flight.remove(&url).is_none() {
            return false;
        }
        self.finish(url);
        true
    }

    /// Retries a dispatched entry or finishes it when the limit is reached.
    pub fn requeue_retry(
        &mut self,
        entry: FrontierEntry,
        now: u64,
        max_retries: u32,
        base_delay_secs: u64,
    ) -> bool {
        if self.in_flight.get(&entry.url) != Some(&entry) {
            return false;
        }
        self.in_flight.remove(&entry.url);
        if entry.retries >= max_retries {
            self.finish(entry.url);
            self.stats.exhausted = self.stats.exhausted.saturating_add(1);
            return false;
        }
        let mut entry = entry;
        let delay = base_delay_secs.saturating_mul(1 << entry.retries.min(63));
        entry.not_before = now.saturating_add(delay);
        if entry.retries < SCORED_RETRIES {
            entry.priority = entry.priority.saturating_sub(RETRY_PENALTY);
        }
        entry.retries += 1;
        self.queue(entry, now);
        self.stats.retries = self.stats.retries.saturating_add(1);
        true
    }

    /// Returns the next delayed deadline in Unix seconds.
    pub fn next_ready_at(&self) -> Option<u64> {
        self.delayed
            .first_key_value()
            .map(|(&deadline, _)| deadline)
    }

    /// Saves unfinished work, including requests interrupted in flight.
    pub fn save_checkpoint(&self, path: &Path) -> io::Result<()> {
        #[derive(Serialize)]
        struct CheckpointRef<'a, R: Serialize, D: Serialize> {
            version: u32,
            max_queue: usize,
            ready: R,
            delayed: D,
            visited: &'a BTreeSet<String>,
            stats: FrontierStats,
        }

        let checkpoint = CheckpointRef {
            version: CHECKPOINT_VERSION,
            max_queue: self.max_queue,
            ready: Entries(
                self.rotation
                    .iter()
                    .flat_map(|host| self.ready[host].iter().map(|entry| &entry.0))
                    .chain(self.in_flight.values()),
            ),
            delayed: Entries(self.delayed.values().flatten()),
            visited: &self.visited,
            stats: self.stats,
        };
        save_json(path, &checkpoint, MAX_CHECKPOINT_BYTES).map_err(|error| {
            io::Error::new(error.kind(), format!("save checkpoint {path:?}: {error}"))
        })
    }

    pub fn load_checkpoint(path: &Path) -> io::Result<Self> {
        Self::read_checkpoint(path).map_err(|error| {
            io::Error::new(error.kind(), format!("load checkpoint {path:?}: {error}"))
        })
    }

    fn read_checkpoint(path: &Path) -> io::Result<Self> {
        let bytes = read_bounded(path, MAX_CHECKPOINT_BYTES)?;
        let checkpoint: Checkpoint = serde_json::from_slice(&bytes)
            .map_err(|error| invalid_checkpoint(format!("invalid JSON: {error}")))?;
        if checkpoint.version != CHECKPOINT_VERSION {
            return Err(invalid_checkpoint(format!(
                "unsupported version {}",
                checkpoint.version
            )));
        }
        let mut frontier = Self::new(checkpoint.max_queue);
        if checkpoint
            .visited
            .iter()
            .any(|url| normalize_url(url).as_deref() != Some(url))
        {
            return Err(invalid_checkpoint("invalid visited URL"));
        }
        frontier.visited = checkpoint.visited;
        frontier.stats = checkpoint.stats;
        for (entries, delayed) in [(checkpoint.ready, false), (checkpoint.delayed, true)] {
            for entry in entries {
                if !url_and_host(&entry.url)
                    .is_some_and(|(url, host)| url == entry.url && host == entry.host)
                {
                    return Err(invalid_checkpoint("invalid pending URL or host"));
                }
                if !frontier.reserve(&entry.url) {
                    return Err(invalid_checkpoint(
                        "duplicate URL or queue capacity exceeded",
                    ));
                }
                if delayed {
                    frontier.delay(entry);
                } else {
                    frontier.push_ready(entry);
                }
            }
        }
        Ok(frontier)
    }

    fn reserve(&mut self, url: &str) -> bool {
        self.len() < self.max_queue
            && !self.visited.contains(url)
            && self.scheduled.insert(url.into())
    }

    fn finish(&mut self, url: String) {
        self.scheduled.remove(&url);
        self.visited.insert(url);
        self.stats.visited = self.stats.visited.saturating_add(1);
    }

    fn queue(&mut self, entry: FrontierEntry, now: u64) {
        if entry.not_before > now {
            self.delay(entry);
        } else {
            self.push_ready(entry);
        }
    }

    fn delay(&mut self, entry: FrontierEntry) {
        self.delayed
            .entry(entry.not_before)
            .or_default()
            .push(entry);
    }

    fn push_ready(&mut self, entry: FrontierEntry) {
        let queue = self.ready.entry(entry.host.clone()).or_default();
        if queue.is_empty() {
            self.rotation.push_back(entry.host.clone());
        }
        queue.push(ReadyEntry(entry));
    }

    fn promote_due(&mut self, now: u64) {
        while self.next_ready_at().is_some_and(|deadline| deadline <= now) {
            if let Some((_, entries)) = self.delayed.pop_first() {
                for entry in entries {
                    self.push_ready(entry);
                }
            }
        }
    }
}

struct Entries<I>(I);

impl<I: Iterator + Clone> Serialize for Entries<I>
where
    I::Item: Serialize,
{
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.0.clone())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint {
    version: u32,
    max_queue: usize,
    ready: Vec<FrontierEntry>,
    delayed: Vec<FrontierEntry>,
    visited: BTreeSet<String>,
    stats: FrontierStats,
}

fn invalid_checkpoint(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}
