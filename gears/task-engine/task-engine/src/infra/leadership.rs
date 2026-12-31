//! Which background shards this instance works on.
//!
//! One lock of the cluster gear per shard, under the `task-engine` profile.
//! An instance works on the shards whose lock it holds. Two instances on one
//! shard are safe, because every background write is guarded by the row it
//! changes; the locks only keep them from doing the same reads. So the
//! locks are a hint: the database work done under one is not protected by
//! it, and does not need to be.
//!
//! A lock is a lease of [`LOCK_TTL`] that each look renews. A lease that
//! could not be renewed is given up and competed for again. An instance
//! that dies keeps its shards until its leases run out.
//!
//! The shards spread over the instances. Each instance says in the cluster
//! cache that it lives and counts the others ([`Presence`]), takes no more
//! than its share of the shards, `shards / instances` rounded up, and gives
//! up what it holds above it. An instance that cannot count the others
//! keeps its last count, and one that never could assumes it is alone.
//!
//! The cluster gear is optional. Without it, and while its locks do not
//! answer, an instance works on every shard: the background work goes on,
//! at the price of repeated reads. The count goes through the same cluster
//! as the locks, so an instance with a cluster of its own, one in process,
//! sees only itself and takes every shard. A `lock` backend that the
//! instances share needs a `cache` backend that they share too.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use cluster_sdk::cache::{PutRequest, Ttl};
use cluster_sdk::lock::LockGuard;
use cluster_sdk::{ClusterCacheV1, ClusterError, DistributedLockV1};
use tokio::sync::{Mutex, OnceCell};
use toolkit::client_hub::ClientHub;
use uuid::Uuid;

use crate::domain::repos::Leadership;
use crate::infra::ready_relay::TaskEngineProfile;

/// How long one call to the cluster may take.
const CALL_LIMIT: Duration = Duration::from_secs(2);
/// How often an instance looks at its shards again: says that it lives,
/// counts the others, renews its locks, gives up surplus shards and tries
/// for missing ones.
const RETRY_EVERY: Duration = Duration::from_secs(10);
/// How long the lock of a shard lives without a renewal.
const LOCK_TTL: Duration = Duration::from_secs(30);
/// An instance that gave no sign of life for this long is not counted.
const PRESENCE_TTL: Duration = Duration::from_secs(30);
/// The keys of the living instances in the cluster cache.
const PRESENCE_PREFIX: &str = "node/";

fn lock_key(shards: u16, shard: u16) -> String {
    format!("te-bg-{shards}-{shard}")
}

/// The most shards one of `nodes` instances works on: an equal part,
/// rounded up, so that the parts cover every shard.
#[must_use]
pub fn fair_share(shards: u16, nodes: u32) -> u16 {
    let nodes = u16::try_from(nodes.max(1)).unwrap_or(u16::MAX);
    shards.div_ceil(nodes)
}

/// The locks cannot be asked: nobody knows who holds what.
#[derive(Debug)]
pub struct NoLocks(pub String);

/// A held lock of a shard.
#[async_trait]
pub trait ShardGuard: Send + Sync + 'static {
    /// Keeps the lock for another time; `false` once it was lost.
    async fn renew(&self) -> Result<bool, NoLocks>;

    /// Gives the lock back.
    async fn release(self);
}

/// The locks of the shards.
#[async_trait]
pub trait ShardLocks: Send + Sync + 'static {
    /// A held lock.
    type Guard: ShardGuard;

    /// Takes the lock `key` if it is free.
    async fn try_lock(&self, key: &str) -> Result<Option<Self::Guard>, NoLocks>;
}

/// The locks of the cluster gear. The backend is looked for at the first
/// use and not at the start of the gear: the cluster gear binds its
/// profiles only when it starts.
pub struct ClusterShardLocks {
    hub: Arc<ClientHub>,
    locks: OnceCell<DistributedLockV1>,
}

impl ClusterShardLocks {
    /// The locks of the cluster gear `hub` leads to.
    #[must_use]
    pub fn new(hub: Arc<ClientHub>) -> Self {
        Self {
            hub,
            locks: OnceCell::new(),
        }
    }
}

