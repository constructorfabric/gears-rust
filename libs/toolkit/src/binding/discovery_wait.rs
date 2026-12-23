//! Lets one call through a bound handle wait for a provider that the directory
//! does not have yet.
//!
//! The deadline scope alone is not enough to wait: clients from `get()`, streams
//! with an immediate open and providers called on the way run in it too.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

use toolkit_contract::runtime::resolving::ProviderWaitEnd;

use crate::client_hub::Storage;

tokio::task_local! {
    /// Set while a handle's call runs, and `None` when that call may not wait.
    static CALL: Option<Arc<DiscoveryWait>>;
}

/// The wait of one call, which ends when its handle is retired.
pub(super) struct DiscoveryWait {
    storage: Weak<Storage>,
    retired: Arc<AtomicBool>,
    /// Set when the retirement ended the wait: nothing was sent.
    ended: AtomicBool,
}

impl DiscoveryWait {
    /// The wait of a call through the handle that has this hub and flag.
    pub(super) fn new(storage: &Weak<Storage>, retired: &Arc<AtomicBool>) -> Arc<Self> {
        Arc::new(Self {
            storage: Weak::clone(storage),
            retired: Arc::clone(retired),
            ended: AtomicBool::new(false),
        })
    }

    /// Whether retirement or a dropped hub ended the wait.
    pub(super) fn was_ended(&self) -> bool {
        self.ended.load(Ordering::Acquire)
    }

    /// Completes when the handle is retired or the hub is dropped.
    // cancel-safe: dropping it drops only the subscription to hub changes.
    async fn end(self: Arc<Self>) {
        // Subscribed before the flag is read, so a retirement in between is not
        // missed. The hub is not kept alive across the wait.
        let changes = self.storage.upgrade().map(|storage| storage.subscribe());
        if let Some(mut changes) = changes {
            while !self.retired.load(Ordering::Acquire) && changes.changed().await.is_ok() {}
        }
        self.ended.store(true, Ordering::Release);
    }
}

/// Run `call`, which may wait for its provider when `wait` is given. This
/// replaces what an enclosing call allowed.
pub(super) async fn run<F: Future>(wait: Option<Arc<DiscoveryWait>>, call: F) -> F::Output {
    CALL.scope(wait, call).await
}

/// How long the current call waits for an absent provider, or `None` when it
/// does not wait.
pub fn provider_wait() -> Option<ProviderWaitEnd> {
    let wait = CALL.try_with(Clone::clone).ok().flatten()?;
    Some(Box::pin(wait.end()))
}
