//! The optional `WAIT <replicas> <timeout>` an operator can append to writes
//! whose outcome a failover must not silently undo (DESIGN.md §3.6).
//!
//! Its own module because both primitives use it and neither owns it: the cache
//! applies it to its conditional writes and the lock applies it to acquisition,
//! and a second copy would be free to disagree about what a short count means.
//!
//! **`WAIT` does not upgrade anything.** Per ADR-009 it narrows the Sentinel
//! failover window and leaves the declaration alone — `WAIT 1` reduces but does
//! not eliminate the window in which an acknowledged write is lost to a
//! promotion, and `CacheConsistency` is deliberately two-valued. Nothing in this
//! module touches `consistency()` or `features().linearizable`.

use cluster_sdk::{ClusterError, ProviderErrorKind};
use fred::clients::{Client, WithOptions};
use fred::interfaces::{ClientLike, ClusterInterface, EventInterface, ServerInterface};
use fred::types::config::{Options, Server};
use tokio::sync::broadcast::{Receiver, error::TryRecvError};

use crate::redis_error::map_redis_error;

/// The `WAIT` policy an operator configured, or the absence of one.
///
/// An enum rather than an `Option<WaitPolicy>` threaded through a function
/// argument and three struct fields: "wait, or don't" is a closed either/or, and
/// [`Disabled`](Self::Disabled) already says "no policy", so an `Option` around
/// it would encode the same absence twice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitPolicy {
    /// No `WAIT` is issued after a write or a lock acquisition.
    Disabled,
    /// Issue `WAIT <replicas> <timeout_ms>` and treat a short count as an error.
    Enabled(WaitTarget),
}

/// What an enabled [`WaitPolicy`] waits for: how many replicas, for how long.
///
/// A separate type with **private fields** rather than a struct variant, because
/// an enum variant's fields are always as visible as the enum itself and so
/// cannot be closed off. Closing them is the point: [`WaitPolicy::from_config`]
/// is then the only way to obtain one, which is what makes an unrepresentable
/// `timeout_ms` impossible rather than merely discouraged. The conversion from
/// the operator's `u64` milliseconds happens there, once, where there is
/// somewhere to report the failure — at the call site there is not, and the
/// clamp that results turns an oversized `wait_timeout_ms` into
/// `WAIT <n> 9223372036854775807`, a ~292-million-year deadline, silently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitTarget {
    /// How many replicas must acknowledge.
    replicas: u32,
    /// How long to wait for them, in milliseconds — already narrowed to the
    /// signed count `fred`'s `WAIT` takes.
    timeout_ms: i64,
}

impl WaitPolicy {
    /// Builds the policy from the operator's `wait_replicas` and
    /// `wait_timeout_ms`.
    ///
    /// Called before any connection is opened, alongside the config's other
    /// startup checks, so a `wait_timeout_ms` that cannot be expressed fails
    /// startup the way a zero one already does rather than being clamped at the
    /// first write.
    ///
    /// # Errors
    /// [`ClusterError::InvalidConfig`] when `wait_timeout_ms` does not fit the
    /// signed 64-bit millisecond count `WAIT`'s timeout argument takes.
    pub fn from_config(
        wait_replicas: Option<u32>,
        wait_timeout_ms: u64,
    ) -> Result<Self, ClusterError> {
        let Some(replicas) = wait_replicas else {
            return Ok(Self::Disabled);
        };
        let timeout_ms = i64::try_from(wait_timeout_ms).map_err(|_| ClusterError::InvalidConfig {
            reason: format!(
                "wait_timeout_ms {wait_timeout_ms} does not fit in the signed 64-bit millisecond \
                 count `WAIT`'s timeout argument takes"
            ),
        })?;
        Ok(Self::Enabled(WaitTarget {
            replicas,
            timeout_ms,
        }))
    }
}

/// Pins a cache script and its replication check to the same pool member and shard.
pub struct CacheWriteConnection {
    client: WithOptions<Client>,
    policy: WaitPolicy,
    reconnects: Option<Receiver<Server>>,
}

