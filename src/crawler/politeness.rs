use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, PoisonError};

const MAX_CRAWL_DELAY_MS: u64 = 60_000;
const MAX_BACKOFF_MS: u64 = 3_600_000;

pub struct HostPoliteness {
    max_concurrent_per_host: usize,
    delay_ms: u64,
    hosts: Mutex<HashMap<String, HostState>>,
}

#[derive(Default)]
struct HostState {
    in_flight: usize,
    last_start: Option<u64>,
    crawl_delay_ms: u64,
    backoff_until: u64,
    backoff_count: u32,
}

impl HostState {
    fn next_start_at(&self, delay_ms: u64) -> u64 {
        let delay = delay_ms.max(self.crawl_delay_ms);
        let paced = self.last_start.map_or(0, |last| last.saturating_add(delay));
        paced.max(self.backoff_until)
    }
}

impl Default for HostPoliteness {
    fn default() -> Self {
        Self::new(1, 0)
    }
}

impl HostPoliteness {
    /// Uses monotonic milliseconds for request timing and delay.
    pub fn new(max_concurrent_per_host: usize, delay_ms: u64) -> Self {
        Self {
            max_concurrent_per_host: max_concurrent_per_host.max(1),
            delay_ms: delay_ms.min(MAX_CRAWL_DELAY_MS),
            hosts: Mutex::default(),
        }
    }

    pub fn set_crawl_delay(&self, host: &str, delay_ms: u64) {
        self.hosts()
            .entry(host_key(host))
            .or_default()
            .crawl_delay_ms = delay_ms.min(MAX_CRAWL_DELAY_MS);
    }

    /// Acquires a request slot and advances the host's start time atomically.
    pub fn try_acquire(&self, host: &str, now: u64) -> Option<HostPermit<'_>> {
        let host = host_key(host);
        let mut hosts = self.hosts();
        let state = hosts.entry(host.clone()).or_default();
        if state.in_flight >= self.max_concurrent_per_host
            || state.next_start_at(self.delay_ms) > now
        {
            return None;
        }
        state.in_flight += 1;
        state.last_start = Some(now);
        Some(HostPermit { owner: self, host })
    }

    pub fn is_host_available(&self, host: &str, now: u64) -> bool {
        self.wait_for_host_ms(host, now) == Some(0)
    }

    /// Returns the timed wait for a host, or None while its slots are full.
    pub fn wait_for_host_ms(&self, host: &str, now: u64) -> Option<u64> {
        self.hosts().get(&host_key(host)).map_or(Some(0), |state| {
            (state.in_flight < self.max_concurrent_per_host)
                .then(|| state.next_start_at(self.delay_ms).saturating_sub(now))
        })
    }

    /// Returns the shortest timed wait among known hosts with open slots.
    pub fn earliest_wait_ms(&self, now: u64) -> Option<u64> {
        self.hosts()
            .values()
            .filter(|state| state.in_flight < self.max_concurrent_per_host)
            .map(|state| state.next_start_at(self.delay_ms).saturating_sub(now))
            .min()
    }

    /// Backs off after a 429 or 503, using Retry-After in seconds if present.
    pub fn back_off(&self, host: &str, now: u64, retry_after: Option<u64>) {
        let mut hosts = self.hosts();
        let state = hosts.entry(host_key(host)).or_default();
        let exponential = 1_000u64 << state.backoff_count.min(12);
        let advised = retry_after.unwrap_or(0).saturating_mul(1_000);
        let delay = exponential.max(advised).min(MAX_BACKOFF_MS);
        state.backoff_until = state.backoff_until.max(now.saturating_add(delay));
        state.backoff_count = state.backoff_count.saturating_add(1);
    }

    /// Resets the failure streak after a success outside an active backoff.
    pub fn record_success(&self, host: &str, now: u64) {
        if let Some(state) = self.hosts().get_mut(&host_key(host))
            && now >= state.backoff_until
        {
            state.backoff_count = 0;
        }
    }

    fn hosts(&self) -> MutexGuard<'_, HashMap<String, HostState>> {
        self.hosts.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[must_use]
pub struct HostPermit<'a> {
    owner: &'a HostPoliteness,
    host: String,
}

impl Drop for HostPermit<'_> {
    fn drop(&mut self) {
        if let Some(state) = self.owner.hosts().get_mut(&self.host) {
            state.in_flight -= 1;
        }
    }
}

fn host_key(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}
