// Created: 2026-06-11 by Constructor Tech
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use super::PollingPrefixWatch;
use crate::cache::ScopedCacheBackend;
use crate::cache::backend::ClusterCacheBackend;
use crate::cache::types::{
    CacheConsistency, CacheEntry, CacheEvent, CacheFeatures, PutRequest, Ttl,
};
use crate::cache::watch::{CacheWatch, CacheWatchEvent, MAX_WATCH_VALUE_BYTES};
use crate::error::ClusterError;

const TICK: Duration = Duration::from_millis(100);

/// A minimal in-memory cache supporting `put`/`get`/`delete`/`scan_prefix`,
/// declaring no native prefix watch (the polyfill's target case). Counts
/// `scan_prefix` calls so a test can prove the polling task stops.
struct PollTestCache {
    map: Mutex<HashMap<String, CacheEntry>>,
    scans: AtomicUsize,
    gets: AtomicUsize,
}

impl PollTestCache {
    fn new() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
            scans: AtomicUsize::new(0),
            gets: AtomicUsize::new(0),
        }
    }

    fn set(&self, key: &str, version: u64) {
        self.set_value(key, version, Vec::new());
    }

    fn set_value(&self, key: &str, version: u64, value: Vec<u8>) {
        self.map
            .lock()
            .expect("lock")
            .insert(key.to_owned(), CacheEntry { value, version });
    }

    fn remove(&self, key: &str) {
        self.map.lock().expect("lock").remove(key);
    }

    fn scans(&self) -> usize {
        self.scans.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ClusterCacheBackend for PollTestCache {
    fn consistency(&self) -> CacheConsistency {
        CacheConsistency::Linearizable
    }

    fn features(&self) -> CacheFeatures {
        CacheFeatures::new(false)
    }

    async fn get(&self, key: &str) -> Result<Option<CacheEntry>, ClusterError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        Ok(self.map.lock().expect("lock").get(key).cloned())
    }

    async fn put(&self, _req: PutRequest<'_>) -> Result<(), ClusterError> {
        Err(ClusterError::Unsupported { feature: "put" })
    }

    async fn delete(&self, _key: &str) -> Result<bool, ClusterError> {
        Err(ClusterError::Unsupported { feature: "delete" })
    }

    async fn contains(&self, _key: &str) -> Result<bool, ClusterError> {
        Err(ClusterError::Unsupported {
            feature: "contains",
        })
    }

    async fn put_if_absent(
        &self,
        _req: PutRequest<'_>,
    ) -> Result<Option<CacheEntry>, ClusterError> {
        Err(ClusterError::Unsupported {
            feature: "put_if_absent",
        })
    }

    async fn compare_and_swap(
        &self,
        _key: &str,
        _expected_version: u64,
        _new_value: &[u8],
        _ttl: Ttl,
    ) -> Result<CacheEntry, ClusterError> {
        Err(ClusterError::Unsupported {
            feature: "compare_and_swap",
        })
    }

    async fn watch(&self, _key: &str) -> Result<CacheWatch, ClusterError> {
        Err(ClusterError::Unsupported { feature: "watch" })
    }

    async fn watch_prefix(&self, _prefix: &str) -> Result<CacheWatch, ClusterError> {
        Err(ClusterError::Unsupported {
            feature: "prefix_watch",
        })
    }

    async fn scan_prefix(&self, prefix: &str) -> Result<Vec<String>, ClusterError> {
        self.scans.fetch_add(1, Ordering::SeqCst);
        Ok(self
            .map
            .lock()
            .expect("lock")
            .keys()
            .filter(|k| k.starts_with(prefix))
            .cloned()
            .collect())
    }
}

