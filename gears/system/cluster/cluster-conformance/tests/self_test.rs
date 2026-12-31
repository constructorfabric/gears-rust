// Created: 2026-06-24 by Constructor Tech
//! Self-test: the conformance suites must pass against the known-correct
//! [`MemCache`] fixture. This proves the cache suite's assertions are
//! satisfiable (it doesn't reject a correct backend).
//!
//! The `run_leader_conformance`/`run_lock_conformance` suites are not
//! self-tested here as a whole against a concrete backend: this crate is a
//! dependency of every plugin (so its real `[dependencies]` stay limited to
//! `cluster-sdk`, deliberately excluding the `cluster` gear's SDK-default
//! backends), and it has no in-crate implementation of `LeaderElectionBackend`,
//! and of `DistributedLockBackend` only the [`SlowAcquireLock`] below, which
//! supports the single scenario SC-LOCK-005. The suites get their first real
//! exercise once a plugin (including the `cluster` gear's own
//! `CasBasedLeaderElectionBackend`, and `CasBasedDistributedLockBackend`,
//! already covered by `cluster/src/defaults/{leader,lock}_tests.rs`)
//! adopts them.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use cluster_conformance::fixture::MemCache;
use cluster_conformance::lock::scenario_lock_005;
use cluster_conformance::{
    ScenarioBackend, TimeControl, run_cache_conformance, run_restart_conformance,
    run_watch_lifecycle_conformance,
};
use cluster_sdk::ClusterCacheBackend;
use cluster_sdk::error::ClusterError;
use cluster_sdk::lock::{DistributedLockBackend, LockFeatures, LockGuard, LockRequest};

#[tokio::test]
async fn cache_suite_passes_against_memcache() {
    run_cache_conformance(
        || async {
            ScenarioBackend::bare(MemCache::linearizable() as Arc<dyn ClusterCacheBackend>)
        },
        TimeControl::Virtual,
    )
    .await;
}

#[tokio::test]
async fn cache_suite_passes_against_a_watchless_memcache() {
    // A watchless fixture (features().watch == false, watch() -> Unsupported)
    // must satisfy the suite: the exact-watch scenarios (010/012/015) are
    // capability-gated, and SC-CACHE-012 asserts the Unsupported contract. This
    // proves a real watchless backend (e.g. redis watch_mode: disabled) passes
    // cache conformance rather than panicking on `.expect("watch")`.
    run_cache_conformance(
        || async {
            ScenarioBackend::bare(
                MemCache::linearizable_without_watch() as Arc<dyn ClusterCacheBackend>
            )
        },
        TimeControl::Virtual,
    )
    .await;
}

#[tokio::test]
async fn restart_suite_passes() {
    run_restart_conformance().await;
}

#[tokio::test]
async fn watch_lifecycle_suite_passes() {
    run_watch_lifecycle_conformance().await;
}

/// A lock for one uncontended holder, whose acquire takes `acquire_takes`.
///
/// It counts the lease as the k8s guard does: from before the acquire starts,
/// and a renew past that deadline is refused.
struct SlowAcquireLock {
    acquire_takes: Duration,
}

#[async_trait]
impl DistributedLockBackend for SlowAcquireLock {
    fn features(&self) -> LockFeatures {
        LockFeatures::new(true)
    }

    async fn try_lock(&self, name: &str, ttl: Duration) -> Result<LockGuard, ClusterError> {
        let mut deadline = Instant::now() + ttl;
        tokio::time::sleep(self.acquire_takes).await;
        let (mut commands, guard) = LockGuard::channel(name.to_owned(), 1);
        let name = name.to_owned();
        tokio::spawn(async move {
            while let Some(request) = commands.recv().await {
                match request {
                    LockRequest::Renew { new_ttl, responder } => {
                        let now = Instant::now();
                        if deadline <= now {
                            responder
                                .respond(Err(ClusterError::LockExpired { name: name.clone() }));
                        } else {
                            deadline = now + new_ttl;
                            responder.respond(Ok(()));
                        }
                    }
                    LockRequest::Release { responder } => {
                        responder.respond(Ok(()));
                        return;
                    }
                }
            }
        });
        Ok(guard)
    }

    async fn lock(
        &self,
        _name: &str,
        _ttl: Duration,
        _timeout: Duration,
    ) -> Result<LockGuard, ClusterError> {
        Err(ClusterError::Unsupported {
            feature: "blocking lock",
        })
    }
}

#[tokio::test]
async fn the_renew_scenario_passes_over_a_lock_whose_acquire_is_slow() {
    // Longer than the 1 s lease that the scenario renews to under `Real`.
    let lock = SlowAcquireLock {
        acquire_takes: Duration::from_millis(1200),
    };
    scenario_lock_005(Arc::new(lock), TimeControl::Real).await;
}
