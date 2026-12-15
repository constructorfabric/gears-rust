//! Bounded TTL cache backed by [`lru::LruCache`].
//!
//! Provides time-based expiry and least-recently-used eviction at capacity.
//! Used by both the JWKS cache and the OIDC Discovery cache.

use std::num::NonZeroUsize;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use lru::LruCache;

/// Cache entries expose their fetch timestamp for TTL expiry.
pub trait Timestamped {
    /// When this entry was fetched from the upstream source.
    fn fetched_at(&self) -> Instant;
}

/// Bounded in-memory cache with TTL expiry and least-recently-used eviction.
///
/// Entries are keyed by `String` (typically an issuer URL) and kept in an
/// [`LruCache`] under a short `std` lock: no `.await` and no I/O while it is
/// held. Storing a **new** key at capacity evicts the least recently used
/// entry; storing an existing key (refresh) replaces it. A read that returns
/// an entry makes it the most recently used; a miss, including an entry too
/// old for the read, leaves the order alone.
pub struct TtlCache<V> {
    inner: Mutex<LruCache<String, V>>,
    ttl: Duration,
    max_entries: NonZeroUsize,
    /// Names the cache in the eviction warning (e.g. `"JWKS"`).
    label: &'static str,
}

impl<V> std::fmt::Debug for TtlCache<V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TtlCache")
            .field("label", &self.label)
            .field("entries", &self.lock().len())
            .field("ttl", &self.ttl)
            .field("max_entries", &self.max_entries)
            .finish_non_exhaustive()
    }
}

impl<V> TtlCache<V> {
    fn lock(&self) -> MutexGuard<'_, LruCache<String, V>> {
        // Every critical section is a single lookup, promotion, push or pop,
        // so a panic inside one cannot leave the cache inconsistent.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<V: Timestamped + Clone> TtlCache<V> {
    /// Create a new cache named `label`, with the given TTL and maximum
    /// entry count.
    ///
    /// `max_entries` is clamped to at least 1.
    pub(crate) fn new(label: &'static str, ttl: Duration, max_entries: usize) -> Self {
        let max_entries = NonZeroUsize::new(max_entries).unwrap_or(NonZeroUsize::MIN);
        Self {
            inner: Mutex::new(LruCache::sparse(max_entries)),
            ttl,
            max_entries,
            label,
        }
    }

    /// Return a fresh (non-expired) entry, or `None` if absent or stale.
    pub(crate) fn get_fresh(&self, key: &str) -> Option<V> {
        self.get_if_age_at_most(key, self.ttl)
    }

    /// Return a cached entry only if its fetched age is no greater than `max_age`.
    pub(crate) fn get_if_age_at_most(&self, key: &str, max_age: Duration) -> Option<V> {
        let mut cache = self.lock();
        let value = cache
            .peek(key)
            .filter(|value| value.fetched_at().elapsed() <= max_age)
            .cloned()?;
        cache.promote(key);
        Some(value)
    }

    /// Insert an entry, evicting the least recently used one if a **new**
    /// key is added at capacity. The entry becomes the most recently used.
    pub(crate) fn insert(&self, key: &str, value: V) {
        let displaced = self.lock().push(key.to_owned(), value);
        // `push` also hands back the previous value of a refreshed key.
        if displaced.is_some_and(|(displaced_key, _)| displaced_key != key) {
            // The key is not logged: a cache key can carry a client id or a
            // credential fingerprint.
            tracing::warn!(
                max_entries = self.max_entries.get(),
                "{} cache at capacity, evicting least-recently-used entry",
                self.label
            );
        }
    }

    /// Whether the cache contains an entry for the given key (possibly
    /// stale). Leaves the recency order alone.
    pub(crate) fn contains_key(&self, key: &str) -> bool {
        self.lock().contains(key)
    }

