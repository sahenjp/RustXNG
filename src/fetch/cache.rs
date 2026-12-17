// SPDX-License-Identifier: AGPL-3.0-or-later
//! SSRF-isolated page response cache, separate from the engine HTTP cache.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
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
    fn capacity(&self) -> usize {
        match self {
            Self::Text(text) => text.capacity(),
            Self::Pdf(bytes) => bytes.capacity(),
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
        self.body.capacity()
            + self.media_type.capacity()
            + self.final_url.capacity()
            + self.fetched_at.capacity()
            + self.etag.as_ref().map_or(0, String::capacity)
            + self.last_modified.as_ref().map_or(0, String::capacity)
            + self.x_robots_tag.as_ref().map_or(0, String::capacity)
            + self.link_header.as_ref().map_or(0, String::capacity)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct CachePolicy {
    pub(crate) prohibited: bool,
    pub(crate) max_age: Option<Duration>,
}

#[derive(Clone)]
pub(crate) struct CacheMetadata {
    pub(crate) policy: CachePolicy,
    pub(crate) body_bytes: usize,
    pub(crate) generation: Arc<()>,
}

struct Entry {
    page: Arc<ServedPage>,
    metadata: CacheMetadata,
    saved: Instant,
    bytes: usize,
}

type CacheKey = Arc<str>;
type RequestLock = tokio::sync::Mutex<()>;
type Inflight = Mutex<HashMap<CacheKey, Weak<RequestLock>>>;

struct Inner {
    entries: HashMap<CacheKey, Entry>,
    lru: VecDeque<CacheKey>,
    bytes: usize,
    ttl: Duration,
}

pub(crate) struct FetchGuard {
    _lock: OwnedMutexGuard<()>,
    _registration: FetchRegistration,
}

struct FetchRegistration {
    key: CacheKey,
    requests: Arc<Inflight>,
}

impl Drop for FetchRegistration {
    fn drop(&mut self) {
        let mut requests = self.requests.lock().unwrap_or_else(|p| p.into_inner());
        if requests
            .get(&self.key)
            .is_some_and(|lock| lock.strong_count() == 0)
        {
            requests.remove(&self.key);
        }
    }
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
    inflight: Arc<Inflight>,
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

    /// Returns a fresh entry, subject to the origin and local lifetimes.
    pub fn get(&self, key: &str) -> Option<ServedPage> {
        self.lookup(key, true).map(|(page, _)| (*page).clone())
    }

    /// Returns an entry regardless of freshness, for conditional revalidation.
    pub fn get_stale(&self, key: &str) -> Option<ServedPage> {
        self.lookup(key, false).map(|(page, _)| (*page).clone())
    }

    pub(crate) fn lookup(
        &self,
        key: &str,
        fresh: bool,
    ) -> Option<(Arc<ServedPage>, CacheMetadata)> {
        let mut inner = self.lock();
        let (key, entry) = inner.entries.get_key_value(key)?;
        let ttl = entry
            .metadata
            .policy
            .max_age
            .map_or(inner.ttl, |age| age.min(inner.ttl));
        if fresh && entry.saved.elapsed() >= ttl {
            return None;
        }
        let key = Arc::clone(key);
        let result = (Arc::clone(&entry.page), entry.metadata.clone());
        inner.lru.retain(|candidate| candidate != &key);
        inner.lru.push_back(key);
        Some(result)
    }

    pub fn insert(&self, key: &str, page: ServedPage) {
        let body_bytes = match &page.body {
            ServedPageBody::Text(text) => text.len(),
            ServedPageBody::Pdf(bytes) => bytes.len(),
        };
        self.store(
            key,
            page,
            CacheMetadata {
                policy: CachePolicy::default(),
                body_bytes,
                generation: Arc::new(()),
            },
        );
    }

    pub(crate) fn store(&self, key: &str, page: ServedPage, metadata: CacheMetadata) -> bool {
        let key = self.shared_key(key);
        self.store_locked(&mut self.lock(), key, page, metadata)
    }

    fn store_locked(
        &self,
        inner: &mut Inner,
        key: CacheKey,
        page: ServedPage,
        metadata: CacheMetadata,
    ) -> bool {
        let bytes = page.cache_bytes()
            + key.len()
            + size_of::<ServedPage>()
            + size_of::<Entry>()
            + 3 * size_of::<CacheKey>()
            + 6 * size_of::<usize>();
        Self::remove_locked(inner, &key);
        if bytes > self.max_bytes || page.redirect_hops != 0 || metadata.policy.prohibited {
            return false;
        }
        inner.entries.insert(
            Arc::clone(&key),
            Entry {
                page: Arc::new(page),
                metadata,
                saved: Instant::now(),
                bytes,
            },
        );
        inner.lru.push_back(key);
        inner.bytes += bytes;
        Self::enforce_budget_locked(inner, self.max_bytes);
        true
    }

    pub(crate) fn remove(&self, key: &str) {
        Self::remove_locked(&mut self.lock(), key);
    }

    /// Refreshes freshness after a validated 304 and adopts renewed validators.
    pub fn refresh(&self, key: &str, etag: Option<&str>, last_modified: Option<&str>) -> bool {
        let mut inner = self.lock();
        let Some((key, entry)) = inner.entries.get_key_value(key) else {
            return false;
        };
        let key = Arc::clone(key);
        let metadata = entry.metadata.clone();
        let mut page = (*entry.page).clone();
        if let Some(etag) = etag {
            page.etag = Some(etag.to_string());
        }
        if let Some(last_modified) = last_modified {
            page.last_modified = Some(last_modified.to_string());
        }
        self.store_locked(&mut inner, key, page, metadata)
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

    /// Serializes concurrent fetches of one key.
    pub(crate) async fn inflight(&self, key: &str) -> FetchGuard {
        let (registration, mutex) = {
            let mut requests = self.inflight.lock().unwrap_or_else(|p| p.into_inner());
            let key = requests
                .get_key_value(key)
                .map(|(key, _)| Arc::clone(key))
                .or_else(|| self.cached_key(key))
                .unwrap_or_else(|| Arc::from(key));
            let request = requests.entry(Arc::clone(&key)).or_default();
            let mutex = request.upgrade().unwrap_or_else(|| {
                let mutex = Arc::new(RequestLock::new(()));
                *request = Arc::downgrade(&mutex);
                mutex
            });
            (
                FetchRegistration {
                    key,
                    requests: Arc::clone(&self.inflight),
                },
                mutex,
            )
        };
        let lock = mutex.lock_owned().await;
        FetchGuard {
            _lock: lock,
            _registration: registration,
        }
    }

    fn cached_key(&self, key: &str) -> Option<CacheKey> {
        self.lock()
            .entries
            .get_key_value(key)
            .map(|(key, _)| Arc::clone(key))
    }

    fn shared_key(&self, key: &str) -> CacheKey {
        self.inflight
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get_key_value(key)
            .map(|(key, _)| Arc::clone(key))
            .or_else(|| self.cached_key(key))
            .unwrap_or_else(|| Arc::from(key))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn enforce_budget_locked(inner: &mut Inner, max_bytes: usize) {
        while inner.bytes > max_bytes || inner.entries.len() > 1024 {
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
        inner.lru.retain(|candidate| &**candidate != key);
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
    fn entry_budget_charges_keys_and_discards_oversized_replacements() {
        let cache = PageCache::new(2048, Duration::from_secs(60));
        cache.insert("key", page("original"));
        assert!(cache.get("key").is_some());
        let bytes = cache.bytes();
        cache.insert("key", page(&"x".repeat(2048)));
        assert!(cache.get_stale("key").is_none());
        cache.insert(&"x".repeat(1000), page("original"));
        assert!(cache.bytes() >= bytes + 997);
        cache.insert(&"y".repeat(3000), page(""));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn entry_count_stays_bounded_even_for_empty_bodies() {
        let cache = PageCache::new(DEFAULT_MAX_BYTES, DEFAULT_TTL);
        for index in 0..1100 {
            cache.insert(&index.to_string(), page(""));
        }
        assert_eq!(cache.len(), 1024);
        assert!(cache.get("0").is_none());
        assert!(cache.get("1099").is_some());
    }

    #[test]
    fn eviction_stays_within_the_byte_budget() {
        let cache = PageCache::new(500, Duration::from_secs(60));
        cache.insert("one", page(&"a".repeat(50)));
        cache.insert("two", page(&"b".repeat(50)));
        assert!(cache.bytes() <= cache.max_bytes());
        assert_eq!(cache.len(), 1);
    }
}
