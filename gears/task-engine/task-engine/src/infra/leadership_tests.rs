use std::sync::atomic::AtomicU32;

use cluster_sdk::test_support::{StubClusterClient, unbound_leader_election, unbound_lock};
use cluster_sdk::{ClusterCacheProvider as _, ClusterProfile as _};

use super::*;

const SHARDS: u16 = 4;

/// Locks in memory, shared by the instances of one test.
#[derive(Clone, Default)]
struct FakeLocks {
    /// Who holds which key, by the number of the guard.
    taken: Arc<std::sync::Mutex<std::collections::HashMap<String, u32>>>,
    guards: Arc<AtomicU32>,
    /// While set, the locks answer with an error.
    down: Arc<AtomicBool>,
    /// While set, a call never answers.
    hangs: Arc<AtomicBool>,
}

struct FakeGuard {
    key: String,
    number: u32,
    locks: FakeLocks,
}

impl FakeGuard {
    fn holds(&self) -> bool {
        self.locks.taken.lock().expect("the locks").get(&self.key) == Some(&self.number)
    }
}

impl FakeLocks {
    fn count(&self) -> usize {
        self.taken.lock().expect("the locks").len()
    }

    /// Every lease runs out.
    fn expire(&self) {
        self.taken.lock().expect("the locks").clear();
    }

    async fn answer(&self) -> Result<(), NoLocks> {
        while self.hangs.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        if self.down.load(Ordering::SeqCst) {
            return Err(NoLocks("down".to_owned()));
        }
        Ok(())
    }
}

#[async_trait]
impl ShardGuard for FakeGuard {
    async fn renew(&self) -> Result<bool, NoLocks> {
        self.locks.answer().await?;
        Ok(self.holds())
    }

    async fn release(self) {
        if self.holds() {
            self.locks
                .taken
                .lock()
                .expect("the locks")
                .remove(&self.key);
        }
    }
}

#[async_trait]
impl ShardLocks for FakeLocks {
    type Guard = FakeGuard;

    async fn try_lock(&self, key: &str) -> Result<Option<FakeGuard>, NoLocks> {
        self.answer().await?;
        let number = self.guards.fetch_add(1, Ordering::SeqCst);
        let mut taken = self.taken.lock().expect("the locks");
        if taken.contains_key(key) {
            return Ok(None);
        }
        taken.insert(key.to_owned(), number);
        Ok(Some(FakeGuard {
            key: key.to_owned(),
            number,
            locks: self.clone(),
        }))
    }
}

/// A count of living instances the test sets.
struct Counted(Arc<AtomicU32>);

#[async_trait]
impl Presence for Counted {
    async fn live_nodes(&self) -> Option<u32> {
        Some(self.0.load(Ordering::SeqCst)).filter(|nodes| *nodes > 0)
    }

