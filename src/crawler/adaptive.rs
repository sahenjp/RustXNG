use crate::crawl::ChangeFreq;

use super::metadata::UrlMetaStore;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AdaptivePolicy {
    pub min_interval_secs: u64,
    pub max_interval_secs: u64,
    pub default_interval_secs: u64,
    pub grow_factor: f64,
    pub shrink_factor: f64,
}

impl Default for AdaptivePolicy {
    fn default() -> Self {
        Self {
            min_interval_secs: 15 * 60,
            max_interval_secs: 365 * 86_400,
            default_interval_secs: 86_400,
            grow_factor: 1.5,
            shrink_factor: 0.5,
        }
    }
}

impl AdaptivePolicy {
    pub(crate) fn initial_interval(&self, hint: Option<ChangeFreq>) -> u64 {
        self.clamp_interval(match hint {
            Some(ChangeFreq::Always) => self.min_interval_secs,
            Some(ChangeFreq::Hourly) => 3_600,
            Some(ChangeFreq::Daily) => 86_400,
            Some(ChangeFreq::Weekly) => 7 * 86_400,
            Some(ChangeFreq::Monthly) => 30 * 86_400,
            Some(ChangeFreq::Yearly) => 365 * 86_400,
            Some(ChangeFreq::Never) => self.max_interval_secs,
            None => self.default_interval_secs,
        })
    }

    pub(crate) fn after_change(&self, interval: u64, observed_delta: u64) -> u64 {
        let interval = self.clamp_interval(interval);
        let weight = if self.shrink_factor.is_finite() {
            self.shrink_factor.clamp(0.0, 1.0)
        } else {
            Self::default().shrink_factor
        };
        // The check only gives an upper bound on when the change happened.
        let target = (observed_delta as f64).min(interval as f64 / 2.0);
        let estimate = (1.0 - weight) * interval as f64 + weight * target;
        self.clamp_interval(estimate.floor() as u64)
    }

    pub(crate) fn after_unchanged(&self, interval: u64) -> u64 {
        let factor = if self.grow_factor.is_finite() {
            self.grow_factor.max(1.0)
        } else {
            Self::default().grow_factor
        };
        self.clamp_interval((self.clamp_interval(interval) as f64 * factor).ceil() as u64)
    }

    fn clamp_interval(&self, interval: u64) -> u64 {
        let min = self.min_interval_secs.max(1);
        interval.clamp(min, self.max_interval_secs.max(min))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StorageBudget {
    pub max_bytes: Option<u64>,
    pub warn_ratio: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageVerdict {
    Ok,
    NearLimit,
    Exceeded { over_by: u64 },
}

impl StorageBudget {
    pub fn check(&self, current_bytes: u64) -> StorageVerdict {
        let Some(limit) = self.max_bytes else {
            return StorageVerdict::Ok;
        };
        if current_bytes > limit {
            return StorageVerdict::Exceeded {
                over_by: current_bytes - limit,
            };
        }
        let warn_ratio = if self.warn_ratio.is_finite() {
            self.warn_ratio.clamp(0.0, 1.0)
        } else {
            0.9
        };
        if current_bytes as f64 >= limit as f64 * warn_ratio {
            StorageVerdict::NearLimit
        } else {
            StorageVerdict::Ok
        }
    }

    /// Ranks the longest-unchanged pages first, then the least active.
    pub fn select_eviction_candidates(&self, store: &UrlMetaStore, count: usize) -> Vec<String> {
        if count == 0 {
            return Vec::new();
        }
        let mut entries: Vec<_> = store.entries().collect();
        entries.sort_unstable_by(|a, b| {
            (a.last_changed, a.change_count, a.last_checked, &a.url).cmp(&(
                b.last_changed,
                b.change_count,
                b.last_checked,
                &b.url,
            ))
        });
        entries
            .into_iter()
            .take(count)
            .map(|entry| entry.url.clone())
            .collect()
    }
}