#[async_trait]
impl ShardLocks for ClusterShardLocks {
    type Guard = LockGuard;

    async fn try_lock(&self, key: &str) -> Result<Option<LockGuard>, NoLocks> {
        let locks = self
            .locks
            .get_or_try_init(|| {
                DistributedLockV1::resolver(&self.hub)
                    .profile(TaskEngineProfile)
                    .resolve()
            })
            .await
            .map_err(|error| NoLocks(error.to_string()))?;
        match locks.try_lock(key, LOCK_TTL).await {
            Ok(guard) => Ok(Some(guard)),
            Err(ClusterError::LockContended { .. }) => Ok(None),
            Err(error) => Err(NoLocks(error.to_string())),
        }
    }
}

#[async_trait]
impl ShardGuard for LockGuard {
    async fn renew(&self) -> Result<bool, NoLocks> {
        match LockGuard::renew(self, LOCK_TTL).await {
            Ok(()) => Ok(true),
            Err(ClusterError::LockExpired { .. }) => Ok(false),
            Err(error) => Err(NoLocks(error.to_string())),
        }
    }

    async fn release(self) {
        if let Err(error) = LockGuard::release(self).await {
            tracing::warn!(%error, "a background shard lock could not be released");
        }
    }
}

/// How many instances of the engine live.
#[async_trait]
pub trait Presence: Send + Sync {
    /// Says that this instance lives and returns how many do, this one
    /// included; `None` when that cannot be found out now.
    async fn live_nodes(&self) -> Option<u32>;

    /// Says that this instance stops.
    async fn leave(&self) {}
}

/// The presence of an engine that does not look for others.
pub struct Alone;

#[async_trait]
impl Presence for Alone {
    async fn live_nodes(&self) -> Option<u32> {
        Some(1)
    }
}

/// [`Presence`] through keys of the cluster cache: each instance keeps one
/// of its own alive.
pub struct ClusterPresence {
    hub: Arc<ClientHub>,
    cache: OnceCell<ClusterCacheV1>,
    key: String,
}

impl ClusterPresence {
    /// The presence of a new instance.
    #[must_use]
    pub fn new(hub: Arc<ClientHub>) -> Self {
        Self {
            hub,
            cache: OnceCell::new(),
            key: format!("{PRESENCE_PREFIX}{}", Uuid::new_v4()),
        }
    }

    async fn cache(&self) -> Result<&ClusterCacheV1, ClusterError> {
        self.cache
            .get_or_try_init(|| {
                ClusterCacheV1::resolver(&self.hub)
                    .profile(TaskEngineProfile)
                    .resolve()
            })
            .await
    }

    async fn count(&self) -> Result<usize, ClusterError> {
        let cache = self.cache().await?;
        cache
            .put(PutRequest {
                key: &self.key,
                value: &[],
                ttl: Ttl::Of(PRESENCE_TTL),
            })
            .await?;
        Ok(cache.scan_prefix(PRESENCE_PREFIX).await?.len())
    }
}

#[async_trait]
impl Presence for ClusterPresence {
    async fn live_nodes(&self) -> Option<u32> {
        match self.count().await {
            Ok(nodes) => Some(u32::try_from(nodes).unwrap_or(u32::MAX).max(1)),
            Err(error) => {
                // A host without a cluster gear lands here at every look.
                tracing::debug!(%error, "task-engine could not count its instances");
                None
            }
        }
    }

    async fn leave(&self) {
        let left = async { self.cache().await?.delete(&self.key).await };
        if let Err(error) = left.await {
            tracing::debug!(%error, "task-engine could not say that an instance stops");
        }
    }
}

struct Held<G> {
    guards: BTreeMap<u16, Arc<G>>,
    tried_at: Option<Instant>,
    /// The last count of living instances that was read.
    nodes: u32,
    /// Set while the locks do not answer: every shard is worked on.
    unlocked: Option<u16>,
    /// Whether the last look ended with no shard at all, so that this is
    /// said once and not every round.
    idle: bool,
}

