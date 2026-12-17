use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufReader};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::crawl::ChangeFreq;

use super::adaptive::AdaptivePolicy;
use super::save_json;

pub const URL_META_FILE: &str = "url-meta.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrlMeta {
    pub url: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_hash: u64,
    pub last_checked: u64,
    pub last_changed: u64,
    pub unchanged_streak: u32,
    pub change_count: u32,
    pub check_count: u32,
    pub estimated_interval_secs: u64,
    pub next_recrawl_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeOutcome {
    FirstSeen,
    Changed,
    Unchanged304,
    UnchangedHash,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrlMetaStore {
    entries: BTreeMap<String, UrlMeta>,
}

impl UrlMetaStore {
    /// Loads metadata for an index, which may have no metadata file yet.
    pub fn load(index_dir: &Path) -> io::Result<Self> {
        let path = index_dir.join(URL_META_FILE);
        let file = match File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let store: Self = serde_json::from_reader(BufReader::new(file)).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("parse {path:?}: {error}"),
            )
        })?;
        if store.entries.iter().any(|(url, meta)| url != &meta.url) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("mismatched URL in {path:?}"),
            ));
        }
        Ok(store)
    }

    pub fn save(&self, index_dir: &Path) -> io::Result<()> {
        save_json(&index_dir.join(URL_META_FILE), self, None)
    }

    pub fn get(&self, url: &str) -> Option<&UrlMeta> {
        self.entries.get(url)
    }

    pub fn entries(&self) -> impl Iterator<Item = &UrlMeta> {
        self.entries.values()
    }

    pub fn remove(&mut self, url: &str) -> Option<UrlMeta> {
        self.entries.remove(url)
    }

    pub fn conditional_headers(&self, url: &str) -> (Option<&str>, Option<&str>) {
        self.get(url).map_or((None, None), |meta| {
            (meta.etag.as_deref(), meta.last_modified.as_deref())
        })
    }

    /// Records a check of a canonical URL at Unix time `now` in seconds.
    #[allow(clippy::too_many_arguments)]
    pub fn record_check(
        &mut self,
        url: &str,
        now: u64,
        content_hash: u64,
        etag: Option<String>,
        last_modified: Option<String>,
        not_modified: bool,
        changefreq_hint: Option<ChangeFreq>,
        policy: &AdaptivePolicy,
    ) -> ChangeOutcome {
        let Some(meta) = self.entries.get_mut(url) else {
            if not_modified {
                return ChangeOutcome::Unchanged304;
            }
            let interval = policy.initial_interval(changefreq_hint);
            self.entries.insert(
                url.into(),
                UrlMeta {
                    url: url.into(),
                    etag,
                    last_modified,
                    content_hash,
                    last_checked: now,
                    last_changed: now,
                    unchanged_streak: 0,
                    change_count: 0,
                    check_count: 1,
                    estimated_interval_secs: interval,
                    next_recrawl_at: now.saturating_add(interval),
                },
            );
            return ChangeOutcome::FirstSeen;
        };

        let outcome = if not_modified {
            ChangeOutcome::Unchanged304
        } else if meta.content_hash == content_hash {
            ChangeOutcome::UnchangedHash
        } else {
            ChangeOutcome::Changed
        };
        if outcome == ChangeOutcome::Changed {
            meta.estimated_interval_secs = policy.after_change(
                meta.estimated_interval_secs,
                now.saturating_sub(meta.last_changed),
            );
            meta.last_changed = now;
            meta.content_hash = content_hash;
            meta.unchanged_streak = 0;
            meta.change_count = meta.change_count.saturating_add(1);
        } else {
            meta.estimated_interval_secs = policy.after_unchanged(meta.estimated_interval_secs);
            meta.unchanged_streak = meta.unchanged_streak.saturating_add(1);
        }
        // A 304 may omit validators that still apply to the stored body.
        if !not_modified || etag.is_some() {
            meta.etag = etag;
        }
        if !not_modified || last_modified.is_some() {
            meta.last_modified = last_modified;
        }
        meta.last_checked = now;
        meta.check_count = meta.check_count.saturating_add(1);
        meta.next_recrawl_at = now.saturating_add(meta.estimated_interval_secs);
        outcome
    }

    pub fn is_due(&self, url: &str, now: u64) -> bool {
        self.get(url).is_none_or(|meta| now >= meta.next_recrawl_at)
    }

    /// Returns the number of estimated intervals past the due date.
    pub fn overdue_ratio(&self, url: &str, now: u64) -> f64 {
        self.get(url).map_or(0.0, |meta| {
            now.saturating_sub(meta.next_recrawl_at) as f64
                / meta.estimated_interval_secs.max(1) as f64
        })
    }
}
