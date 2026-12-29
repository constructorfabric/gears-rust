use std::time::Duration;

use cluster_sdk::cache::types::{PutRequest, Ttl};
use cluster_sdk::{
    CacheConsistency, CacheEvent, CacheWatchEvent, ClusterCacheBackend, ClusterError,
    MAX_WATCH_VALUE_BYTES,
};
use tokio_util::sync::CancellationToken;

use super::StandaloneCache;

#[tokio::test]
async fn put_get_and_versioning() {
    let cache = StandaloneCache::new();
    assert_eq!(cache.consistency(), CacheConsistency::Linearizable);
    assert!(cache.features().prefix_watch());

    let Ok(Some(created)) = cache
        .put_if_absent(PutRequest {
            key: "k",
            value: b"a",
            ttl: Ttl::Indefinite,
        })
        .await
    else {
        panic!("first claim must create");
    };
    assert_eq!(created.version, 1);
    assert!(
        cache
            .put(PutRequest {
                key: "k",
                value: b"b",
                ttl: Ttl::Indefinite,
            })
            .await
            .is_ok()
    );
    let Ok(Some(entry)) = cache.get("k").await else {
        panic!("entry must be present");
    };
    assert_eq!(entry.version, 2);
    assert_eq!(entry.value, b"b");
}

#[tokio::test]
async fn opted_in_watch_receives_committed_selected_values_only() {
    let cache = StandaloneCache::new();
    let Ok(mut valued) = cache.watch_prefix_with_values("p/", "p/lease/").await else {
        panic!("valued watch must establish");
    };
    let Ok(mut ordinary) = cache.watch_prefix("p/").await else {
        panic!("ordinary watch must establish");
    };

    let key = "p/lease/a";
    assert!(matches!(
        cache
            .put_if_absent(PutRequest {
                key,
                value: b"old",
                ttl: Ttl::Indefinite
            })
            .await,
        Ok(Some(_))
    ));
    assert!(
        cache
            .compare_and_swap(key, 1, b"new", Ttl::Indefinite)
            .await
            .is_ok()
    );
    assert!(
        cache
            .compare_and_swap_value(key, b"new", b"renewed", Ttl::Indefinite)
            .await
            .is_ok()
    );

    for (version, value) in [(1, &b"old"[..]), (2, &b"new"[..]), (3, &b"renewed"[..])] {
        assert!(matches!(
            valued.recv().await,
            Some(CacheWatchEvent::ChangedWithValue { key: changed, entry })
                if changed == key && entry.version == version && entry.value == value
        ));
        assert!(matches!(
            ordinary.recv().await,
            Some(CacheWatchEvent::Event(CacheEvent::Changed { key: changed })) if changed == key
        ));
    }

    let oversized = vec![0; MAX_WATCH_VALUE_BYTES + 1];
    for (key, value) in [("p/meta", &b"metadata"[..]), (key, oversized.as_slice())] {
        assert!(
            cache
                .put(PutRequest {
                    key,
                    value,
                    ttl: Ttl::Indefinite
                })
                .await
                .is_ok()
        );
        assert!(matches!(
            valued.recv().await,
            Some(CacheWatchEvent::Event(CacheEvent::Changed { key: changed })) if changed == key
        ));
    }
    assert!(matches!(cache.delete(key).await, Ok(true)));
    assert!(matches!(
        valued.recv().await,
        Some(CacheWatchEvent::Event(CacheEvent::Deleted { key: changed })) if changed == key
    ));
}

#[tokio::test]
async fn deadline_guarded_cas_does_not_mutate_or_notify_after_cutoff() {
    let cache = StandaloneCache::new();
    let key = "lease/standalone";
    let ttl = Ttl::Indefinite;
    assert!(
        cache
            .put(PutRequest {
                key,
                value: b"old",
                ttl
            })
            .await
            .is_ok()
    );
    let Ok(mut watch) = cache.watch_prefix_with_values("lease/", "lease/").await else {
        panic!("watch must establish");
    };
    assert!(matches!(
        cache.compare_and_swap_value_before(key, b"old", b"late", ttl, 0).await,
        Err(ClusterError::CasConflict { current: Some(entry), .. })
            if entry.version == 1 && entry.value == b"old"
    ));
    assert!(matches!(
        cache.compare_and_swap_value_before(key, b"old", b"renewed", ttl, u64::MAX).await,
        Ok(entry) if entry.version == 2 && entry.value == b"renewed"
    ));
    assert!(matches!(
        watch.recv().await,
        Some(CacheWatchEvent::ChangedWithValue { key: changed, entry })
            if changed == key && entry.version == 2 && entry.value == b"renewed"
    ));
}

