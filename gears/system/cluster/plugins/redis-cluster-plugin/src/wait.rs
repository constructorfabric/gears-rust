//! How a conditional write is sent, and the optional
//! `WAIT <replicas> <timeout>` an operator can append to it (DESIGN.md §3.6).
//!
//! Its own module because both primitives use it and neither owns it: the cache
//! applies it to its conditional writes and the lock applies it to acquisition,
//! and a second copy would be free to disagree about when a write may be sent
//! again, or about what a short count means.
//!
//! **`WAIT` does not upgrade anything.** Per ADR-009 it narrows the Sentinel
//! failover window and leaves the declaration alone — `WAIT 1` reduces but does
//! not eliminate the window in which an acknowledged write is lost to a
//! promotion, and `CacheConsistency` is deliberately two-valued. Nothing in this
//! module touches `consistency()` or `features().linearizable`.

use std::time::Duration;

use cluster_sdk::{ClusterError, ProviderErrorKind};
use fred::clients::{Client, WithOptions};
use fred::error::Error;
use fred::interfaces::{ClientLike, ClusterInterface, EventInterface, ServerInterface};
use fred::types::Value;
use fred::types::config::{Options, Server};
use tokio::sync::broadcast::{Receiver, error::TryRecvError};

use crate::command_pool::CommandPool;
use crate::redis_error::{FailedWrite, is_unexecuted_redirect};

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

/// How many times a conditional write is sent when Redis Cluster keeps refusing
/// it with `MOVED` or `ASK` (DESIGN.md §3.6).
const REDIRECT_ATTEMPTS: u32 = 5;

/// The pause before the second attempt. It doubles before each later one, so a
/// write that uses the whole budget pauses for 300 ms in total: enough for the
/// nodes to agree on a new slot owner, and short next to one command timeout.
const REDIRECT_RETRY_DELAY: Duration = Duration::from_millis(20);

/// Sends the writes whose reply decides something: the cache's conditional
/// scripts and the lock's `SET NX` (DESIGN.md §3.6).
///
/// Running one of these twice gives a wrong answer, because the second run sees
/// what the first one stored. So each is sent once, and again only after the
/// server refused to run it.
pub struct ConditionalWriter {
    pool: CommandPool,
    /// Whether `pool`'s clients hand redirections back instead of following
    /// them. Only then does [`is_unexecuted_redirect`] prove anything.
    returns_redirects: bool,
    policy: WaitPolicy,
}

impl ConditionalWriter {
    /// Writes through `write_pool` (DESIGN.md §3.3), or through `pool` outside
    /// Redis Cluster, where there is no write pool and nothing redirects.
    #[must_use]
    pub fn new(pool: &CommandPool, write_pool: Option<&CommandPool>, policy: WaitPolicy) -> Self {
        Self {
            pool: write_pool.unwrap_or(pool).clone(),
            returns_redirects: write_pool.is_some(),
            policy,
        }
    }

    /// Sends the write `command` builds for `key`, and returns its reply with
    /// the connection it ran on.
    ///
    /// A write that Redis Cluster refuses with `MOVED` or `ASK` is sent again,
    /// up to [`REDIRECT_ATTEMPTS`] times in total. Nothing else is ever retried:
    /// every other failure leaves open whether the write ran. `WAIT` is not part
    /// of the loop, so a failed acknowledgement cannot repeat a write.
    ///
    /// # Errors
    /// [`FailedWrite`], which says whether the write may have been applied.
    pub async fn send<F, Fut>(
        &self,
        key: &str,
        command: F,
    ) -> Result<(Value, WriteConnection), FailedWrite>
    where
        F: Fn(WithOptions<Client>) -> Fut,
        Fut: Future<Output = Result<Value, Error>>,
    {
        // One client for every attempt: each pool client has its own slot map,
        // and only the client that got the redirect has refreshed its copy.
        let client = self.pool.next_connected();
        let mut delay = REDIRECT_RETRY_DELAY;
        for attempt in 1..=REDIRECT_ATTEMPTS {
            // Pinned afresh each time, which picks the slot's current owner and
            // ignores reconnects from before this attempt.
            let connection =
                WriteConnection::new(&self.pool, client, key, self.policy).map_err(|error| {
                    FailedWrite {
                        error,
                        may_have_run: false,
                    }
                })?;
            let err = match command(connection.client.clone()).await {
                Ok(reply) => return Ok((reply, connection)),
                Err(err) => err,
            };
            if !self.returns_redirects || !is_unexecuted_redirect(&err) {
                return Err(self.pool.map_write_error(err));
            }
            tracing::debug!(
                attempt,
                "redis cluster redirected a conditional write without running it"
            );
            if attempt < REDIRECT_ATTEMPTS {
                tokio::time::sleep(delay).await;
                delay *= 2;
            }
        }
        // Retryable, as for `CLUSTERDOWN`: nothing was written and the slot
        // settles on its own.
        Err(FailedWrite {
            error: ClusterError::Provider {
                kind: ProviderErrorKind::ResourceExhausted,
                message: format!(
                    "Redis Cluster redirected the conditional write {REDIRECT_ATTEMPTS} times and \
                     never executed it; the key's slot has no settled owner"
                ),
            },
            may_have_run: false,
        })
    }
}

