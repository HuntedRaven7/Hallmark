//! In-memory conditional-request cache (ETag / `If-None-Match`).
//!
//! Caches successful `GET` responses that carry a validator (`ETag` or `Last-Modified`).
//! The next request to the same URL and scope sends `If-None-Match` / `If-Modified-Since`;
//! a `304 Not Modified` response returns the cached body without re-downloading it.
//! Nothing is written to disk, and cache keys never include credentials.

use std::collections::{HashMap, VecDeque};

/// A cached response body and its validators.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheEntry {
    /// The response's `ETag`, if any.
    pub etag: Option<String>,
    /// The response's `Last-Modified`, if any.
    pub last_modified: Option<String>,
    /// The response's `Content-Type`, if any.
    pub content_type: Option<String>,
    /// The HTTP status of the original response (always 2xx).
    pub status: u16,
    /// The raw response body.
    pub body: Vec<u8>,
}

impl CacheEntry {
    /// Whether this entry has a validator usable for a conditional request.
    pub fn has_validator(&self) -> bool {
        self.etag.is_some() || self.last_modified.is_some()
    }
}

/// Counters exposed for diagnostics and UI "cached" indicators.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    /// Number of entries currently held.
    pub entries: usize,
    /// Number of requests that sent a conditional validator.
    pub conditional_requests: usize,
    /// Number of `304 Not Modified` responses served from the cache.
    pub not_modified: usize,
    /// Total cached body bytes.
    pub bytes: usize,
}

/// Bounded FIFO cache of validated responses.
#[derive(Debug)]
pub struct ETagCache {
    entries: HashMap<String, CacheEntry>,
    order: VecDeque<String>,
    capacity: usize,
    stats: CacheStats,
}

impl ETagCache {
    /// Create a cache holding at most `capacity` entries.
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            capacity,
            stats: CacheStats::default(),
        }
    }

    /// Look up a cached entry by key.
    pub fn get(&self, key: &str) -> Option<&CacheEntry> {
        self.entries.get(key)
    }

    /// Store `entry` under `key`, evicting the oldest entry when at capacity.
    pub fn insert(&mut self, key: String, entry: CacheEntry) {
        if self.capacity == 0 {
            return;
        }
        if self.entries.remove(&key).is_none() {
            self.order.push_back(key.clone());
        }
        self.entries.insert(key, entry);
        while self.entries.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
        self.refresh_stats();
    }

    /// Remove one key, returning whether it existed.
    pub fn invalidate(&mut self, key: &str) -> bool {
        let removed = self.entries.remove(key).is_some();
        if removed {
            self.order.retain(|k| k != key);
            self.refresh_stats();
        }
        removed
    }

    /// Remove all entries whose key contains `url_fragment` (used after mutations).
    pub fn invalidate_containing(&mut self, url_fragment: &str) -> usize {
        let doomed: Vec<String> = self
            .entries
            .keys()
            .filter(|k| k.contains(url_fragment))
            .cloned()
            .collect();
        let count = doomed.len();
        for key in doomed {
            self.invalidate(&key);
        }
        count
    }

    /// Drop every cached entry (counters are preserved).
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.refresh_stats();
    }

    /// Record that a conditional validator was sent.
    pub fn record_conditional(&mut self) {
        self.stats.conditional_requests += 1;
    }

    /// Record that a `304 Not Modified` response was served from this cache.
    pub fn record_not_modified(&mut self) {
        self.stats.not_modified += 1;
    }

    /// Snapshot of cache counters.
    pub fn stats(&self) -> CacheStats {
        self.stats
    }

    fn refresh_stats(&mut self) {
        self.stats.entries = self.entries.len();
        self.stats.bytes = self.entries.values().map(|e| e.body.len()).sum();
    }
}
