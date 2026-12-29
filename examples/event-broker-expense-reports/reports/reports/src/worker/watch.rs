//! Whether a tenant's consumer can still re-join its group: a listener on
//! the consumer that wakes the tenant's supervisor once it cannot.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use async_trait::async_trait;
use event_broker_sdk::{ConsumerError, ConsumerRuntimeEvent, ConsumerRuntimeListener};
use tokio::sync::Notify;

/// The re-join attempt in a row at which a consumer counts as unable to
/// re-join its group, and its supervisor restarts it.
///
/// A consumer's slot spends at most 16 re-join attempts in a row
/// (`max_attempts` of the SDK's `ConsumerRecovery`, which the worker leaves at
/// its default) and then ends without an event that says so (#4430; once that
/// event exists, the watch uses it instead of this count), so the restart must
/// come before the 16th. Failures of the slot's first join are not counted in
/// the 16. The slot waits before each attempt: the longest wait doubles from
/// 0.25 s to 5 s, and the wait is random between half of the longest and the
/// whole of it. So against a broker that refuses connections the 8th attempt
/// is counted 8.9 to 17.75 s after the stream ended, where the slot gives up
/// after 31.4 to 62.75 s; against a broker that accepts connections and never
/// answers, each attempt also waits out the broker client's 35 s request
/// timeout: the 8th is counted after 254 to 263 s, the slot gives up after 591
/// to 623 s. 8 always leaves an outage of less than about 9 s, while the
/// broker refuses, to the slot's own re-joins.
pub const REJOIN_RESTART_AT: u32 = 8;

/// Tells a tenant's supervisor that its consumer cannot re-join its group:
/// counts the consumer's `SubscriptionRejoining` events since its last
/// `SubscriptionTerminated`, which is the slot's own count of re-join
/// attempts in a row, and notifies the supervisor's wake notifier once, at
/// the [`REJOIN_RESTART_AT`]th.
///
/// One per consumer start, for a consumer with one slot (the worker's
/// consumers have one).
pub struct TenantWatch {
    rejoins: AtomicU32,
    wake: Arc<Notify>,
}

impl std::fmt::Debug for TenantWatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantWatch")
            .field("rejoins", &self.rejoins())
            .finish_non_exhaustive()
    }
}

impl TenantWatch {
    /// A watch with no re-join counted, that notifies `wake`, its
    /// supervisor's worker notifier.
    #[must_use]
    pub fn new(wake: Arc<Notify>) -> Self {
        Self {
            rejoins: AtomicU32::new(0),
            wake,
        }
    }

    /// The `SubscriptionRejoining` events since the last
    /// `SubscriptionTerminated`.
    #[must_use]
    pub fn rejoins(&self) -> u32 {
        self.rejoins.load(Ordering::SeqCst)
    }

    /// The listener to register on the consumer: it hands each event to this
    /// watch, which the supervisor keeps reading.
    #[must_use]
    pub fn listener(self: &Arc<Self>) -> WatchListener {
        WatchListener {
            watch: Arc::clone(self),
        }
    }
}

#[async_trait]
impl ConsumerRuntimeListener for TenantWatch {
    /// Runs on the consumer's task under the consumer's listener timeout:
    /// one atomic operation and at most one notify, no lock, no await. The
    /// notify with no waiter stores a permit, so a supervisor that is busy
    /// still wakes on its next wait.
    async fn on_consumer_event(&self, event: &ConsumerRuntimeEvent) -> Result<(), ConsumerError> {
        match event {
            ConsumerRuntimeEvent::SubscriptionTerminated { .. } => {
                self.rejoins.store(0, Ordering::SeqCst);
            }
            ConsumerRuntimeEvent::SubscriptionRejoining { .. } => {
                let rejoins = self
                    .rejoins
                    .fetch_add(1, Ordering::SeqCst)
                    .saturating_add(1);
                if rejoins == REJOIN_RESTART_AT {
                    self.wake.notify_one();
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// A consumer's listener that hands each event to a [`TenantWatch`] its
/// supervisor shares.
pub struct WatchListener {
    watch: Arc<TenantWatch>,
}

impl std::fmt::Debug for WatchListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchListener")
            .field("watch", &self.watch)
            .finish()
    }
}

#[async_trait]
impl ConsumerRuntimeListener for WatchListener {
    async fn on_consumer_event(&self, event: &ConsumerRuntimeEvent) -> Result<(), ConsumerError> {
        self.watch.on_consumer_event(event).await
    }
}

#[cfg(test)]
#[path = "watch_tests.rs"]
mod watch_tests;