impl CacheWriteConnection {
    /// Pins one write to `client` and, when the replication policy is enabled,
    /// to the Redis Cluster primary `client` currently routes `key` to.
    ///
    /// The caller picks the client. Each pool client keeps its own slot map, so
    /// a retry after a redirect has to pin again on the client that received the
    /// redirect: its map is the refreshed one.
    ///
    /// # Errors
    ///
    /// Returns a connection error if the primary for the key's slot is unknown.
    pub fn new(client: &Client, key: &str, policy: WaitPolicy) -> Result<Self, ClusterError> {
        let mut options = Options::default();
        let reconnects = if matches!(policy, WaitPolicy::Enabled(_)) {
            let reconnects = client.reconnect_rx();
            // The keyless WAIT must reach the same shard as the script.
            if client.is_clustered() {
                let slot = fred::util::redis_keyslot(key.as_bytes());
                let server = client
                    .cached_cluster_state()
                    .and_then(|state| state.get_server(slot).cloned())
                    .ok_or_else(|| ClusterError::Provider {
                        kind: ProviderErrorKind::ConnectionLost,
                        message: format!("no Redis primary is known for cache key slot {slot}"),
                    })?;
                options.cluster_node = Some(server);
            }
            options.max_attempts = Some(1);
            options.fail_fast = true;
            Some(reconnects)
        } else {
            None
        };
        Ok(Self {
            client: client.with_options(&options),
            policy,
            reconnects,
        })
    }

    /// Returns the client and routing options for executing the write script.
    pub fn client(&self) -> &WithOptions<Client> {
        &self.client
    }

    /// Applies the configured replication policy after a successful write.
    ///
    /// # Errors
    ///
    /// Returns an error if the client reconnects during the write or if
    /// `WAIT` fails or returns fewer acknowledgements than configured.
    pub async fn wait(mut self) -> Result<(), ClusterError> {
        self.check_connection()?;
        wait_for_replicas(&self.client, self.policy).await?;
        self.check_connection()
    }

    fn check_connection(&mut self) -> Result<(), ClusterError> {
        if let Some(reconnects) = &mut self.reconnects
            && !matches!(reconnects.try_recv(), Err(TryRecvError::Empty))
        {
            return Err(ClusterError::Provider {
                kind: ProviderErrorKind::ConnectionLost,
                message: "Redis reconnected during a conditional write; replication is unconfirmed"
                    .to_owned(),
            });
        }
        Ok(())
    }
}

/// Issues `WAIT <replicas> <timeout>` when a policy is configured, and reports a
/// short count as an error.
///
/// The short-count arm is the whole reason this is not a fire-and-forget call.
/// `WAIT` does not *error* when it times out — it returns however many replicas
/// acknowledged — so a caller that ignored the count would have opted into a
/// durability guarantee and then silently not received it, which is worse than
/// never having offered the option.
///
/// # Errors
/// [`ClusterError::Provider`] with [`ProviderErrorKind::ResourceExhausted`] when
/// fewer than `replicas` acknowledged before the deadline, and whatever
/// [`map_redis_error`] makes of a failing `WAIT`.
pub async fn wait_for_replicas(
    client: &impl ServerInterface,
    policy: WaitPolicy,
) -> Result<(), ClusterError> {
    let WaitPolicy::Enabled(WaitTarget {
        replicas,
        timeout_ms,
    }) = policy
    else {
        return Ok(());
    };
    let acked: i64 = client
        .wait(i64::from(replicas), timeout_ms)
        .await
        .map_err(map_redis_error)?;
    if acked < i64::from(replicas) {
        return Err(ClusterError::Provider {
            kind: ProviderErrorKind::ResourceExhausted,
            message: format!(
                "WAIT {replicas} {timeout_ms}ms: only {acked} replica(s) acknowledged the write \
                 before the deadline. The write is on the primary but is not yet replicated, so \
                 a failover now could lose it (DESIGN.md sec 3.6)"
            ),
        });
    }
    Ok(())
}

// Layer 1 tests cover configuration and a missing primary. A feature-gated
// integration test covers reconnecting between the script and WAIT.
#[cfg(test)]
#[path = "wait_tests.rs"]
mod tests;