impl<G> Held<G> {
    fn shards(&self) -> Vec<u16> {
        match self.unlocked {
            Some(shards) => (0..shards).collect(),
            None => self.guards.keys().copied().collect(),
        }
    }

    fn say_if_idle(&mut self, shards: u16, nodes: u32) {
        // An instance without a shard fires no timer and finds no lost
        // worker. Beside enough other instances that is normal; alone it
        // means the locks are stuck. Either way it is said, once per
        // change.
        let idle = self.guards.is_empty();
        if idle && !self.idle {
            tracing::warn!(
                shards,
                nodes,
                "task-engine holds no background shard: this instance fires no timers and \
                 finds no lost workers while other instances, or locks that were left \
                 behind, hold them"
            );
        } else if !idle && self.idle {
            tracing::info!(
                held = self.guards.len(),
                "task-engine holds background shards again"
            );
        }
        self.idle = idle;
    }
}

/// How an instance paces its looks at the shards.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    /// The time between two looks.
    pub retry_every: Duration,
    /// The most one call to the cluster may take.
    pub call_limit: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            retry_every: RETRY_EVERY,
            call_limit: CALL_LIMIT,
        }
    }
}

/// [`Leadership`] through one lock per shard.
pub struct ShardLeadership<L: ShardLocks> {
    locks: L,
    presence: Arc<dyn Presence>,
    pace: Pace,
    held: Mutex<Held<L::Guard>>,
    /// One look at a time: a second caller answers with what is held.
    looking: AtomicBool,
}

/// Clears the mark of a look when the look ends, also when its future is
/// dropped half-way.
struct Looking<'a>(&'a AtomicBool);

impl Drop for Looking<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl<L: ShardLocks> ShardLeadership<L> {
    /// Leadership over the given locks, for an instance that is alone
    /// until it is given a [`Presence`].
    #[must_use]
    pub fn new(locks: L) -> Self {
        Self {
            locks,
            presence: Arc::new(Alone),
            pace: Pace::default(),
            held: Mutex::new(Held {
                guards: BTreeMap::new(),
                tried_at: None,
                nodes: 1,
                unlocked: None,
                idle: false,
            }),
            looking: AtomicBool::new(false),
        }
    }

    /// Shares the shards with the instances this presence counts.
    #[must_use]
    pub fn with_presence(mut self, presence: Arc<dyn Presence>) -> Self {
        self.presence = presence;
        self
    }

    /// Another pace than the usual one.
    #[must_use]
    pub fn paced(mut self, pace: Pace) -> Self {
        self.pace = pace;
        self
    }

    /// Waits for a call to the cluster no longer than the time limit. A
    /// call that is cut off may have taken a lock nobody has a guard for:
    /// its lease runs out.
    async fn limited<T>(
        &self,
        call: impl Future<Output = Result<T, NoLocks>> + Send,
    ) -> Result<T, NoLocks> {
        tokio::time::timeout(self.pace.call_limit, call)
            .await
            .unwrap_or_else(|_| Err(NoLocks("no answer in time".to_owned())))
    }

    /// Renews what is held, one lock after the other, and returns the
    /// shards whose lock is still good. A lost one is forgotten.
    async fn renew(&self) -> Result<BTreeSet<u16>, NoLocks> {
        let guards: Vec<(u16, Arc<L::Guard>)> = {
            let held = self.held.lock().await;
            held.guards
                .iter()
                .map(|(shard, guard)| (*shard, Arc::clone(guard)))
                .collect()
        };
        let mut kept = BTreeSet::new();
        for (shard, guard) in guards {
            if self.limited(guard.renew()).await? {
                kept.insert(shard);
            } else {
                tracing::warn!(
                    shard,
                    "task-engine lost the lock of a background shard; it competes for it again"
                );
                self.held.lock().await.guards.remove(&shard);
            }
        }
        Ok(kept)
    }