#[tokio::test(start_paused = true)]
async fn sweeper_expires_and_emits_then_stops_on_cancel() {
    let cache = StandaloneCache::new();
    let shutdown = CancellationToken::new();
    let sweeper = cache.spawn_sweeper(Duration::from_millis(25), shutdown.clone());

    let Ok(mut watch) = cache.watch("k").await else {
        panic!("watch must establish");
    };
    assert!(
        cache
            .put(PutRequest {
                key: "k",
                value: b"a",
                ttl: Ttl::Of(Duration::from_secs(10)),
            })
            .await
            .is_ok()
    );
    assert!(matches!(
        watch.recv().await,
        Some(CacheWatchEvent::Event(CacheEvent::Changed { .. }))
    ));

    tokio::time::advance(Duration::from_secs(11)).await;
    tokio::task::yield_now().await;
    assert!(matches!(
        watch.recv().await,
        Some(CacheWatchEvent::Event(CacheEvent::Expired { .. }))
    ));

    // Cancelling stops the sweeper task.
    shutdown.cancel();
    assert!(sweeper.await.is_ok(), "sweeper must exit on cancellation");
}

#[tokio::test]
async fn shutdown_closes_active_watches_and_rejects_later_ops() {
    let cache = StandaloneCache::new();
    let Ok(mut exact) = cache.watch("k").await else {
        panic!("exact watch must establish");
    };
    let Ok(mut prefix) = cache.watch_prefix("svc/").await else {
        panic!("prefix watch must establish");
    };

    cache.shutdown();

    // Every active watch observes a terminal Closed(Shutdown).
    assert!(matches!(
        exact.recv().await,
        Some(CacheWatchEvent::Closed(ClusterError::Shutdown))
    ));
    assert!(matches!(
        prefix.recv().await,
        Some(CacheWatchEvent::Closed(ClusterError::Shutdown))
    ));

    // Post-shutdown mutating ops are rejected so a racing op cannot
    // resurrect a watcher.
    assert!(matches!(
        cache
            .put(PutRequest {
                key: "k",
                value: b"v",
                ttl: Ttl::Indefinite,
            })
            .await,
        Err(ClusterError::Shutdown)
    ));
    assert!(matches!(
        cache.delete("k").await,
        Err(ClusterError::Shutdown)
    ));
    assert!(matches!(
        cache
            .put_if_absent(PutRequest {
                key: "k",
                value: b"v",
                ttl: Ttl::Indefinite,
            })
            .await,
        Err(ClusterError::Shutdown)
    ));
    assert!(matches!(
        cache.compare_and_swap("k", 1, b"v", Ttl::Indefinite).await,
        Err(ClusterError::Shutdown)
    ));
    // New watches are rejected too.
    assert!(matches!(
        cache.watch("k").await,
        Err(ClusterError::Shutdown)
    ));
    assert!(matches!(
        cache.watch_prefix("svc/").await,
        Err(ClusterError::Shutdown)
    ));
    // Reads stay live (harmless and cannot resurrect a watcher).
    assert!(cache.get("k").await.is_ok());
    assert!(cache.contains("k").await.is_ok());
}

#[tokio::test]
async fn compare_and_swap_increments_on_matching_version() {
    let cache = StandaloneCache::new();
    let Ok(Some(created)) = cache
        .put_if_absent(PutRequest {
            key: "k",
            value: b"a",
            ttl: Ttl::Indefinite,
        })
        .await
    else {
        panic!("first claim must create");
    };
    assert_eq!(created.version, 1);

    let Ok(swapped) = cache
        .compare_and_swap("k", created.version, b"b", Ttl::Indefinite)
        .await
    else {
        panic!("a matching version must succeed");
    };
    assert_eq!(swapped.version, 2);
    assert_eq!(swapped.value, b"b");

    let Ok(Some(entry)) = cache.get("k").await else {
        panic!("entry must be present");
    };
    assert_eq!(entry.version, 2);
    assert_eq!(entry.value, b"b");
}