/// Awaits the next `Event` payload, panicking on a lifecycle/terminal signal.
async fn next_event(watch: &mut CacheWatch) -> CacheEvent {
    match watch.recv().await {
        Some(CacheWatchEvent::Event(event)) => event,
        other => panic!("expected an Event, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn emits_changed_for_initial_keys_then_deleted_on_removal() {
    let cache = Arc::new(PollTestCache::new());
    cache.set_value("p/a", 1, b"key-only".to_vec());
    cache.set("p/b", 1);
    let mut watch = PollingPrefixWatch::spawn(
        Arc::clone(&cache) as Arc<dyn ClusterCacheBackend>,
        "p/",
        TICK,
    );
    // The first tick fires immediately and reports both initial keys as
    // Changed (order is unspecified — the snapshot is a HashMap).
    let mut initial = Vec::new();
    for _ in 0..2 {
        match next_event(&mut watch).await {
            CacheEvent::Changed { key } => initial.push(key),
            other => panic!("expected Changed, got {other:?}"),
        }
    }
    initial.sort();
    assert_eq!(initial, ["p/a", "p/b"]);

    // Remove a key; the next tick reports it as Deleted (full backend key),
    // and the unchanged key produces no event.
    cache.remove("p/a");
    tokio::time::advance(TICK).await;
    assert_eq!(
        next_event(&mut watch).await,
        CacheEvent::Deleted {
            key: "p/a".to_owned()
        }
    );
}

#[tokio::test(start_paused = true)]
async fn valued_poll_reuses_scoped_reads_and_detects_recreated_entry() {
    let cache = Arc::new(PollTestCache::new());
    cache.set_value("scope/p/lease/a", 1, b"old".to_vec());
    cache.set_value("scope/p/lease/large", 1, vec![0; MAX_WATCH_VALUE_BYTES + 1]);
    cache.set_value("scope/p/meta", 1, b"metadata".to_vec());

    let scoped = Arc::new(ScopedCacheBackend::new(
        Arc::clone(&cache) as Arc<dyn ClusterCacheBackend>,
        "scope/".to_owned(),
    ));
    let mut watch = PollingPrefixWatch::spawn_with_values(scoped, "p/", "p/lease/", TICK);
    let mut key_only = Vec::new();
    for _ in 0..3 {
        match watch.recv().await {
            Some(CacheWatchEvent::ChangedWithValue { key, entry }) => {
                assert_eq!(key, "p/lease/a");
                assert_eq!(entry.version, 1);
                assert_eq!(entry.value, b"old");
            }
            Some(CacheWatchEvent::Event(CacheEvent::Changed { key })) => key_only.push(key),
            other => panic!("expected change event, got {other:?}"),
        }
    }
    key_only.sort();
    assert_eq!(key_only, ["p/lease/large", "p/meta"]);
    assert_eq!(cache.gets.load(Ordering::SeqCst), 3);

    cache.remove("scope/p/lease/a");
    cache.set_value("scope/p/lease/a", 1, b"new".to_vec());
    tokio::time::advance(TICK).await;
    assert!(matches!(
        watch.recv().await,
        Some(CacheWatchEvent::ChangedWithValue { key, entry })
            if key == "p/lease/a" && entry.version == 1 && entry.value == b"new"
    ));
    assert_eq!(cache.gets.load(Ordering::SeqCst), 6);
}

#[tokio::test(start_paused = true)]
async fn dropping_the_watch_stops_the_polling_task() {
    let cache = Arc::new(PollTestCache::new());
    cache.set("p/a", 1);
    let watch = PollingPrefixWatch::spawn(
        Arc::clone(&cache) as Arc<dyn ClusterCacheBackend>,
        "p/",
        TICK,
    );
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    // Drop the consumer; the next tick scans once, fails to send, and returns.
    drop(watch);
    tokio::time::advance(TICK).await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    let baseline = cache.scans();

    // Further intervals must not scan — the task has stopped.
    for _ in 0..5 {
        tokio::time::advance(TICK).await;
        tokio::task::yield_now().await;
    }
    assert_eq!(
        cache.scans(),
        baseline,
        "polling task must stop once the watch is dropped"
    );
}

#[tokio::test(start_paused = true)]
async fn surfaces_a_backend_error_as_closed() {
    // A cache whose `scan_prefix` errors closes the synthesized watch.
    struct FailingCache;
    #[async_trait]
    impl ClusterCacheBackend for FailingCache {
        fn consistency(&self) -> CacheConsistency {
            CacheConsistency::Linearizable
        }
        fn features(&self) -> CacheFeatures {
            CacheFeatures::new(false)
        }
        async fn get(&self, _key: &str) -> Result<Option<CacheEntry>, ClusterError> {
            Ok(None)
        }
        async fn put(&self, _req: PutRequest<'_>) -> Result<(), ClusterError> {
            Ok(())
        }
        async fn delete(&self, _key: &str) -> Result<bool, ClusterError> {
            Ok(false)
        }
        async fn contains(&self, _key: &str) -> Result<bool, ClusterError> {
            Ok(false)
        }
        async fn put_if_absent(
            &self,
            _req: PutRequest<'_>,
        ) -> Result<Option<CacheEntry>, ClusterError> {
            Ok(None)
        }
        async fn compare_and_swap(
            &self,
            _key: &str,
            _expected_version: u64,
            _new_value: &[u8],
            _ttl: Ttl,
        ) -> Result<CacheEntry, ClusterError> {
            Err(ClusterError::Unsupported {
                feature: "compare_and_swap",
            })
        }
        async fn watch(&self, _key: &str) -> Result<CacheWatch, ClusterError> {
            Err(ClusterError::Unsupported { feature: "watch" })
        }
        async fn watch_prefix(&self, _prefix: &str) -> Result<CacheWatch, ClusterError> {
            Err(ClusterError::Unsupported {
                feature: "prefix_watch",
            })
        }
        async fn scan_prefix(&self, _prefix: &str) -> Result<Vec<String>, ClusterError> {
            Err(ClusterError::Unsupported {
                feature: "scan_prefix",
            })
        }
    }

    let mut watch = PollingPrefixWatch::spawn(
        Arc::new(FailingCache) as Arc<dyn ClusterCacheBackend>,
        "p/",
        TICK,
    );
    match watch.recv().await {
        Some(CacheWatchEvent::Closed(ClusterError::Unsupported { feature })) => {
            assert_eq!(feature, "scan_prefix");
        }
        other => panic!("expected Closed(Unsupported), got {other:?}"),
    }
}

#[tokio::test]
async fn zero_interval_closes_instead_of_panicking() {
    // A zero interval would panic `tokio::time::interval`; the watch must
    // instead surface a single non-retryable terminal close.
    let cache = Arc::new(PollTestCache::new());
    let mut watch = PollingPrefixWatch::spawn(
        Arc::clone(&cache) as Arc<dyn ClusterCacheBackend>,
        "p/",
        Duration::ZERO,
    );
    assert!(matches!(
        watch.recv().await,
        Some(CacheWatchEvent::Closed(ClusterError::InvalidConfig { .. }))
    ));
    assert!(watch.recv().await.is_none(), "the watch is terminal");
    assert_eq!(cache.scans(), 0, "no polling occurs for a zero interval");
}