    /// Current number of entries in the cache.
    pub(crate) fn len(&self) -> usize {
        self.lock().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug)]
    struct Entry {
        ts: Instant,
    }

    impl Entry {
        fn new() -> Self {
            Self { ts: Instant::now() }
        }

        fn at(ts: Instant) -> Self {
            Self { ts }
        }
    }

    impl Timestamped for Entry {
        fn fetched_at(&self) -> Instant {
            self.ts
        }
    }

    fn ago(secs: u64) -> Instant {
        Instant::now()
            .checked_sub(Duration::from_secs(secs))
            .unwrap_or_else(Instant::now)
    }

    #[test]
    fn get_fresh_returns_non_expired_entry() {
        let cache = TtlCache::new("test", Duration::from_hours(1), 10);
        cache.insert("k", Entry::new());
        assert!(cache.get_fresh("k").is_some());
    }

    #[test]
    fn get_fresh_returns_none_for_expired_entry() {
        let cache = TtlCache::new("test", Duration::from_secs(0), 10);
        cache.insert("k", Entry::at(ago(1)));
        assert!(cache.get_fresh("k").is_none());
        assert!(cache.contains_key("k"), "a stale entry stays for fallback");
    }

    #[test]
    #[tracing_test::traced_test]
    fn eviction_removes_least_recently_used_on_new_key_at_capacity() {
        let cache: TtlCache<Entry> = TtlCache::new("test", Duration::from_hours(1), 2);
        cache.insert("old-SENTINEL", Entry::new());
        cache.insert("new", Entry::new());

        cache.insert("third", Entry::new());

        assert!(
            !cache.contains_key("old-SENTINEL"),
            "least recently used entry should be evicted"
        );
        assert!(cache.contains_key("new"));
        assert!(cache.contains_key("third"));
        assert_eq!(cache.len(), 2);
        assert!(logs_contain(
            "test cache at capacity, evicting least-recently-used entry"
        ));
        assert!(!logs_contain("SENTINEL"), "the evicted key is never logged");
    }

    #[test]
    fn cache_hit_updates_lru_position() {
        let cache: TtlCache<Entry> = TtlCache::new("test", Duration::from_hours(1), 2);
        cache.insert("a", Entry::new());
        cache.insert("b", Entry::new());

        assert!(cache.get_fresh("a").is_some());
        cache.insert("c", Entry::new());

        assert!(
            cache.contains_key("a"),
            "recently accessed entry should remain"
        );
        assert!(
            !cache.contains_key("b"),
            "least recently used entry should be evicted"
        );
        assert!(cache.contains_key("c"));
    }

    #[test]
    fn stale_fallback_hit_updates_lru_position() {
        let cache: TtlCache<Entry> = TtlCache::new("test", Duration::from_secs(1), 2);
        cache.insert("a", Entry::at(ago(10)));
        cache.insert("b", Entry::new());

        assert!(
            cache
                .get_if_age_at_most("a", Duration::from_secs(60))
                .is_some()
        );
        cache.insert("c", Entry::new());

        assert!(cache.contains_key("a"), "the stale read used the entry");
        assert!(!cache.contains_key("b"));
    }

    #[test]
    fn a_miss_leaves_lru_position_alone() {
        let cache: TtlCache<Entry> = TtlCache::new("test", Duration::from_secs(1), 2);
        cache.insert("a", Entry::at(ago(10)));
        cache.insert("b", Entry::new());

        assert!(cache.get_fresh("a").is_none(), "too old to be fresh");
        assert!(
            cache
                .get_if_age_at_most("a", Duration::from_secs(5))
                .is_none(),
            "too old for the stale window"
        );
        assert!(cache.get_fresh("absent").is_none());
        cache.insert("c", Entry::new());

        assert!(
            !cache.contains_key("a"),
            "a miss does not make the entry recently used"
        );
        assert!(cache.contains_key("b"));
        assert!(cache.contains_key("c"));
    }

    #[test]
    fn contains_key_leaves_lru_position_alone() {
        let cache: TtlCache<Entry> = TtlCache::new("test", Duration::from_hours(1), 2);
        cache.insert("a", Entry::new());
        cache.insert("b", Entry::new());

        assert!(cache.contains_key("a"));
        cache.insert("c", Entry::new());

        assert!(!cache.contains_key("a"));
    }

    #[test]
    fn get_if_age_at_most_rejects_expired_stale_entry() {
        let cache: TtlCache<Entry> = TtlCache::new("test", Duration::from_secs(0), 10);
        cache.insert("k", Entry::at(ago(10)));

        assert!(
            cache
                .get_if_age_at_most("k", Duration::from_secs(5))
                .is_none()
        );
        assert!(
            cache
                .get_if_age_at_most("k", Duration::from_secs(15))
                .is_some()
        );
    }

    #[test]
    #[tracing_test::traced_test]
    fn refresh_existing_key_at_capacity_does_not_evict() {
        let cache: TtlCache<Entry> = TtlCache::new("test", Duration::from_hours(1), 2);
        cache.insert("a", Entry::at(ago(100)));
        cache.insert("b", Entry::new());

        cache.insert("a", Entry::new());

        assert!(cache.contains_key("a"));
        assert!(cache.contains_key("b"));
        assert_eq!(cache.len(), 2);
        assert!(!logs_contain("evicting"), "a refresh is not an eviction");
        assert!(
            cache.get_fresh("a").is_some(),
            "the refreshed entry is fresh"
        );
    }

    /// Regression: concurrent inserts of new keys once left far more entries
    /// than the limit.
    #[test]
    fn concurrent_inserts_of_new_keys_stay_bounded() {
        const THREADS: usize = 12;
        let cache: TtlCache<Entry> = TtlCache::new("test", Duration::from_hours(1), 3);
        let start = std::sync::Barrier::new(THREADS);
        std::thread::scope(|scope| {
            for thread in 0..THREADS {
                let (cache, start) = (&cache, &start);
                scope.spawn(move || {
                    start.wait();
                    for key in 0..80 {
                        cache.insert(&format!("{thread}-{key}"), Entry::new());
                    }
                });
            }
        });
        assert_eq!(cache.len(), 3);
    }

    #[test]
    fn max_entries_clamped_to_one() {
        let cache: TtlCache<Entry> = TtlCache::new("test", Duration::from_hours(1), 0);
        cache.insert("a", Entry::new());
        cache.insert("b", Entry::new());
        assert_eq!(cache.len(), 1);
        assert!(cache.contains_key("b"));
    }
}
