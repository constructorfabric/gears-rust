//! Ready signals between the nodes, through the cluster gear
//! (DESIGN §3.2 Signal System).
//!
//! A node that makes a task ready writes a key of the cluster cache for the
//! queue; every node watches these keys and wakes one of its parked claims.
//! The signal says "look at this queue again" and nothing more: it names no
//! task and gives nobody a task. Who gets a task is still decided by the
//! guarded update of the claim round (ADR-0008).
//!
//! The signal is a hint. A signal that is lost, late or never sent costs
//! time, not correctness: every parked claim also looks again on its timer
//! (`claim_poll_interval_ms`). So nothing here is retried, and a cluster
//! that is not there only turns the relay off.

use std::sync::Arc;
use std::time::Duration;

use cluster_sdk::ClusterProfile;
use cluster_sdk::cache::{CacheEvent, CacheWatchEvent, PutRequest, Ttl};
use cluster_sdk::{ClusterCacheV1, ClusterError, RetryPolicy};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::config::CrossNodeSignalsConfig;
use crate::domain::signals::Signals;

/// The coordination scope of the Task Engine in the cluster gear.
#[derive(Debug, Clone, Copy)]
pub struct TaskEngineProfile;

impl ClusterProfile for TaskEngineProfile {
    const NAME: &'static str = "task-engine";
}

// Says which profile this process expects, so the wiring can warn about a
// server that does not bind it. Not a prerequisite for resolving.
cluster_sdk::register_cluster_profile!(TaskEngineProfile);

/// The keys of the ready signals: `ready/<queue>/<node>`.
///
/// The node is part of the key, so a node knows its own signals without
/// reading the value, and two nodes never write the same key.
const PREFIX: &str = "ready/";

fn key(queue_id: Uuid, node_id: Uuid) -> String {
    format!("{PREFIX}{queue_id}/{node_id}")
}

/// The queue and the node of a key; `None` for a key that is not a signal.
fn parse(key: &str) -> Option<(Uuid, Uuid)> {
    let (queue, node) = key.strip_prefix(PREFIX)?.split_once('/')?;
    Some((Uuid::try_parse(queue).ok()?, Uuid::try_parse(node).ok()?))
}

/// Why the relay does not run.
#[derive(Debug)]
pub enum Off {
    /// The configuration turns it off.
    Disabled,
    /// The cluster gear is not there, binds no cache for the profile, or
    /// its cache cannot watch a prefix.
    NoCluster(ClusterError),
}

/// Carries the ready signals of this node to the cluster, and the signals
/// of the other nodes to the parked claims of this node.
pub struct ReadyRelay {
    cache: ClusterCacheV1,
    signals: Arc<Signals>,
    node_id: Uuid,
    merge: Duration,
    ttl: Duration,
}

impl ReadyRelay {
    /// A relay of this node over the cache of the cluster.
    #[must_use]
    pub fn new(
        cache: ClusterCacheV1,
        signals: Arc<Signals>,
        node_id: Uuid,
        config: &CrossNodeSignalsConfig,
    ) -> Self {
        Self {
            cache,
            signals,
            node_id,
            merge: Duration::from_millis(u64::from(config.merge_interval_ms.max(1))),
            ttl: Duration::from_secs(u64::from(config.key_ttl_secs.max(1))),
        }
    }

    /// Resolves the cache of the Task Engine profile and runs the relay
    /// until `cancel`.
    ///
    /// # Errors
    ///
    /// [`Off`] when the relay cannot or must not run. The node then finds
    /// the work of the other nodes on the timer of its parked claims.
    pub async fn serve(
        hub: &toolkit::client_hub::ClientHub,
        signals: Arc<Signals>,
        config: &CrossNodeSignalsConfig,
        cancel: CancellationToken,
    ) -> Result<(), Off> {
        if !config.enabled {
            return Err(Off::Disabled);
        }
        let cache = ClusterCacheV1::resolver(hub)
            .profile(TaskEngineProfile)
            .resolve()
            .await
            .map_err(Off::NoCluster)?;
        Self::new(cache, signals, Uuid::new_v4(), config)
            .run(cancel)
            .await
            .map_err(Off::NoCluster)
    }

