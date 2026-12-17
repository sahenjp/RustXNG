// SPDX-License-Identifier: AGPL-3.0-or-later
//! SSRF-isolated page response cache, separate from the engine HTTP cache.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::OwnedMutexGuard;

/// Default page-cache memory bound: 16 MiB of cached bodies and metadata.
pub const DEFAULT_MAX_BYTES: usize = 16 * 1024 * 1024;
/// Default freshness lifetime of a validated page response.
pub const DEFAULT_TTL: Duration = Duration::from_secs(300);

/// Response body bytes in the representation the fetcher serves to readers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServedPageBody {
    Text(String),
    Pdf(Vec<u8>),
}

impl ServedPageBody {
    fn len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Pdf(bytes) => bytes.len(),
        }
    }
}

/// A response previously fetched through the SSRF-validated direct fetcher.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServedPage {
    pub body: ServedPageBody,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub media_type: String,
    pub final_url: String,
    pub fetched_at: String,
    pub x_robots_tag: Option<String>,
    pub link_header: Option<String>,
    pub redirect_hops: u16,
}

impl ServedPage {
    fn cache_bytes(&self) -> usize {
        self.body.len()
            + self.media_type.len()
            + self.final_url.len()
            + self.fetched_at.len()
            + self.etag.as_deref().map_or(0, str::len)
            + self.last_modified.as_deref().map_or(0, str::len)
            + self.x_robots_tag.as_deref().map_or(0, str::len)
            + self.link_header.as_deref().map_or(0, str::len)
    }
}

struct Entry {
    page: ServedPage,
    saved: Instant,
    bytes: usize,
}

struct Inner {
    entries: HashMap<String, Entry>,
    lru: VecDeque<String>,
    bytes: usize,
    ttl: Duration,
}

/// Byte-bounded LRU cache for validated page responses.
///
/// This cache is intentionally separate from `crate::cache`: entries are added
/// only after the direct fetcher has validated the public destination and the
/// robots policy for every redirect hop.
#[derive(Clone)]
pub struct PageCache {
    inner: Arc<Mutex<Inner>>,
    max_bytes: usize,
    inflight: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

impl Default for PageCache {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_BYTES, DEFAULT_TTL)
    }
}

