//! Totals of list requests (`totalItems`), kept between requests. Counting every matching row
//! is most of a list's cost (all of the rows, against a page of them), and most lists are read
//! far more often than their collections change.
//!
//! An entry is keyed by the count's exact SQL and parameter values, so it's only ever served
//! for the same filter, rule and caller (rules put the caller's id, and anything else they
//! read, in the parameters). It holds while the generations it was counted at are current: the
//! one of each collection the count reads (its own, and those its rule and filter join), and
//! the one of all data.
//!
//! A collection's generation moves on every change of its data that names it: this instance's
//! own writes at commit, and the events the realtime triggers record for every write, from any
//! instance or program, as the reader here reads them. The generation of all data moves on
//! changes that don't say where they were: SQL a hook or the SQL console ran, truncates,
//! restores, imports and collection changes. The generations are read before counting, so a
//! write committed during the count leaves the entry stale rather than wrong. As a safety net
//! for changes nothing reports, entries also expire after [`TTL`]. Never cached: counts over
//! view collections (their queries may read any table) and SQL that depends on the request's
//! time (`@now`, `strftime()`).

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How long an entry is trusted at most, whatever the generation says.
pub const TTL: Duration = Duration::from_secs(5);
/// Entries kept at most; past it, the expired and stale ones go, then all.
const MAX_ENTRIES: usize = 4096;
/// Longer keys (SQL and parameters) aren't cached.
const MAX_KEY: usize = 8 << 10;

/// The generations a count was made at: of all data, and of each collection it reads (in the
/// order of [`Entry::collections`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    all: u64,
    collections: Vec<u64>,
}

struct Entry {
    /// The ids of the collections the count reads.
    collections: Vec<String>,
    stamp: Stamp,
    at: Instant,
    count: i64,
}

pub struct CountCache {
    /// How long an entry is trusted at most, in milliseconds ([`TTL`] but in tests).
    ttl: AtomicU64,
    /// The generation of all data.
    generation: AtomicU64,
    /// The generation of each collection's data, by id (0 until it changes).
    collections: Mutex<HashMap<String, u64>>,
    entries: Mutex<HashMap<String, Entry>>,
}

impl Default for CountCache {
    fn default() -> Self {
        Self {
            ttl: AtomicU64::new(TTL.as_millis() as u64),
            generation: AtomicU64::default(),
            collections: Mutex::default(),
            entries: Mutex::default(),
        }
    }
}

impl CountCache {
    /// Trusts entries for `ttl` instead of [`TTL`] (for tests that must not see an entry
    /// expire on its own).
    pub fn set_ttl(&self, ttl: Duration) {
        self.ttl.store(
            ttl.as_millis().try_into().unwrap_or(u64::MAX),
            Ordering::Relaxed,
        );
    }

    /// The current generations of a count over `collections` (ids), read before counting
    /// (see the module docs).
    pub fn stamp(&self, collections: &[String]) -> Stamp {
        // (each generation only has to be read before the count: a change after either read
        // leaves the stamp old)
        let all = self.generation.load(Ordering::Acquire);
        let generations = self.collections.lock().expect("count cache lock");
        Stamp {
            all,
            collections: collections
                .iter()
                .map(|id| generations.get(id).copied().unwrap_or(0))
                .collect(),
        }
    }