/// Pins a write and its replication check to the same pool member and shard.
pub struct WriteConnection {
    /// The pool the client belongs to, which maps its errors.
    pool: CommandPool,
    client: WithOptions<Client>,
    policy: WaitPolicy,
    reconnects: Option<Receiver<Server>>,
}

impl WriteConnection {
    /// Limits one write to a single attempt on `client` and, in Redis Cluster,
    /// to the primary `client` currently routes `key` to.
    ///
    /// The caller picks the client. Each pool client keeps its own slot map, so
    /// a retry after a redirect has to pin again on the client that received the
    /// redirect: its map is the refreshed one.
    ///
    /// # Errors
    ///
    /// Returns a connection error if the primary for the key's slot is unknown.
    fn new(
        pool: &CommandPool,
        client: &Client,
        key: &str,
        policy: WaitPolicy,
    ) -> Result<Self, ClusterError> {
        // Subscribed before the write, so a reconnect at any point after it shows.
        let reconnects = matches!(policy, WaitPolicy::Enabled(_)).then(|| client.reconnect_rx());
        let mut options = Options {
            // `fred` would otherwise resend the write after losing its reply.
            max_attempts: Some(1),
            fail_fast: true,
            ..Options::default()
        };
        // The keyless commands, `WAIT` among them, must reach the write's shard.
        if client.is_clustered() {
            let slot = fred::util::redis_keyslot(key.as_bytes());
            let server = client
                .cached_cluster_state()
                .and_then(|state| state.get_server(slot).cloned())
                .ok_or_else(|| {
                    pool.settle(ClusterError::Provider {
                        kind: ProviderErrorKind::ConnectionLost,
                        message: format!("no Redis primary is known for key slot {slot}"),
                    })
                })?;
            options.cluster_node = Some(server);
        }
        Ok(Self {
            pool: pool.clone(),
            client: client.with_options(&options),
            policy,
            reconnects,
        })
    }

    /// Applies the configured replication policy after a successful write.
    ///
    /// # Errors
    ///
    /// Returns an error if the client reconnects during the write or if
    /// `WAIT` fails or returns fewer acknowledgements than configured.
    pub async fn wait(mut self) -> Result<(), ClusterError> {
        self.check_connection()?;
        self.wait_for_replicas().await?;
        self.check_connection()
    }

    fn check_connection(&mut self) -> Result<(), ClusterError> {
        if let Some(reconnects) = &mut self.reconnects
            && !matches!(reconnects.try_recv(), Err(TryRecvError::Empty))
        {
            return Err(self.pool.settle(ClusterError::Provider {
                kind: ProviderErrorKind::ConnectionLost,
                message: "Redis reconnected during a conditional write; replication is unconfirmed"
                    .to_owned(),
            }));
        }
        Ok(())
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
    /// [`CommandPool::map_error`] makes of a failing `WAIT`.
    async fn wait_for_replicas(&self) -> Result<(), ClusterError> {
        let WaitPolicy::Enabled(WaitTarget {
            replicas,
            timeout_ms,
        }) = self.policy
        else {
            return Ok(());
        };
        let acked: i64 = self
            .client
            .wait(i64::from(replicas), timeout_ms)
            .await
            .map_err(|err| self.pool.map_error(err))?;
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
}

// Layer 1 tests cover configuration and a missing primary. A feature-gated
// integration test covers reconnecting between the script and WAIT.
#[cfg(test)]
#[path = "wait_tests.rs"]
mod tests;
