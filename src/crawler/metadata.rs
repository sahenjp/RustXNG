use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::crawl::ChangeFreq;
use crate::localindex::files::{LimitedString, limited_string, read_bounded};

use super::adaptive::AdaptivePolicy;
use super::save_json;

pub const URL_META_FILE: &str = "url-meta.json";
const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ENTRIES: usize = 250_000;
const MAX_STRING_BYTES: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrlMeta {
    #[serde(deserialize_with = "limited_string::<_, MAX_STRING_BYTES>")]
    pub url: String,
    #[serde(default, deserialize_with = "limited_optional_string")]
    pub etag: Option<String>,
    #[serde(default, deserialize_with = "limited_optional_string")]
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
    #[serde(deserialize_with = "bounded_entries")]
    entries: BTreeMap<String, UrlMeta>,
}

impl UrlMetaStore {
    /// Loads metadata for an index, which may have no metadata file yet.
    pub fn load(index_dir: &Path) -> io::Result<Self> {
        let path = index_dir.join(URL_META_FILE);
        let bytes = match read_bounded(&path, MAX_BYTES) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        serde_json::from_slice(&bytes).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("parse {path:?}: {error}"),
            )
        })
    }

    pub fn save(&self, index_dir: &Path) -> io::Result<()> {
        if self.entries.len() > MAX_ENTRIES
            || self
                .entries
                .iter()
                .any(|(url, meta)| validate_entry(url, meta).is_err())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "URL metadata exceeds its limits",
            ));
        }
        save_json(&index_dir.join(URL_META_FILE), self, MAX_BYTES)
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

fn limited_optional_string<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::<LimitedString<MAX_STRING_BYTES>>::deserialize(deserializer)
        .map(|value| value.map(|value| value.0))
}

fn validate_entry(url: &str, meta: &UrlMeta) -> Result<(), &'static str> {
    if url != meta.url {
        return Err("mismatched URL");
    }
    if [
        Some(url),
        meta.etag.as_deref(),
        meta.last_modified.as_deref(),
    ]
    .into_iter()
    .flatten()
    .any(|value| value.len() > MAX_STRING_BYTES)
    {
        return Err("URL metadata string exceeds its size limit");
    }
    Ok(())
}

fn bounded_entries<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, UrlMeta>, D::Error> {
    struct Visitor;

    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = BTreeMap<String, UrlMeta>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(formatter, "at most {MAX_ENTRIES} URL metadata entries")
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut entries = BTreeMap::new();
            while let Some(LimitedString(url)) =
                map.next_key::<LimitedString<MAX_STRING_BYTES>>()?
            {
                if entries.len() >= MAX_ENTRIES {
                    return Err(serde::de::Error::custom("too many URL metadata entries"));
                }
                let meta = map.next_value()?;
                validate_entry(&url, &meta).map_err(serde::de::Error::custom)?;
                if entries.insert(url, meta).is_some() {
                    return Err(serde::de::Error::custom("duplicate URL metadata entry"));
                }
            }
            Ok(entries)
        }
    }

    deserializer.deserialize_map(Visitor)
}