    async fn leave(&self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// An instance that looks at its shards on every call.
fn instance(locks: &FakeLocks, nodes: &Arc<AtomicU32>) -> ShardLeadership<FakeLocks> {
    ShardLeadership::new(locks.clone())
        .with_presence(Arc::new(Counted(Arc::clone(nodes))))
        .paced(Pace {
            retry_every: Duration::ZERO,
            call_limit: Duration::from_millis(50),
        })
}

#[test]
fn the_share_of_an_instance_is_an_equal_part_rounded_up() {
    assert_eq!(fair_share(16, 1), 16);
    assert_eq!(fair_share(16, 2), 8);
    // Rounded up: three parts of six cover all sixteen shards.
    assert_eq!(fair_share(16, 3), 6);
    // More instances than shards: one each, while they last.
    assert_eq!(fair_share(4, 9), 1);
    // A count of zero is a count that failed: the instance is alone.
    assert_eq!(fair_share(16, 0), 16);
}

#[tokio::test]
async fn the_shards_spread_over_the_instances_that_live() {
    let locks = FakeLocks::default();
    let nodes = Arc::new(AtomicU32::new(1));
    let first = instance(&locks, &nodes);
    // Alone, an instance works on every shard.
    assert_eq!(first.held(SHARDS).await, vec![0, 1, 2, 3]);

    // A second instance starts. It gets nothing while the first holds
    // everything...
    nodes.store(2, Ordering::SeqCst);
    let second = instance(&locks, &nodes);
    assert!(second.held(SHARDS).await.is_empty());
    // ...the first gives up what is above its share at its next look...
    assert_eq!(first.held(SHARDS).await, vec![0, 1]);
    // ...and the second takes it.
    assert_eq!(second.held(SHARDS).await, vec![2, 3]);
    // Nothing moves any more.
    assert_eq!(first.held(SHARDS).await, vec![0, 1]);
    assert_eq!(second.held(SHARDS).await, vec![2, 3]);

    // The second instance stops: the first works on every shard again.
    second.resign().await;
    assert_eq!(nodes.load(Ordering::SeqCst), 1);
    assert_eq!(first.held(SHARDS).await, vec![0, 1, 2, 3]);
}

#[tokio::test]
async fn an_instance_that_cannot_count_the_others_keeps_its_last_count() {
    let locks = FakeLocks::default();
    let nodes = Arc::new(AtomicU32::new(2));
    let first = instance(&locks, &nodes);
    assert_eq!(first.held(SHARDS).await, vec![0, 1]);
    // The count fails: the instance does not take the shards of the other.
    nodes.store(0, Ordering::SeqCst);
    assert_eq!(first.held(SHARDS).await, vec![0, 1]);
}

#[tokio::test]
async fn locks_that_ran_out_are_competed_for_again() {
    let locks = FakeLocks::default();
    let nodes = Arc::new(AtomicU32::new(1));
    let first = instance(&locks, &nodes);
    assert_eq!(first.held(SHARDS).await.len(), 4);

    // The leases run out, and another instance takes two of the shards.
    locks.expire();
    let other = instance(&locks, &Arc::new(AtomicU32::new(2)));
    assert_eq!(other.held(SHARDS).await, vec![0, 1]);

    // The first does not go on as if it held all four.
    assert_eq!(first.held(SHARDS).await, vec![2, 3]);
    assert_eq!(locks.count(), 4);
}

#[tokio::test]
async fn an_instance_without_locks_works_on_every_shard() {
    let locks = FakeLocks::default();
    let nodes = Arc::new(AtomicU32::new(2));
    let first = instance(&locks, &nodes);
    assert_eq!(first.held(SHARDS).await, vec![0, 1]);

    locks.down.store(true, Ordering::SeqCst);
    assert_eq!(first.held(SHARDS).await, vec![0, 1, 2, 3]);
    // So does one that never got a lock.
    let late = instance(&locks, &nodes);
    assert_eq!(late.held(SHARDS).await, vec![0, 1, 2, 3]);

    // The locks answer again: each goes back to its share.
    locks.down.store(false, Ordering::SeqCst);
    assert_eq!(first.held(SHARDS).await, vec![0, 1]);
    assert_eq!(late.held(SHARDS).await, vec![2, 3]);
}

#[tokio::test]
async fn locks_that_hang_do_not_stop_the_work() {
    let locks = FakeLocks::default();
    let nodes = Arc::new(AtomicU32::new(2));
    let first = instance(&locks, &nodes);
    assert_eq!(first.held(SHARDS).await, vec![0, 1]);

    locks.hangs.store(true, Ordering::SeqCst);
    let answered = tokio::time::timeout(Duration::from_secs(2), first.held(SHARDS)).await;
    assert_eq!(answered.expect("an answer in time"), vec![0, 1, 2, 3]);

    // A look that is under way does not hold up a second caller.
    let slow = Arc::new(ShardLeadership::new(locks.clone()).paced(Pace {
        retry_every: Duration::ZERO,
        call_limit: Duration::from_secs(30),
    }));
    let looking = {
        let slow = Arc::clone(&slow);
        tokio::spawn(async move { slow.held(SHARDS).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    let second = tokio::time::timeout(Duration::from_secs(2), slow.held(SHARDS)).await;
    assert!(second.expect("an answer in time").is_empty());
    looking.abort();
}

#[tokio::test]
async fn a_host_without_a_cluster_gear_works_on_every_shard() {
    let hub = Arc::new(ClientHub::new());
    let alone = ShardLeadership::new(ClusterShardLocks::new(Arc::clone(&hub)))
        .with_presence(Arc::new(ClusterPresence::new(hub)));
    assert_eq!(alone.held(SHARDS).await, vec![0, 1, 2, 3]);
    alone.resign().await;
}

#[tokio::test]
async fn the_instances_count_each_other_through_the_cluster_cache() {
    let (cache, _stop) = standalone_cluster_plugin::StandaloneCacheProvider
        .build_cache(&serde_json::Map::new())
        .await
        .expect("the standalone cache builds");
    let hub = Arc::new(ClientHub::new());
    StubClusterClient::for_profile(TaskEngineProfile::NAME)
        .with_cache(cache)
        .with_lock(unbound_lock(TaskEngineProfile::NAME))
        .with_leader_election(unbound_leader_election(TaskEngineProfile::NAME))
        .register(&hub);
    let first = ClusterPresence::new(Arc::clone(&hub));
    let second = ClusterPresence::new(hub);

    assert_eq!(first.live_nodes().await, Some(1));
    assert_eq!(second.live_nodes().await, Some(2));
    assert_eq!(first.live_nodes().await, Some(2));

    // An instance that stops is not counted any more.
    second.leave().await;
    assert_eq!(first.live_nodes().await, Some(1));
}