    /// Runs until `cancel`, or until the watch ends for good.
    ///
    /// # Errors
    ///
    /// The error of the first watch: without a watch there is no relay.
    pub async fn run(self, cancel: CancellationToken) -> Result<(), ClusterError> {
        // The watch comes first: a cluster that cannot watch a prefix is
        // found before this node tells anybody anything.
        let watch = self.cache.watch_prefix(PREFIX).await?;
        let mut watch = watch.auto_restart(RetryPolicy::default());
        self.signals.relay_started();
        tracing::info!(node_id = %self.node_id, "task-engine tells the other nodes about ready tasks");
        let tell = self.tell(cancel.clone());
        let hear = async {
            loop {
                let event = tokio::select! {
                    () = cancel.cancelled() => break,
                    event = watch.recv() => event,
                };
                match event {
                    Some(CacheWatchEvent::Event(CacheEvent::Changed { key })) => {
                        if let Some((queue_id, node_id)) = parse(&key)
                            && node_id != self.node_id
                        {
                            self.signals.ready_elsewhere(queue_id);
                        }
                    }
                    // Signals were lost: every queue may have work.
                    Some(CacheWatchEvent::Lagged { .. } | CacheWatchEvent::Reset) => {
                        self.signals.any_ready();
                    }
                    Some(CacheWatchEvent::Closed(error)) => {
                        tracing::warn!(%error, "task-engine: the watch of ready signals ended; \
                            work of the other nodes is found on the claim timer");
                        break;
                    }
                    None => break,
                    // A key that goes away says nothing about work, and
                    // neither does an event this code does not know.
                    Some(_) => {}
                }
            }
        };
        tokio::join!(tell, hear);
        self.signals.relay_stopped();
        Ok(())
    }

    /// Tells the cluster about the queues signalled on this node: one write
    /// per queue and merge interval, however many tasks became ready.
    async fn tell(&self, cancel: CancellationToken) {
        let mut count: u64 = 0;
        loop {
            // Armed before the look, so a signal between the look and the
            // wait is not lost.
            let untold = self.signals.untold();
            tokio::pin!(untold);
            untold.as_mut().enable();
            let queues = self.signals.take_untold();
            if queues.is_empty() {
                tokio::select! {
                    () = cancel.cancelled() => return,
                    () = &mut untold => continue,
                }
            }
            for queue_id in queues {
                count = count.wrapping_add(1);
                let key = key(queue_id, self.node_id);
                // The value only has to change, so that the write is seen.
                let value = count.to_be_bytes();
                let put = self.cache.put(PutRequest {
                    key: &key,
                    value: &value,
                    ttl: Ttl::Of(self.ttl),
                });
                if let Err(error) = put.await {
                    // Not retried: the claims of the other nodes look again
                    // on their timer.
                    tracing::debug!(%error, %queue_id, "task-engine: a ready signal was not sent");
                }
            }
            // Signals of the next interval are merged into one write a queue.
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(self.merge) => {}
            }
        }
    }
}

/// Runs the relay of this node until `cancel`, and says in the log why
/// when it does not run. The engine works without it.
pub async fn serve_or_say_why(
    hub: Arc<toolkit::client_hub::ClientHub>,
    signals: Arc<Signals>,
    config: CrossNodeSignalsConfig,
    cancel: CancellationToken,
) {
    match ReadyRelay::serve(&hub, signals, &config, cancel).await {
        Ok(()) => {}
        Err(Off::Disabled) => {
            tracing::info!("task-engine: ready signals between nodes are turned off");
        }
        Err(Off::NoCluster(error)) => tracing::info!(
            %error,
            "task-engine: no ready signals between nodes; a parked claim finds \
             the work of another node on its timer"
        ),
    }
}

#[cfg(test)]
#[path = "ready_relay_tests.rs"]
mod ready_relay_tests;