impl PageCache {
    pub fn new(max_bytes: usize, ttl: Duration) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                entries: HashMap::new(),
                lru: VecDeque::new(),
                bytes: 0,
                ttl,
            })),
            max_bytes,
            inflight: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Canonical cache key for a requested URL and Accept-Language variant.
    pub fn key(url: &reqwest::Url, accept_language: Option<&str>) -> String {
        format!(
            "{}\n{}",
            canonical_url(url),
            accept_language.unwrap_or_default()
        )
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn ttl(&self) -> Duration {
        self.lock().ttl
    }

    pub fn set_ttl(&self, ttl: Duration) {
        self.lock().ttl = ttl;
    }

    /// A fresh entry; stale entries remain available only for revalidation.
    pub fn get(&self, key: &str) -> Option<ServedPage> {
        let mut inner = self.lock();
        let ttl = inner.ttl;
        let fresh = inner
            .entries
            .get(key)
            .filter(|entry| entry.saved.elapsed() < ttl)?;
        let page = fresh.page.clone();
        Self::touch_locked(&mut inner, key);
        Some(page)
    }

    /// An entry regardless of freshness, for conditional revalidation.
    pub fn get_stale(&self, key: &str) -> Option<ServedPage> {
        let mut inner = self.lock();
        let page = inner.entries.get(key)?.page.clone();
        Self::touch_locked(&mut inner, key);
        Some(page)
    }

    pub fn insert(&self, key: &str, page: ServedPage) {
        let bytes = page.cache_bytes();
        if bytes > self.max_bytes {
            return;
        }
        let mut inner = self.lock();
        Self::remove_locked(&mut inner, key);
        inner.entries.insert(
            key.to_string(),
            Entry {
                page,
                saved: Instant::now(),
                bytes,
            },
        );
        inner.lru.push_back(key.to_string());
        inner.bytes += bytes;
        Self::enforce_budget_locked(&mut inner, self.max_bytes);
    }

    /// Refreshes freshness after a validated 304 and adopts renewed validators.
    pub fn refresh(&self, key: &str, etag: Option<&str>, last_modified: Option<&str>) -> bool {
        let mut inner = self.lock();
        let Some(entry) = inner.entries.get_mut(key) else {
            return false;
        };
        if let Some(etag) = etag {
            entry.page.etag = Some(etag.to_string());
        }
        if let Some(last_modified) = last_modified {
            entry.page.last_modified = Some(last_modified.to_string());
        }
        let old_bytes = entry.bytes;
        let bytes = entry.page.cache_bytes();
        entry.bytes = bytes;
        entry.saved = Instant::now();
        inner.bytes = inner.bytes.saturating_sub(old_bytes) + bytes;
        Self::touch_locked(&mut inner, key);
        Self::enforce_budget_locked(&mut inner, self.max_bytes);
        inner.entries.contains_key(key)
    }

    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn bytes(&self) -> usize {
        self.lock().bytes
    }

    pub fn clear(&self) {
        let mut inner = self.lock();
        inner.entries.clear();
        inner.lru.clear();
        inner.bytes = 0;
    }

    /// Serializes concurrent fetches of one key. The map is bounded rather
    /// than removed on completion so a timed-out waiter cannot leak counters.
    pub(crate) async fn inflight(&self, key: &str) -> OwnedMutexGuard<()> {
        const MAX_INFLIGHT_KEYS: usize = 1024;
        let mutex = {
            let mut inflight = self.inflight.lock().unwrap_or_else(|p| p.into_inner());
            if inflight.len() >= MAX_INFLIGHT_KEYS && !inflight.contains_key(key) {
                inflight.retain(|_, mutex| Arc::strong_count(mutex) > 1);
            }
            Arc::clone(
                inflight
                    .entry(key.to_string())
                    .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
            )
        };
        mutex.lock_owned().await
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn touch_locked(inner: &mut Inner, key: &str) {
        if let Some(position) = inner.lru.iter().position(|candidate| candidate == key) {
            inner.lru.remove(position);
        }
        inner.lru.push_back(key.to_string());
    }

    fn enforce_budget_locked(inner: &mut Inner, max_bytes: usize) {
        while inner.bytes > max_bytes {
            let Some(oldest) = inner.lru.pop_front() else {
                break;
            };
            if let Some(entry) = inner.entries.remove(&oldest) {
                inner.bytes = inner.bytes.saturating_sub(entry.bytes);
            }
        }
    }

    fn remove_locked(inner: &mut Inner, key: &str) {
        if let Some(entry) = inner.entries.remove(key) {
            inner.bytes = inner.bytes.saturating_sub(entry.bytes);
        }
        inner.lru.retain(|candidate| candidate != key);
    }
}

/// Normalizes scheme/host/default ports and drops fragments. Query order is
/// preserved because parameter ordering can be significant to an origin.
pub fn canonical_url(url: &reqwest::Url) -> String {
    let mut url = url.clone();
    url.set_fragment(None);
    let default_port = match url.scheme() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    };
    if url.port() == default_port {
        let _ = url.set_port(None);
    }
    url.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(body: &str) -> ServedPage {
        ServedPage {
            body: ServedPageBody::Text(body.into()),
            etag: None,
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
    fn canonical_keys_normalize_urls_and_language() {
        let url = reqwest::Url::parse("HTTP://EXAMPLE.com:80/a?z=1&a=2#fragment").unwrap();
        assert_eq!(canonical_url(&url), "http://example.com/a?z=1&a=2");
        assert_ne!(
            PageCache::key(&url, Some("en")),
            PageCache::key(&url, Some("ja"))
        );
    }

    #[test]
    fn fresh_entries_expire_but_stale_entries_remain_for_revalidation() {
        let cache = PageCache::new(1024, Duration::ZERO);
        cache.insert("k", page("body"));
        assert!(cache.get("k").is_none());
        assert_eq!(
            cache.get_stale("k").map(|page| page.body),
            Some(ServedPageBody::Text("body".into()))
        );
    }

    #[test]
    fn eviction_stays_within_the_byte_budget() {
        let cache = PageCache::new(180, Duration::from_secs(60));
        cache.insert("one", page(&"a".repeat(50)));
        cache.insert("two", page(&"b".repeat(50)));
        assert!(cache.bytes() <= cache.max_bytes());
        assert_eq!(cache.len(), 1);
    }
}