    /// Records that data changed where nothing says: every entry becomes stale.
    pub fn changed(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Records that the data of the collection `id` changed: the entries that read it become
    /// stale.
    pub fn changed_in(&self, id: &str) {
        let mut generations = self.collections.lock().expect("count cache lock");
        match generations.get_mut(id) {
            Some(generation) => *generation += 1,
            None => {
                generations.insert(id.to_string(), 1);
            }
        }
    }

    /// The key of a count: its SQL and its parameters, unambiguously (a parameter can't
    /// imitate the separator, since lengths come first).
    pub fn key(sql: &str, params: &[Option<String>]) -> Option<String> {
        let mut key = String::with_capacity(sql.len() + 16 * params.len() + 8);
        key.push_str(&sql.len().to_string());
        key.push(':');
        key.push_str(sql);
        for p in params {
            match p {
                Some(v) => {
                    key.push_str(&format!("|{}:", v.len()));
                    key.push_str(v);
                }
                None => key.push_str("|-"),
            }
        }
        (key.len() <= MAX_KEY).then_some(key)
    }

    fn current(&self, entry: &Entry) -> bool {
        let ttl = Duration::from_millis(self.ttl.load(Ordering::Relaxed));
        entry.at.elapsed() < ttl && entry.stamp == self.stamp(&entry.collections)
    }

    pub fn get(&self, key: &str) -> Option<i64> {
        let entries = self.entries.lock().expect("count cache lock");
        entries
            .get(key)
            .filter(|e| self.current(e))
            .map(|e| e.count)
    }

    /// Keeps a count over `collections` made at `stamp` (read before the count ran).
    pub fn put(&self, key: String, collections: Vec<String>, stamp: Stamp, count: i64) {
        if stamp != self.stamp(&collections) {
            return;
        }
        let mut entries = self.entries.lock().expect("count cache lock");
        if entries.len() >= MAX_ENTRIES {
            entries.retain(|_, e| self.current(e));
            if entries.len() >= MAX_ENTRIES {
                entries.clear();
            }
        }
        entries.insert(
            key,
            Entry {
                collections,
                stamp,
                at: Instant::now(),
                count,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| id.to_string()).collect()
    }

    fn put(cache: &CountCache, key: &str, collections: &[&str], count: i64) {
        let collections = ids(collections);
        let stamp = cache.stamp(&collections);
        cache.put(key.to_string(), collections, stamp, count);
    }

    #[test]
    fn served_until_data_changes() {
        let cache = CountCache::default();
        let key = CountCache::key("SELECT count(*)", &[Some("a".into())]).unwrap();
        assert_eq!(cache.get(&key), None);
        put(&cache, &key, &["c1"], 42);
        assert_eq!(cache.get(&key), Some(42));
        cache.changed();
        assert_eq!(cache.get(&key), None);
    }

    #[test]
    fn a_change_drops_only_the_counts_that_read_its_collection() {
        let cache = CountCache::default();
        put(&cache, "own", &["c1"], 1);
        put(&cache, "joined", &["c2", "c1"], 2);
        put(&cache, "other", &["c3"], 3);
        cache.changed_in("c1");
        assert_eq!(cache.get("own"), None);
        assert_eq!(cache.get("joined"), None);
        assert_eq!(cache.get("other"), Some(3));
        cache.changed_in("c3");
        assert_eq!(cache.get("other"), None);
    }

    #[test]
    fn a_count_overtaken_by_a_write_isnt_kept() {
        let cache = CountCache::default();
        for change in [
            CountCache::changed as fn(&CountCache),
            |cache: &CountCache| cache.changed_in("c1"),
        ] {
            let collections = ids(&["c1"]);
            let stamp = cache.stamp(&collections);
            // a write commits while the count runs
            change(&cache);
            cache.put("q".into(), collections, stamp, 1);
            assert_eq!(cache.get("q"), None);
        }
    }

    #[test]
    fn keys_are_unambiguous() {
        let key = |p: &[Option<String>]| CountCache::key("q", p).unwrap();
        assert_ne!(
            key(&[Some("a|1:b".into())]),
            key(&[Some("a".into()), Some("b".into())])
        );
        assert_ne!(key(&[None]), key(&[Some("-".into())]));
        assert_ne!(key(&[Some(String::new())]), key(&[]));
        assert!(CountCache::key(&"x".repeat(MAX_KEY), &[]).is_none());
    }

    #[test]
    fn bounded() {
        let cache = CountCache::default();
        for i in 0..MAX_ENTRIES + 10 {
            put(&cache, &format!("k{i}"), &["c1"], 1);
        }
        assert!(cache.entries.lock().unwrap().len() <= MAX_ENTRIES);
    }
}
