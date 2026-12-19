//! Wakes a worker when its own retry timer expires.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use toolkit_taskward::WorkerListener;

/// Wakes a worker at the backoff its failed pass reported.
///
/// A failed pass leaves the worker idle, where it waits only on its
/// notifiers. The bulkhead's error floor delays the next attempt but signals
/// nothing, so without this listener the retry waits for the next safety-net
/// poke. Each failure arms one timer for the reported backoff; the timer is
/// cancelled with the worker.
#[derive(Debug)]
pub struct RetryWake {
    notify: Arc<Notify>,
    cancel: CancellationToken,
}

impl RetryWake {
    /// Creates the listener. `notify` must also be registered on the worker as
    /// a notifier that both the idle wait and an in-progress `Retry` sleep
    /// read. A timer left from an earlier error can end a later, longer sleep
    /// early (tracked in #6751).
    #[must_use]
    pub fn new(notify: Arc<Notify>, cancel: CancellationToken) -> Self {
        Self { notify, cancel }
    }
}

impl<P> WorkerListener<P> for RetryWake {
    fn on_error(
        &self,
        _duration: Duration,
        _error: &str,
        _consecutive_failures: u32,
        backoff: Duration,
    ) {
        let notify = Arc::clone(&self.notify);
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            tokio::select! {
                () = cancel.cancelled() => {}
                () = tokio::time::sleep(backoff) => {
                    notify.notify_one();
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::sync::Notify;
    use tokio_util::sync::CancellationToken;

    use super::*;

    /// The longest a test waits on the paused clock. Every wait here runs on
    /// virtual time, so a wake that never arrives fails the wait instead of
    /// hanging the run.
    const BOUND: Duration = Duration::from_secs(1);

    #[tokio::test(start_paused = true)]
    async fn a_reported_backoff_wakes_the_worker_when_it_expires() {
        let notify = Arc::new(Notify::new());
        let listener = RetryWake::new(Arc::clone(&notify), CancellationToken::new());
        let listener: &dyn WorkerListener<()> = &listener;

        listener.on_error(
            Duration::from_millis(5),
            "boom",
            1,
            Duration::from_millis(120),
        );

        let waiter = {
            let notify = Arc::clone(&notify);
            tokio::spawn(async move { notify.notified().await })
        };
        // 8 yields bound the polls the spawned waiter needs to reach its
        // `notify.notified().await` wait before `tokio::time::advance` moves the
        // paused clock. It registers one plain wait, not a sleep timer like the
        // sibling test, so the budget is smaller; it is a scheduling margin,
        // not a time bound.
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_millis(120)).await;

        let woken = tokio::time::timeout(BOUND, waiter).await;
        assert!(
            matches!(woken, Ok(Ok(()))),
            "the reported backoff must wake the worker: {woken:?}"
        );
    }

    /// The timer expires before anything waits on the notify. A `notify_one`
    /// wake stores a permit for the next wait, so the wait resolves at once
    /// instead of waiting for a later poke.
    ///
    /// The spawned sleep must register its timer before the clock moves;
    /// otherwise the wait registers first and an ordinary wake passes this
    /// test too.
    #[tokio::test(start_paused = true)]
    async fn a_wake_before_the_wait_is_not_lost() {
        let notify = Arc::new(Notify::new());
        let listener = RetryWake::new(Arc::clone(&notify), CancellationToken::new());
        let listener: &dyn WorkerListener<()> = &listener;

        listener.on_error(
            Duration::from_millis(5),
            "boom",
            1,
            Duration::from_millis(120),
        );

        // 16 yields bound the polls the spawned task needs to register its
        // sleep timer while the clock still reads zero.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        // Advancing the paused clock fires the timer; the short sleep yields to
        // the runtime so the spawned task observes the due timer and stores its
        // permit while no notify waiter is registered, and only that stored
        // permit can make the next wait resolve.
        tokio::time::advance(Duration::from_millis(120)).await;
        tokio::time::sleep(Duration::from_millis(1)).await;

        let woken = tokio::time::timeout(BOUND, notify.notified()).await;
        assert!(
            woken.is_ok(),
            "a wake that lands before the wait must not be lost: {woken:?}"
        );
    }

    /// A worker cancelled before its failure arms no wake: the spawned timer
    /// must observe the cancel and never store a permit, so a wait past the
    /// reported backoff still finds nothing to consume.
    #[tokio::test(start_paused = true)]
    async fn a_cancelled_worker_arms_no_wake() {
        let notify = Arc::new(Notify::new());
        let cancel = CancellationToken::new();
        let listener = RetryWake::new(Arc::clone(&notify), cancel.clone());
        let listener: &dyn WorkerListener<()> = &listener;

        cancel.cancel();
        listener.on_error(
            Duration::from_millis(5),
            "boom",
            1,
            Duration::from_millis(120),
        );
        // 16 yields bound the polls the spawned task needs to observe the
        // cancel (or register its sleep) while the clock still reads zero.
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        tokio::time::advance(Duration::from_millis(120)).await;

        // The paused clock advances to the 1 ms timeout; no wake is left for
        // the wait to consume.
        let woken = tokio::time::timeout(Duration::from_millis(1), notify.notified()).await;
        assert!(
            woken.is_err(),
            "a cancelled worker must arm no wake: {woken:?}"
        );
    }
}