    /// Tries for up to `room` of the shards that are not in `mine`.
    async fn take_free(
        &self,
        shards: u16,
        mine: &BTreeSet<u16>,
        room: usize,
    ) -> Result<(), NoLocks> {
        let mut taken = 0;
        for shard in (0..shards).filter(|shard| !mine.contains(shard)) {
            if taken >= room {
                break;
            }
            let key = lock_key(shards, shard);
            if let Some(guard) = self.limited(self.locks.try_lock(&key)).await? {
                self.held.lock().await.guards.insert(shard, Arc::new(guard));
                taken += 1;
            }
        }
        Ok(())
    }

    /// One look at the shards: counts the instances, renews the locks,
    /// gives up what is above the share and tries for what is below it. No
    /// call to the cluster runs under the mutex, and each has a time limit.
    async fn look(&self, shards: u16, last_nodes: u32) {
        let nodes = tokio::time::timeout(self.pace.call_limit, self.presence.live_nodes())
            .await
            .ok()
            .flatten()
            .unwrap_or(last_nodes);
        let most = usize::from(fair_share(shards, nodes));
        let mut surplus = Vec::new();
        let asked = async {
            let mut mine = self.renew().await?;
            // Above the share: the highest shards go.
            while mine.len() > most {
                let Some(shard) = mine.pop_last() else { break };
                surplus.push(shard);
            }
            let room = most - mine.len();
            // What is given up now is not asked for again at once.
            mine.extend(surplus.iter().copied());
            self.take_free(shards, &mine, room).await
        }
        .await;
        let released = self.settle(shards, nodes, asked, &surplus).await;
        if !released.is_empty() {
            tracing::info!(
                released = released.len(),
                nodes,
                "task-engine gave up background shards for other instances"
            );
        }
        self.give_back(released).await;
    }

    /// Stores the result of a look and returns the locks to give back.
    async fn settle(
        &self,
        shards: u16,
        nodes: u32,
        asked: Result<(), NoLocks>,
        surplus: &[u16],
    ) -> Vec<Arc<L::Guard>> {
        let mut held = self.held.lock().await;
        held.tried_at = Some(Instant::now());
        held.nodes = nodes;
        match asked {
            Ok(()) => {
                if held.unlocked.take().is_some() {
                    tracing::info!("task-engine shares the background shards again");
                }
            }
            Err(NoLocks(reason)) => {
                if held.unlocked.replace(shards).is_none() {
                    tracing::warn!(
                        reason,
                        "task-engine has no cluster locks: this instance works on every \
                         background shard"
                    );
                }
                return Vec::new();
            }
        }
        let released: Vec<_> = surplus
            .iter()
            .filter_map(|shard| held.guards.remove(shard))
            .collect();
        held.say_if_idle(shards, nodes);
        released
    }

    /// Gives locks back, and waits for it no longer than one time limit in
    /// all. What is not released in time runs out on its own.
    async fn give_back(&self, guards: Vec<Arc<L::Guard>>) {
        let release = async {
            for guard in guards.into_iter().filter_map(Arc::into_inner) {
                guard.release().await;
            }
        };
        if tokio::time::timeout(self.pace.call_limit, release)
            .await
            .is_err()
        {
            tracing::warn!("background shard locks were not released in time");
        }
    }
}

#[async_trait]
impl<L: ShardLocks> Leadership for ShardLeadership<L> {
    async fn held(&self, shards: u16) -> Vec<u16> {
        let (mine, due, nodes) = {
            let held = self.held.lock().await;
            let due = shards > 0
                && held
                    .tried_at
                    .is_none_or(|tried_at| tried_at.elapsed() >= self.pace.retry_every);
            (held.shards(), due, held.nodes)
        };
        if !due || self.looking.swap(true, Ordering::AcqRel) {
            return mine;
        }
        let _looking = Looking(&self.looking);
        self.look(shards, nodes).await;
        self.held.lock().await.shards()
    }

    async fn resign(&self) {
        let guards: Vec<Arc<L::Guard>> = {
            let mut held = self.held.lock().await;
            held.unlocked = None;
            std::mem::take(&mut held.guards).into_values().collect()
        };
        self.give_back(guards).await;
        tokio::time::timeout(self.pace.call_limit, self.presence.leave())
            .await
            .ok();
    }
}

#[cfg(test)]
#[path = "leadership_tests.rs"]
mod leadership_tests;
