use std::sync::Arc;
use std::time::Duration;

use cluster_sdk::test_support::{StubClusterClient, unbound_leader_election, unbound_lock};
use cluster_sdk::{ClusterCacheBackend, ClusterCacheProvider as _, ClusterProfile};
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientHub;
use uuid::Uuid;

use super::{Off, ReadyRelay, TaskEngineProfile, key, parse};
use crate::config::CrossNodeSignalsConfig;
use crate::domain::signals::Signals;

/// One node of the engine: its signals and its relay, over the cache that
/// all nodes share.
struct Node {
    signals: Arc<Signals>,
    relay: tokio::task::JoinHandle<Result<(), Off>>,
}

fn node(
    cache: &Arc<dyn ClusterCacheBackend>,
    config: &CrossNodeSignalsConfig,
    cancel: &CancellationToken,
) -> Node {
    let hub = ClientHub::new();
    StubClusterClient::for_profile(TaskEngineProfile::NAME)
        .with_cache(Arc::clone(cache))
        .with_lock(unbound_lock(TaskEngineProfile::NAME))
        .with_leader_election(unbound_leader_election(TaskEngineProfile::NAME))
        .register(&hub);
    let signals = Arc::new(Signals::new());
    let relay = tokio::spawn({
        let (signals, config, cancel) = (Arc::clone(&signals), config.clone(), cancel.clone());
        async move { ReadyRelay::serve(&hub, signals, &config, cancel).await }
    });
    Node { signals, relay }
}

async fn shared_cache() -> Arc<dyn ClusterCacheBackend> {
    let (cache, _stop) = standalone_cluster_plugin::StandaloneCacheProvider
        .build_cache(&serde_json::Map::new())
        .await
        .expect("the standalone cache builds");
    cache
}

/// Signals `queue_id` on `from` until `to` hears it; the relays may still
/// be starting. Returns how many signals `from` sent.
async fn signal_until_heard(from: &Node, to: &Node, queue_id: Uuid) -> u64 {
    let heard = to.signals.queue(queue_id);
    let mut sent = 0;
    for _ in 0..200 {
        from.signals.task_ready(queue_id);
        sent += 1;
        tokio::time::sleep(Duration::from_millis(10)).await;
        if heard.generation() > 0 {
            return sent;
        }
    }
    panic!("the other node heard nothing in two seconds");
}

#[test]
fn a_key_names_the_queue_and_the_node() {
    let (queue_id, node_id) = (Uuid::now_v7(), Uuid::new_v4());
    assert_eq!(parse(&key(queue_id, node_id)), Some((queue_id, node_id)));
    for other in [
        "",
        "ready/",
        "ready/x/y",
        "other/a/b",
        &format!("ready/{queue_id}"),
    ] {
        assert_eq!(parse(other), None, "{other:?}");
    }
}

#[tokio::test]
async fn a_task_ready_on_one_node_wakes_a_claim_parked_on_another() {
    let cache = shared_cache().await;
    let cancel = CancellationToken::new();
    let config = CrossNodeSignalsConfig {
        merge_interval_ms: 5,
        ..CrossNodeSignalsConfig::default()
    };
    let (a, b) = (
        node(&cache, &config, &cancel),
        node(&cache, &config, &cancel),
    );
    let queue_id = Uuid::now_v7();
    let parked = b.signals.queue(queue_id);
    let woken = parked.ready();
    tokio::pin!(woken);
    woken.as_mut().enable();

    signal_until_heard(&a, &b, queue_id).await;

    tokio::time::timeout(Duration::from_secs(1), woken)
        .await
        .expect("the parked claim was woken");

    cancel.cancel();
    assert!(a.relay.await.expect("joined").is_ok());
    assert!(b.relay.await.expect("joined").is_ok());
}

#[tokio::test]
async fn a_node_does_not_hear_its_own_signals_and_another_queue_stays_asleep() {
    let cache = shared_cache().await;
    let cancel = CancellationToken::new();
    let config = CrossNodeSignalsConfig {
        merge_interval_ms: 5,
        ..CrossNodeSignalsConfig::default()
    };
    let (a, b) = (
        node(&cache, &config, &cancel),
        node(&cache, &config, &cancel),
    );
    let (busy, idle) = (Uuid::now_v7(), Uuid::now_v7());
    let own = a.signals.queue(busy);
    let other_queue = b.signals.queue(idle);

    let sent = signal_until_heard(&a, &b, busy).await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Each local signal counted once: nothing came back through the cluster.
    assert_eq!(own.generation(), sent);
    assert_eq!(other_queue.generation(), 0);
    // And the node that heard the signal does not send it on.
    assert!(b.signals.take_untold().is_empty());
    cancel.cancel();
}

#[tokio::test]
async fn many_signals_of_one_queue_are_merged_into_few_writes() {
    let cache = shared_cache().await;
    let cancel = CancellationToken::new();
    let config = CrossNodeSignalsConfig {
        merge_interval_ms: 200,
        ..CrossNodeSignalsConfig::default()
    };
    let (a, b) = (
        node(&cache, &config, &cancel),
        node(&cache, &config, &cancel),
    );
    let queue_id = Uuid::now_v7();
    let heard = b.signals.queue(queue_id);
    signal_until_heard(&a, &b, queue_id).await;
    let before = heard.generation();

    // 1,000 tasks become ready on node A in less than one merge interval.
    for _ in 0..1_000 {
        a.signals.task_ready(queue_id);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;

    let writes = heard.generation() - before;
    assert!(
        (1..=3).contains(&writes),
        "{writes} signals for 1,000 tasks"
    );
    cancel.cancel();
}

#[tokio::test]
async fn without_a_cluster_the_relay_is_off_and_keeps_nothing() {
    let signals = Arc::new(Signals::new());
    let config = CrossNodeSignalsConfig::default();
    let hub = ClientHub::new();

    // No cluster gear in the process.
    let off = ReadyRelay::serve(
        &hub,
        Arc::clone(&signals),
        &config,
        CancellationToken::new(),
    );
    let off = tokio::time::timeout(Duration::from_secs(5), off)
        .await
        .expect("answers at once");
    assert!(matches!(off, Err(Off::NoCluster(_))), "{off:?}");

    // Turned off by the configuration.
    let disabled = CrossNodeSignalsConfig {
        enabled: false,
        ..config
    };
    let off = ReadyRelay::serve(
        &hub,
        Arc::clone(&signals),
        &disabled,
        CancellationToken::new(),
    )
    .await;
    assert!(matches!(off, Err(Off::Disabled)), "{off:?}");

    // Local signals are not collected for a relay that does not run.
    signals.task_ready(Uuid::now_v7());
    assert!(signals.take_untold().is_empty());
}
