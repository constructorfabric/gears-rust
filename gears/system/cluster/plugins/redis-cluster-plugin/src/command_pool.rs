//! [`CommandPool`] — a `fred` pool that knows whether it can still come back
//! (DESIGN.md §10).
//!
//! `fred` reports the same `ErrorKind::Canceled` for a command it dropped while
//! reconnecting and for one sent to a client that has given up. To a caller
//! those are opposites: the first is worth a retry and the second never will
//! be. The error alone cannot tell them apart, so every command error of this
//! plugin is mapped by the pool that produced it.

use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cluster_sdk::{ClusterError, ProviderErrorKind};
use fred::clients::{Client, Pool};
use fred::error::Error;
use fred::interfaces::ClientLike;
use fred::types::ConnectHandle;
use tokio::task::AbortHandle;

use crate::redis_error::{FailedWrite, map_command_error, map_write_error};

/// How often [`CommandPool::client_gone`] looks. Giving up takes minutes, so a second
/// more is nothing.
const GONE_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// A command pool together with the state of its connections.
#[derive(Debug, Clone)]
pub struct CommandPool {
    pool: Pool,
    /// The connection task of each client. `fred` keeps one running while the
    /// client is connected or retrying, and ends it when the reconnect policy
    /// is exhausted or the client quits. The client's own state cannot be used
    /// instead: during the last retry it reads the same as after it.
    ///
    /// Empty for a pool that was never connected, which counts as able to.
    connections: Arc<[AbortHandle]>,
    /// Set when `stop()` starts to close the pool, before the tasks end.
    closed: Arc<AtomicBool>,
}

impl CommandPool {
    /// Wraps `pool` with the handles its clients returned on connecting.
    #[must_use]
    pub fn new(pool: Pool, connections: &[ConnectHandle]) -> Self {
        Self {
            pool,
            connections: connections
                .iter()
                .map(ConnectHandle::abort_handle)
                .collect(),
            closed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Records that the pool is being closed, which makes its errors final.
    pub fn mark_closed(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Ends every connection task, for a close that ran out of time. `fred`
    /// would otherwise keep the task and its socket for as long as the server
    /// leaves a reply outstanding.
    pub fn abort_connections(&self) {
        self.connections.iter().for_each(AbortHandle::abort);
    }

    /// Whether no client of this pool will ever connect again.
    ///
    /// One client that can still reconnect is enough for `false`, because the
    /// next command prefers a connected client.
    #[must_use]
    pub fn is_gone(&self) -> bool {
        self.closed.load(Ordering::Acquire)
            || (!self.connections.is_empty()
                && self.connections.iter().all(AbortHandle::is_finished))
    }

    /// Resolves with an error once `client` will never connect again, for a
    /// command `fred` puts no timeout on: nothing would ever answer it. Final
    /// only if the rest of the pool is gone too.
    pub async fn client_gone(&self, client: &Client) -> ClusterError {
        // `connections` is in the order of the pool's clients.
        let connection = self
            .pool
            .clients()
            .iter()
            .position(|member| member.id() == client.id())
            .and_then(|index| self.connections.get(index));
        while !self.is_gone() && !connection.is_some_and(AbortHandle::is_finished) {
            tokio::time::sleep(GONE_POLL_INTERVAL).await;
        }
        self.settle(ClusterError::Provider {
            kind: ProviderErrorKind::ConnectionLost,
            message: "The command was not answered.".to_owned(),
        })
    }

    /// Maps the error of a command this pool ran.
    #[must_use]
    pub fn map_error(&self, err: Error) -> ClusterError {
        self.settle(map_command_error(err))
    }

    /// Maps the error of a write this pool sent at most once.
    #[must_use]
    pub fn map_write_error(&self, err: Error) -> FailedWrite {
        let failed = map_write_error(err);
        FailedWrite {
            error: self.settle(failed.error),
            may_have_run: failed.may_have_run,
        }
    }

    /// Makes a connection error final once the pool is gone.
    ///
    /// `Timeout` too: nothing reads the command queue of a client that gave up,
    /// so a command without `fail_fast` just runs into its own timeout.
    #[must_use]
    pub fn settle(&self, mut error: ClusterError) -> ClusterError {
        if let ClusterError::Provider { kind, message } = &mut error
            && matches!(
                kind,
                ProviderErrorKind::ConnectionLost | ProviderErrorKind::Timeout
            )
            && self.is_gone()
        {
            *kind = ProviderErrorKind::Other;
            message.push_str(" The redis client is closed and will not reconnect.");
        }
        error
    }
}

/// A pool whose connection state is unknown, for callers that connected it
/// themselves. Its errors never become final.
impl From<Pool> for CommandPool {
    fn from(pool: Pool) -> Self {
        Self::new(pool, &[])
    }
}

impl Deref for CommandPool {
    type Target = Pool;

    fn deref(&self) -> &Pool {
        &self.pool
    }
}

// Layer 1 for the mapping; the exhausted reconnect policy needs a server that
// goes away and is feature-gated.
#[cfg(test)]
#[path = "command_pool_tests.rs"]
mod tests;