#[tokio::test]
async fn compare_and_swap_conflicts_on_version_mismatch() {
    let cache = StandaloneCache::new();
    let Ok(Some(created)) = cache
        .put_if_absent(PutRequest {
            key: "k",
            value: b"a",
            ttl: Ttl::Indefinite,
        })
        .await
    else {
        panic!("first claim must create");
    };

    let stale_version = created.version + 1;
    let result = cache
        .compare_and_swap("k", stale_version, b"b", Ttl::Indefinite)
        .await;
    assert!(
        matches!(
            result,
            Err(ClusterError::CasConflict { current: Some(current), .. }) if current.version == created.version
        ),
        "a version mismatch must report the current entry, not silently apply"
    );

    // The value must be untouched.
    let Ok(Some(entry)) = cache.get("k").await else {
        panic!("entry must be present");
    };
    assert_eq!(entry.value, b"a");
}

#[tokio::test]
async fn compare_and_swap_conflicts_on_absent_key() {
    let cache = StandaloneCache::new();
    let result = cache
        .compare_and_swap("missing", 1, b"b", Ttl::Indefinite)
        .await;
    assert!(
        matches!(result, Err(ClusterError::CasConflict { current: None, .. })),
        "an absent key must report no current entry"
    );
}

#[tokio::test]
async fn compare_and_delete_removes_on_matching_value_and_emits_deleted() {
    let cache = StandaloneCache::new();
    assert!(
        cache
            .put(PutRequest {
                key: "k",
                value: b"a",
                ttl: Ttl::Indefinite,
            })
            .await
            .is_ok()
    );
    let Ok(mut watch) = cache.watch("k").await else {
        panic!("watch must establish");
    };

    let Ok(true) = cache.compare_and_delete("k", b"a").await else {
        panic!("a matching value must delete");
    };
    assert!(matches!(
        watch.recv().await,
        Some(CacheWatchEvent::Event(CacheEvent::Deleted { .. }))
    ));
    assert!(cache.get("k").await.expect("get succeeds").is_none());
}

#[tokio::test]
async fn compare_and_delete_is_a_no_op_on_value_mismatch() {
    let cache = StandaloneCache::new();
    assert!(
        cache
            .put(PutRequest {
                key: "k",
                value: b"a",
                ttl: Ttl::Indefinite,
            })
            .await
            .is_ok()
    );

    let Ok(false) = cache.compare_and_delete("k", b"different").await else {
        panic!("a value mismatch must not delete");
    };
    let Ok(Some(entry)) = cache.get("k").await else {
        panic!("entry must still be present");
    };
    assert_eq!(entry.value, b"a");
}

#[tokio::test]
async fn compare_and_delete_is_a_no_op_on_absent_key() {
    let cache = StandaloneCache::new();
    let Ok(false) = cache.compare_and_delete("missing", b"a").await else {
        panic!("an absent key must not delete");
    };
}

#[tokio::test]
async fn slow_watcher_never_blocks_writers_and_is_told_it_lagged() {
    let cache = StandaloneCache::new();
    // A watcher we deliberately never drain until the end.
    let Ok(mut watch) = cache.watch("k").await else {
        panic!("watch must establish");
    };

    // Fill the buffer exactly, then overflow it. Under a blocking broadcast
    // the overflowing writes would deadlock here (no consumer is draining);
    // with the non-blocking broadcast every write must complete promptly.
    let overflow: usize = 50;
    for _ in 0..(super::WATCH_CAPACITY + overflow) {
        assert!(
            cache
                .put(PutRequest {
                    key: "k",
                    value: b"v",
                    ttl: Ttl::Indefinite,
                })
                .await
                .is_ok(),
            "a slow watcher must not stall the write path"
        );
    }

    // Drain the buffered events to free space; the dropped count is held
    // until the next broadcast can deliver a Lagged notice.
    for _ in 0..super::WATCH_CAPACITY {
        assert!(matches!(
            watch.recv().await,
            Some(CacheWatchEvent::Event(CacheEvent::Changed { .. }))
        ));
    }

    // The next write flushes the coalesced lag notice ahead of its event.
    assert!(
        cache
            .put(PutRequest {
                key: "k",
                value: b"v",
                ttl: Ttl::Indefinite,
            })
            .await
            .is_ok()
    );
    assert!(
        matches!(watch.recv().await, Some(CacheWatchEvent::Lagged { dropped }) if dropped == overflow as u64),
        "consumer must be told exactly how many events it missed"
    );
    assert!(matches!(
        watch.recv().await,
        Some(CacheWatchEvent::Event(CacheEvent::Changed { .. }))
    ));
}
