//! The worker loop and the builder that assembles it.
//!
//! [`WorkerBuilder`] combines an action with its wakeup sources, pacing,
//! bulkhead, panic policy, stop grace and listeners into a [`WorkerTask`],
//! whose `run()` loops until cancellation.

use std::any::Any;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt as _;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use tracing::Instrument;

use super::action::{Directive, WorkerAction};
use super::bulkhead::Bulkhead;
use super::listener::WorkerListener;
use super::pacing::PacingConfig;

/// Extract a human-readable message from a panic payload.
fn panic_message(payload: &Box<dyn Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        format!("panic: {s}")
    } else if let Some(s) = payload.downcast_ref::<String>() {
        format!("panic: {s}")
    } else {
        "panic: <non-string payload>".to_owned()
    }
}

/// Controls how the worker loop handles panics inside `execute()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PanicPolicy {
    /// Catch the panic, treat it as an error (bulkhead escalates), and keep
    /// the worker running. Use this when losing a worker is unacceptable
    /// (e.g., singleton sequencer).
    ///
    /// The action is reused after a panic, so a panic at any point must leave
    /// it usable.
    CatchAndRetry,
    /// Let the panic propagate, killing the worker's tokio task. Follows
    /// Rust convention that panics indicate invariant violations.
    ///
    /// The task ends with the panic as its `JoinError`. Neither `on_error`
    /// nor `on_stop` is called for the panic. Siblings keep running: a death
    /// ends only this task.
    #[default]
    Propagate,
}

/// What a worker does after a failed pass: one that returned `Err`, or one
/// that panicked under [`PanicPolicy::CatchAndRetry`] (a panic caught under
/// `CatchAndRetry` is a failed pass). Either way the bulkhead backoff runs
/// first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ErrorPolicy {
    /// Wait out what is left of the backoff, counted from the start of the
    /// failed pass, then wait for the next notification.
    #[default]
    Idle,
    /// Run the pass again once the backoff has passed since the failed pass
    /// ended, and at least 1 ms, without a notification.
    Retry,
}

/// How long a pass may keep running once the worker is cancelled before its
/// future is dropped. Short, so shutdown never waits on a pass that ignores
/// the token; a caller whose passes need longer to wind down sets its own.
pub const DEFAULT_STOP_GRACE: Duration = Duration::from_millis(100);

/// The shortest wait before a retry: tokio's timer resolution, so a backoff
/// that jitter or rounding brings to zero still yields to other work.
const MIN_RETRY_WAIT: Duration = Duration::from_millis(1);

/// Resolves once `cancel` has been cancelled for `grace`: the point past which
/// work still running at shutdown is dropped rather than awaited.
pub async fn stop_deadline(cancel: &CancellationToken, grace: Duration) {
    cancel.cancelled().await;
    tokio::time::sleep(grace).await;
}

/// Builder for [`WorkerTask`]. Flat configuration — no type-state markers.
///
/// ```text
/// WorkerBuilder::new(name, cancel)
///     .notifier(event_notify)
///     .pacing(PacingConfig::default())
///     .bulkhead(bulkhead)
///     .listener(TracingListener::default())
///     .build(action)  → WorkerTask<A>
/// ```
pub struct WorkerBuilder<P = ()> {
    name: String,
    cancel: CancellationToken,
    bulkhead: Bulkhead,
    notifiers: Vec<Arc<Notify>>,
    listeners: Vec<Arc<dyn WorkerListener<P>>>,
    panic_policy: PanicPolicy,
    error_policy: ErrorPolicy,
    pacing: Option<PacingConfig>,
    stop_grace: Duration,
}

impl<P: Send + Sync + 'static> WorkerBuilder<P> {
    #[must_use]
    pub fn new(name: impl Into<String>, cancel: CancellationToken) -> Self {
        Self {
            name: name.into(),
            cancel,
            bulkhead: Bulkhead::default(),
            notifiers: Vec::new(),
            listeners: Vec::new(),
            panic_policy: PanicPolicy::default(),
            error_policy: ErrorPolicy::default(),
            pacing: None,
            stop_grace: DEFAULT_STOP_GRACE,
        }
    }

    /// Subscribe to an external notification source.
    #[must_use]
    pub fn notifier(mut self, notify: Arc<Notify>) -> Self {
        self.notifiers.push(notify);
        self
    }

    /// Set the adaptive pacing configuration for this worker.
    /// Defaults to `PacingConfig::default()` if not set.
    #[must_use]
    pub fn pacing(mut self, pacing: impl Into<PacingConfig>) -> Self {
        self.pacing = Some(pacing.into());
        self
    }

    /// Configure the bulkhead (concurrency gate + error-driven backoff).
    #[must_use]
    pub fn bulkhead(mut self, bulkhead: Bulkhead) -> Self {
        self.bulkhead = bulkhead;
        self
    }

    /// Set the panic handling policy for this worker.
    #[must_use]
    pub fn on_panic(mut self, policy: PanicPolicy) -> Self {
        self.panic_policy = policy;
        self
    }

    /// Set what a failed pass does next. With [`ErrorPolicy::Retry`] it runs
    /// again once the bulkhead backoff has passed since it ended, and at least
    /// 1 ms, without waiting for a notifier; a notification during the backoff
    /// does not end it early. A bulkhead without a backoff gets the default
    /// one: see `build()`.
    #[must_use]
    pub fn on_error(mut self, policy: ErrorPolicy) -> Self {
        self.error_policy = policy;
        self
    }

    /// Bound a pass that is running when the worker is cancelled: once
    /// `grace` has elapsed since cancellation, the pass future is dropped and
    /// the worker stops. Defaults to [`DEFAULT_STOP_GRACE`].
    #[must_use]
    pub fn stop_grace(mut self, grace: Duration) -> Self {
        self.stop_grace = grace;
        self
    }

    /// Register a lifecycle listener.
    #[must_use]
    pub fn listener(mut self, listener: impl WorkerListener<P> + 'static) -> Self {
        self.listeners.push(Arc::new(listener));
        self
    }

    /// Build the worker task.
    ///
    /// With [`ErrorPolicy::Retry`], a bulkhead whose backoff starts at, or is
    /// capped at, zero gets the default backoff instead
    /// ([`BackoffConfig::default`](crate::BackoffConfig)), and a warning is
    /// logged. Its name and concurrency limit stay.
    #[must_use]
    pub fn build<A: WorkerAction<Payload = P>>(mut self, action: A) -> WorkerTask<A> {
        if self.error_policy == ErrorPolicy::Retry && !self.bulkhead.backs_off() {
            tracing::warn!(
                worker = %self.name,
                "ErrorPolicy::Retry needs a backoff above zero, using the default backoff"
            );
            self.bulkhead.use_default_backoff();
        }
        let pacing = self.pacing.unwrap_or_default();

        // Pokers (periodic wake timers) are the caller's responsibility
        // via .notifier(). Taskward handles pacing only.
        WorkerTask {
            name: self.name,
            action,
            notifiers: self.notifiers,
            cancel: self.cancel,
            bulkhead: self.bulkhead,
            listeners: self.listeners,
            panic_policy: self.panic_policy,
            error_policy: self.error_policy,
            pacing,
            stop_grace: self.stop_grace,
        }
    }
}

/// A generic worker that repeatedly executes an action and uses the returned
/// directive to decide when to execute again.
///
/// The worker never exits on action errors: the [`Bulkhead`] absorbs them
/// with escalating backoff. The loop exits on cancellation, or when a pass
/// panics under [`PanicPolicy::Propagate`]: `run()` then re-raises the panic.
pub struct WorkerTask<A: WorkerAction> {
    name: String,
    action: A,
    notifiers: Vec<Arc<Notify>>,
    cancel: CancellationToken,
    bulkhead: Bulkhead,
    listeners: Vec<Arc<dyn WorkerListener<A::Payload>>>,
    panic_policy: PanicPolicy,
    error_policy: ErrorPolicy,
    pacing: PacingConfig,
    stop_grace: Duration,
}

/// Race all notifiers — returns when any one fires.
/// If the list is empty, pends forever (only cancellation can wake).
async fn wait_any(notifiers: &[Arc<Notify>]) {
    if notifiers.is_empty() {
        return std::future::pending().await;
    }
    if notifiers.len() == 1 {
        notifiers[0].notified().await;
        return;
    }
    let pinned: Vec<_> = notifiers.iter().map(|n| Box::pin(n.notified())).collect();
    futures_util::future::select_all(pinned).await;
}

impl<A: WorkerAction> WorkerTask<A> {
    /// Run the worker loop until cancellation.
    pub async fn run(mut self) {
        let span = tracing::info_span!("worker", name = %self.name);
        self.run_inner().instrument(span).await;
    }

    fn notify_listeners<F: Fn(&dyn WorkerListener<A::Payload>)>(&self, f: F) {
        for listener in &self.listeners {
            f(listener.as_ref());
        }
    }

    async fn run_inner(&mut self) {
        self.notify_listeners(|l| l.on_start());

        let mut directive = Directive::idle();
        let mut retry = false;
        let mut last_execute = tokio::time::Instant::now();
        let mut current_pace = self.pacing.active_interval;
        loop {
            match directive {
                Directive::Proceed(()) => {
                    // More work — sleep at current pace, then ramp down for next.
                    tokio::select! {
                        () = self.cancel.cancelled() => break,
                        () = tokio::time::sleep(current_pace) => {}
                    }
                    current_pace = current_pace
                        .saturating_sub(self.pacing.ramp_step)
                        .max(self.pacing.min_interval);
                }
                Directive::Idle(()) => {
                    // No work: wait for a notifier, or the retry backoff after a failure.
                    current_pace = self.pacing.active_interval;
                    if !retry {
                        self.notify_listeners(|l| l.on_idle());
                    }
                    // Bulkhead error backoff floor: counted from the end of a
                    // failed pass that retries, from the pass start otherwise.
                    let error_floor = self.bulkhead.min_interval();
                    // Progress invariant: a retry waits at least
                    // `MIN_RETRY_WAIT`, even when jitter or rounding brings
                    // the backoff to zero.
                    let wait = if retry {
                        error_floor.max(MIN_RETRY_WAIT)
                    } else {
                        error_floor.saturating_sub(last_execute.elapsed())
                    };
                    if !wait.is_zero() {
                        tokio::select! {
                            () = self.cancel.cancelled() => break,
                            () = tokio::time::sleep(wait) => {}
                        }
                    }
                    if !retry {
                        tokio::select! {
                            () = self.cancel.cancelled() => break,
                            () = wait_any(&self.notifiers) => {}
                        }
                    }
                    retry = false;
                }
                Directive::Sleep(d, ()) => {
                    // Soft sleep — rest for up to d, wake early on notification.
                    current_pace = self.pacing.active_interval;
                    self.notify_listeners(|l| l.on_sleep(d));
                    tokio::select! {
                        () = self.cancel.cancelled() => break,
                        () = wait_any(&self.notifiers) => {}
                        () = tokio::time::sleep(d) => {}
                    }
                }
                Directive::Backoff(d, ()) => {
                    // The action asked for this pause, so a notification must not end it.
                    // It stays stored and is served by the next wait.
                    current_pace = self.pacing.active_interval;
                    self.notify_listeners(|l| l.on_sleep(d));
                    tokio::select! {
                        () = self.cancel.cancelled() => break,
                        () = tokio::time::sleep(d.max(MIN_RETRY_WAIT)) => {}
                    }
                }
            }

            if self.cancel.is_cancelled() {
                break;
            }

            let Some(_permit) = self.bulkhead.acquire(&self.cancel).await else {
                break;
            };

            self.notify_listeners(|l| l.on_execute_start());
            last_execute = tokio::time::Instant::now();
            // The token is handed to the pass so it can stop cooperatively;
            // this deadline is the backstop for a pass that does not.
            let stop_grace = self.stop_grace;
            let cancel = self.cancel.clone();
            let pass = async {
                match self.panic_policy {
                    // `execute` is `fn -> impl Future`, so an implementor may
                    // panic before returning its future; `catch_unwind` only
                    // covers polling, so the call must happen inside it.
                    PanicPolicy::CatchAndRetry => {
                        AssertUnwindSafe(async { self.action.execute(&self.cancel).await })
                            .catch_unwind()
                            .await
                    }
                    PanicPolicy::Propagate => Ok(self.action.execute(&self.cancel).await),
                }
            };
            let result = tokio::select! {
                biased;
                r = pass => r,
                () = stop_deadline(&cancel, stop_grace) => {
                    // The enclosing `worker` span names the worker.
                    tracing::warn!(
                        grace = ?stop_grace,
                        "shutting down: worker was still busy when the stop grace ran out, \
                         so its unfinished work was abandoned"
                    );
                    break;
                }
            };
            match result {
                Ok(Ok(d)) => {
                    let duration = last_execute.elapsed();
                    self.bulkhead.reset();
                    directive = d.strip();
                    self.notify_listeners(|l| l.on_complete(duration, &d));
                }
                Ok(Err(e)) => {
                    let duration = last_execute.elapsed();
                    self.bulkhead.escalate();
                    let failures = self.bulkhead.consecutive_failures();
                    let backoff = self.bulkhead.min_interval();
                    let error_str = e.to_string();
                    self.notify_listeners(|l| {
                        l.on_error(duration, &error_str, failures, backoff);
                    });
                    directive = Directive::idle();
                    retry = self.error_policy == ErrorPolicy::Retry;
                }
                Err(panic_payload) => {
                    let duration = last_execute.elapsed();
                    self.bulkhead.escalate();
                    let failures = self.bulkhead.consecutive_failures();
                    let backoff = self.bulkhead.min_interval();
                    let panic_msg = panic_message(&panic_payload);
                    self.notify_listeners(|l| {
                        l.on_error(duration, &panic_msg, failures, backoff);
                    });
                    directive = Directive::idle();
                    retry = self.error_policy == ErrorPolicy::Retry;
                }
            }
        }

        self.notify_listeners(|l| l.on_stop());
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    use tokio::time::Instant;

    use super::*;

    // ---- Inline structs (moved to top to satisfy items_after_statements) ----

    struct AlwaysContinue(Arc<AtomicU32>);
    impl WorkerAction for AlwaysContinue {
        type Payload = ();
        type Error = String;
        async fn execute(&mut self, _cancel: &CancellationToken) -> Result<Directive, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Directive::proceed())
        }
    }

    struct CheckCancel {
        saw_cancelled: bool,
    }
    impl WorkerAction for CheckCancel {
        type Payload = ();
        type Error = String;
        async fn execute(&mut self, cancel: &CancellationToken) -> Result<Directive, String> {
            if cancel.is_cancelled() {
                self.saw_cancelled = true;
            }
            Ok(Directive::sleep(Duration::from_mins(1)))
        }
    }

    /// A pass that never returns and ignores the token.
    struct NeverReturns;
    impl WorkerAction for NeverReturns {
        type Payload = ();
        type Error = String;
        async fn execute(&mut self, _cancel: &CancellationToken) -> Result<Directive, String> {
            std::future::pending().await
        }
    }

    /// A pass that takes `work` to finish, whatever the token says.
    struct FinishesAfter {
        work: Duration,
        finished: Arc<AtomicU32>,
    }
    impl WorkerAction for FinishesAfter {
        type Payload = ();
        type Error = String;
        async fn execute(&mut self, _cancel: &CancellationToken) -> Result<Directive, String> {
            tokio::time::sleep(self.work).await;
            self.finished.fetch_add(1, Ordering::SeqCst);
            Ok(Directive::sleep(Duration::from_mins(1)))
        }
    }

    struct OrderedListener {
        id: &'static str,
        log: Arc<Mutex<Vec<String>>>,
    }
    impl WorkerListener for OrderedListener {
        fn on_start(&self) {
            self.log.lock().unwrap().push(format!("{}:start", self.id));
        }
        fn on_stop(&self) {
            self.log.lock().unwrap().push(format!("{}:stop", self.id));
        }
    }

    // ---- Mock Action ----

    struct MockAction {
        results: VecDeque<Result<Directive, String>>,
        call_count: Arc<AtomicU32>,
    }

    impl MockAction {
        fn new(results: Vec<Result<Directive, String>>) -> Self {
            Self {
                results: results.into(),
                call_count: Arc::new(AtomicU32::new(0)),
            }
        }

        fn call_count(&self) -> Arc<AtomicU32> {
            self.call_count.clone()
        }
    }

    impl WorkerAction for MockAction {
        type Payload = ();
        type Error = String;

        async fn execute(&mut self, _cancel: &CancellationToken) -> Result<Directive, String> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            self.results
                .pop_front()
                .unwrap_or(Ok(Directive::sleep(Duration::from_mins(1))))
        }
    }

    /// Zero-pacing config — Proceed is immediate, no auto-poker.
    fn zero_pacing() -> PacingConfig {
        PacingConfig {
            min_interval: Duration::ZERO,
            active_interval: Duration::ZERO,
            ramp_step: Duration::ZERO,
        }
    }

    /// Build a worker with a stored-permit notifier to break the initial Idle
    /// and zero adaptive pacing. No poker — Idle blocks until explicit notify
    /// or cancel.
    fn worker_with_stored_permit(
        action: MockAction,
        cancel: CancellationToken,
    ) -> (WorkerTask<MockAction>, Arc<Notify>) {
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // stored permit breaks initial Idle
        let worker = WorkerBuilder::new("test", cancel)
            .pacing(zero_pacing())
            .notifier(notify.clone())
            .build(action);
        (worker, notify)
    }

    fn worker_with_notifier(
        action: MockAction,
        notify: Arc<Notify>,
        cancel: CancellationToken,
    ) -> WorkerTask<MockAction> {
        WorkerBuilder::new("test", cancel)
            .pacing(zero_pacing())
            .notifier(notify)
            .build(action)
    }

    // ---- Builder Tests ----

    #[test]
    fn builder_no_notifiers() {
        let cancel = CancellationToken::new();
        let action = MockAction::new(vec![]);
        // idle_interval=ZERO suppresses auto-poker
        let worker = WorkerBuilder::new("test", cancel)
            .pacing(PacingConfig {
                ..Default::default()
            })
            .build(action);
        assert!(worker.notifiers.is_empty());
    }

    #[test]
    fn builder_single_notifier() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        let action = MockAction::new(vec![]);
        let worker = WorkerBuilder::new("test", cancel)
            .pacing(PacingConfig {
                ..Default::default()
            })
            .notifier(notify)
            .build(action);
        assert_eq!(worker.notifiers.len(), 1);
    }

    #[test]
    fn builder_multiple_notifiers() {
        let cancel = CancellationToken::new();
        let n1 = Arc::new(Notify::new());
        let n2 = Arc::new(Notify::new());
        let n3 = Arc::new(Notify::new());
        let action = MockAction::new(vec![]);
        let worker = WorkerBuilder::new("test", cancel)
            .pacing(PacingConfig {
                ..Default::default()
            })
            .notifier(n1)
            .notifier(n2)
            .notifier(n3)
            .build(action);
        assert_eq!(worker.notifiers.len(), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn builder_tuning_idle_interval_defers_poker_to_run() {
        let cancel = CancellationToken::new();
        let action = MockAction::new(vec![]);
        let worker = WorkerBuilder::new("test", cancel)
            .pacing(PacingConfig {
                ..Default::default()
            })
            .build(action);
        // Poker is deferred to run() — build() must not tokio::spawn.
        assert_eq!(worker.notifiers.len(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn builder_notifier_plus_deferred_poker() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        let action = MockAction::new(vec![]);
        let worker = WorkerBuilder::new("test", cancel)
            .notifier(notify)
            .pacing(PacingConfig {
                ..Default::default()
            })
            .build(action);
        // Only the explicit notifier at build time; poker deferred to run().
        assert_eq!(worker.notifiers.len(), 1);
    }

    #[test]
    fn builder_with_bulkhead() {
        use crate::bulkhead::{BackoffConfig, Bulkhead, BulkheadConfig, ConcurrencyLimit};
        let cancel = CancellationToken::new();
        let bulkhead = Bulkhead::new(
            "test",
            BulkheadConfig {
                semaphore: ConcurrencyLimit::Unlimited,
                backoff: BackoffConfig {
                    initial: Duration::from_secs(1),
                    max: Duration::from_mins(1),
                    multiplier: 2.0,
                    jitter: 0.0,
                },
            },
        );
        let action = MockAction::new(vec![]);
        let _worker = WorkerBuilder::new("test", cancel)
            .pacing(zero_pacing())
            .bulkhead(bulkhead)
            .build(action);
    }

    // ---- Scheduling Tests ----

    #[tokio::test(start_paused = true)]
    async fn continue_executes_immediately() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle
        let action = MockAction::new(vec![
            Ok(Directive::proceed()),
            Ok(Directive::proceed()),
            Ok(Directive::proceed()),
            Ok(Directive::sleep(Duration::from_mins(1))),
        ]);
        let count = action.call_count();
        // Zero pacing so Proceed is truly immediate, no poker
        let worker = WorkerBuilder::new("test", cancel.clone())
            .pacing(zero_pacing())
            .notifier(notify)
            .build(action);

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel_c.cancel();
        });

        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 4);
    }

    #[tokio::test(start_paused = true)]
    async fn sleep_respects_duration() {
        let cancel = CancellationToken::new();
        let action = MockAction::new(vec![
            Ok(Directive::sleep(Duration::from_millis(100))),
            Ok(Directive::sleep(Duration::from_mins(1))),
        ]);
        let count = action.call_count();
        let (worker, _notify) = worker_with_stored_permit(action, cancel.clone());

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert!(start.elapsed() >= Duration::from_millis(100));
    }

    #[tokio::test(start_paused = true)]
    async fn sleep_zero_is_immediate() {
        let cancel = CancellationToken::new();
        let action = MockAction::new(vec![
            Ok(Directive::sleep(Duration::ZERO)),
            Ok(Directive::sleep(Duration::from_mins(1))),
        ]);
        let count = action.call_count();
        let (worker, _notify) = worker_with_stored_permit(action, cancel.clone());

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel_c.cancel();
        });

        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn idle_wakes_on_notify() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        // Store permit for initial Idle
        notify.notify_one();
        let action = MockAction::new(vec![
            Ok(Directive::idle()),
            Ok(Directive::sleep(Duration::from_mins(1))),
        ]);
        let count = action.call_count();
        let worker = WorkerBuilder::new("test", cancel.clone())
            .notifier(notify.clone())
            .build(action);

        // Send notify to wake from the action-returned Idle
        let notify_c = notify.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            notify_c.notify_one();
        });

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn idle_with_no_notifiers_blocks_until_cancel() {
        let cancel = CancellationToken::new();
        let action = MockAction::new(vec![]);
        let count = action.call_count();
        // No notifiers at all — Idle blocks forever, only cancel wakes
        let worker = WorkerBuilder::new("test", cancel.clone())
            .pacing(PacingConfig {
                ..Default::default()
            })
            .build(action);

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 0);
        assert!(start.elapsed() < Duration::from_millis(200));
    }

    #[tokio::test(start_paused = true)]
    async fn sleep_wakes_early_on_notify() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        // Store permit for initial Idle
        notify.notify_one();
        let action = MockAction::new(vec![
            Ok(Directive::sleep(Duration::from_millis(100))),
            Ok(Directive::sleep(Duration::from_mins(1))),
        ]);
        let count = action.call_count();
        let worker = worker_with_notifier(action, notify.clone(), cancel.clone());

        // Send notify during Sleep — soft sleep wakes early at 20ms
        let notify_c = notify.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            notify_c.notify_one();
        });

        // Cancel shortly after the early wake — proves sleep ended before 100ms
        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        // Second call happened because the 100ms sleep was interrupted at 20ms
        assert_eq!(count.load(Ordering::SeqCst), 2);
        // Total elapsed: ~50ms (cancel), well under 100ms of original sleep
        assert!(start.elapsed() < Duration::from_millis(100));
    }

    // ---- Multi-Notifier Tests ----

    #[tokio::test(start_paused = true)]
    async fn single_notifier_wakes() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // for initial Idle
        let action = MockAction::new(vec![
            Ok(Directive::idle()),
            Ok(Directive::sleep(Duration::from_mins(1))),
        ]);
        let count = action.call_count();
        let worker = worker_with_notifier(action, notify.clone(), cancel.clone());

        let notify_c = notify.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            notify_c.notify_one();
        });

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel_c.cancel();
        });

        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn multiple_notifiers_first_one_wakes() {
        let cancel = CancellationToken::new();
        let n1 = Arc::new(Notify::new());
        let n2 = Arc::new(Notify::new());
        let n3 = Arc::new(Notify::new());
        // Store permit on n1 for initial Idle
        n1.notify_one();
        let action = MockAction::new(vec![
            Ok(Directive::idle()),
            Ok(Directive::sleep(Duration::from_mins(1))),
        ]);
        let count = action.call_count();
        let worker = WorkerBuilder::new("test", cancel.clone())
            .notifier(n1)
            .notifier(n2.clone())
            .notifier(n3)
            .build(action);

        // Fire n2 to wake from the action-returned Idle
        let n2_c = n2.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            n2_c.notify_one();
        });

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn zero_notifiers_blocks_until_cancel() {
        let cancel = CancellationToken::new();
        let action = MockAction::new(vec![]);
        let count = action.call_count();
        let worker = WorkerBuilder::new("test", cancel.clone())
            .pacing(PacingConfig {
                ..Default::default()
            })
            .build(action);

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_c.cancel();
        });

        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn stored_permit_consumed_immediately() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        // Store permit before worker starts
        notify.notify_one();

        let action = MockAction::new(vec![Ok(Directive::sleep(Duration::from_mins(1)))]);
        let count = action.call_count();
        let worker = worker_with_notifier(action, notify, cancel.clone());

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        // Stored permit resolved initial Idle immediately
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn tiered_worker_runs_on_guaranteed_when_shared_closed() {
        use crate::bulkhead::{BackoffConfig, Bulkhead, BulkheadConfig, ConcurrencyLimit};
        use tokio::sync::Semaphore;
        let cancel = CancellationToken::new();
        let shared = Arc::new(Semaphore::new(1));
        shared.close();
        let guaranteed = Arc::new(Semaphore::new(1));
        let bulkhead = Bulkhead::new(
            "test",
            BulkheadConfig {
                semaphore: ConcurrencyLimit::Tiered { guaranteed, shared },
                backoff: BackoffConfig {
                    initial: Duration::ZERO,
                    max: Duration::ZERO,
                    multiplier: 1.0,
                    jitter: 0.0,
                },
            },
        );
        let action = MockAction::new(vec![Ok(Directive::sleep(Duration::from_mins(1)))]);
        let count = action.call_count();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle
        let worker = WorkerBuilder::new("test", cancel.clone())
            .pacing(zero_pacing())
            .bulkhead(bulkhead)
            .notifier(notify)
            .build(action);
        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel_c.cancel();
        });
        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    // ---- Cancellation Tests ----

    #[tokio::test(start_paused = true)]
    async fn cancel_during_idle() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        // Do NOT store permit — initial Idle blocks until cancel fires
        let action = MockAction::new(vec![]);
        let count = action.call_count();
        let worker = worker_with_notifier(action, notify, cancel.clone());

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 0);
        assert!(start.elapsed() < Duration::from_millis(150));
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_during_sleep() {
        let cancel = CancellationToken::new();
        let action = MockAction::new(vec![Ok(Directive::sleep(Duration::from_secs(10)))]);
        let (worker, _notify) = worker_with_stored_permit(action, cancel.clone());

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        assert!(start.elapsed() < Duration::from_millis(200));
    }

    #[tokio::test]
    async fn cancel_between_continues() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle

        let count = Arc::new(AtomicU32::new(0));
        let count_c = count.clone();
        let worker = WorkerBuilder::new("test", cancel.clone())
            .pacing(zero_pacing())
            .notifier(notify)
            .build(AlwaysContinue(count_c));

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_c.cancel();
        });

        worker.run().await;
        assert!(count.load(Ordering::SeqCst) > 0);
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_visible_in_execute() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle
        let worker = WorkerBuilder::new("test", cancel.clone())
            .pacing(PacingConfig { ..zero_pacing() })
            .notifier(notify)
            .build(CheckCancel {
                saw_cancelled: false,
            });

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_c.cancel();
        });

        worker.run().await;
    }

    #[tokio::test(start_paused = true)]
    async fn already_cancelled() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let action = MockAction::new(vec![]);
        let count = action.call_count();
        let (worker, _notify) = worker_with_stored_permit(action, cancel);

        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pass_that_ignores_cancel_is_dropped_after_the_stop_grace() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle
        let worker = WorkerBuilder::new("test", cancel.clone())
            .pacing(zero_pacing())
            .notifier(notify)
            .stop_grace(Duration::from_millis(200))
            .build(NeverReturns);

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_c.cancel();
        });

        let started = Instant::now();
        worker.run().await;
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(250) && elapsed < Duration::from_millis(260),
            "worker should stop at cancel + grace (250ms), took {elapsed:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_pass_that_finishes_within_the_stop_grace_keeps_its_result() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle
        let listener = RecordingListener::default();
        let events = listener.events();
        let finished = Arc::new(AtomicU32::new(0));
        let worker = WorkerBuilder::new("test", cancel.clone())
            .pacing(zero_pacing())
            .notifier(notify)
            .listener(listener)
            .stop_grace(Duration::from_millis(200))
            .build(FinishesAfter {
                work: Duration::from_millis(100),
                finished: finished.clone(),
            });

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel_c.cancel();
        });

        worker.run().await;
        assert_eq!(finished.load(Ordering::SeqCst), 1);
        assert_eq!(
            *events.lock().unwrap(),
            [
                "start",
                "idle",
                "execute_start",
                "complete",
                "sleep",
                "stop"
            ]
        );
    }

    // ---- Error Absorption Tests ----

    #[tokio::test(start_paused = true)]
    async fn error_triggers_escalation_and_retry() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle
        let action = MockAction::new(vec![
            Err("boom".to_owned()),
            Ok(Directive::proceed()),
            Ok(Directive::sleep(Duration::from_mins(1))),
        ]);
        let count = action.call_count();
        let worker = WorkerBuilder::new("test", cancel.clone())
            .pacing(zero_pacing())
            .notifier(notify.clone())
            .build(action);

        // Fire notify to wake from error-Idle
        let notify_c = notify.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            notify_c.notify_one();
        });

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel_c.cancel();
        });

        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn error_on_first_call_retries() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle
        let action = MockAction::new(vec![
            Err("fail".to_owned()),
            Ok(Directive::sleep(Duration::from_mins(1))),
        ]);
        let count = action.call_count();
        let worker = WorkerBuilder::new("test", cancel.clone())
            .pacing(zero_pacing())
            .notifier(notify.clone())
            .build(action);

        // Fire notify to wake from error-Idle
        let notify_c = notify.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            notify_c.notify_one();
        });

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel_c.cancel();
        });

        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn error_applies_backoff_floor() {
        use crate::bulkhead::{BackoffConfig, Bulkhead, BulkheadConfig, ConcurrencyLimit};
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle
        let bulkhead = Bulkhead::new(
            "test",
            BulkheadConfig {
                semaphore: ConcurrencyLimit::Unlimited,
                backoff: BackoffConfig {
                    initial: Duration::from_millis(100),
                    max: Duration::from_secs(10),
                    multiplier: 2.0,
                    jitter: 0.0,
                },
            },
        );
        let action = MockAction::new(vec![
            Err("fail".to_owned()),
            Ok(Directive::sleep(Duration::from_mins(1))),
        ]);
        let count = action.call_count();
        let worker = WorkerBuilder::new("test", cancel.clone())
            .bulkhead(bulkhead)
            .pacing(zero_pacing())
            .notifier(notify.clone())
            .build(action);

        // Fire notify to wake from error-Idle (after backoff floor)
        let notify_c = notify.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            notify_c.notify_one();
        });

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert!(start.elapsed() >= Duration::from_millis(100));
    }

    #[tokio::test(start_paused = true)]
    async fn consecutive_errors_escalate() {
        use crate::bulkhead::{BackoffConfig, Bulkhead, BulkheadConfig, ConcurrencyLimit};
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle
        let bulkhead = Bulkhead::new(
            "test",
            BulkheadConfig {
                semaphore: ConcurrencyLimit::Unlimited,
                backoff: BackoffConfig {
                    initial: Duration::from_millis(10),
                    max: Duration::from_secs(10),
                    multiplier: 2.0,
                    jitter: 0.0,
                },
            },
        );
        let action = MockAction::new(vec![
            Err("e1".to_owned()),
            Err("e2".to_owned()),
            Err("e3".to_owned()),
            Ok(Directive::sleep(Duration::from_mins(1))),
        ]);
        let count = action.call_count();
        let worker = WorkerBuilder::new("test", cancel.clone())
            .bulkhead(bulkhead)
            .pacing(zero_pacing())
            .notifier(notify.clone())
            .build(action);

        // Fire notifies to wake from each error-Idle
        let notify_c = notify.clone();
        tokio::spawn(async move {
            for delay_ms in [20, 50, 100] {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                notify_c.notify_one();
            }
        });

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 4);
        // 3 errors: backoff 10ms + 20ms + 40ms = 70ms minimum
        assert!(start.elapsed() >= Duration::from_millis(70));
    }

    #[tokio::test(start_paused = true)]
    async fn a_worker_outlives_a_hundred_failed_passes_in_a_row() {
        use crate::bulkhead::{BackoffConfig, Bulkhead, BulkheadConfig, ConcurrencyLimit};
        use crate::poker::poker;
        let cancel = CancellationToken::new();
        // 10 ms doubled leaves the range of `Duration` at the 72nd failure.
        let bulkhead = Bulkhead::new(
            "test",
            BulkheadConfig {
                semaphore: ConcurrencyLimit::Unlimited,
                backoff: BackoffConfig {
                    initial: Duration::from_millis(10),
                    max: Duration::from_secs(1),
                    multiplier: 2.0,
                    jitter: 0.0,
                },
            },
        );
        let mut results: Vec<Result<Directive, String>> =
            (0..100).map(|i| Err(format!("e{i}"))).collect();
        results.push(Ok(Directive::sleep(Duration::from_hours(1))));
        let action = MockAction::new(results);
        let count = action.call_count();
        let (timer, _timer_handle) = poker(Duration::from_secs(1), cancel.clone());
        timer.notify_one(); // break initial Idle
        let worker = WorkerBuilder::new("test", cancel.clone())
            .bulkhead(bulkhead)
            .pacing(zero_pacing())
            .notifier(timer)
            .build(action);

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(400)).await;
            cancel_c.cancel();
        });

        worker.run().await;
        // Every failed pass ran, and the worker went on running passes after
        // them until it was cancelled.
        let passes = count.load(Ordering::SeqCst);
        assert!(passes > 100, "only {passes} passes ran");
    }

    #[tokio::test(start_paused = true)]
    async fn success_resets_bulkhead() {
        use crate::bulkhead::{BackoffConfig, Bulkhead, BulkheadConfig, ConcurrencyLimit};
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle
        let bulkhead = Bulkhead::new(
            "test",
            BulkheadConfig {
                semaphore: ConcurrencyLimit::Unlimited,
                backoff: BackoffConfig {
                    initial: Duration::from_millis(50),
                    max: Duration::from_secs(10),
                    multiplier: 2.0,
                    jitter: 0.0,
                },
            },
        );
        let action = MockAction::new(vec![
            Err("e1".to_owned()),     // backoff → 50ms
            Err("e2".to_owned()),     // backoff → 100ms
            Ok(Directive::proceed()), // reset
            Err("e3".to_owned()),     // backoff → 50ms (reset, not 200ms)
            Ok(Directive::sleep(Duration::from_mins(1))),
        ]);
        let count = action.call_count();
        let worker = WorkerBuilder::new("test", cancel.clone())
            .bulkhead(bulkhead)
            .pacing(zero_pacing())
            .notifier(notify.clone())
            .build(action);

        // Fire notifies to wake from each error-Idle (3 errors → 3 notifies)
        let notify_c = notify.clone();
        tokio::spawn(async move {
            for delay_ms in [60, 120, 10] {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                notify_c.notify_one();
            }
        });

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            cancel_c.cancel();
        });

        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 5);
    }

    #[tokio::test(start_paused = true)]
    async fn error_sets_directive_to_idle() {
        use crate::bulkhead::{BackoffConfig, Bulkhead, BulkheadConfig, ConcurrencyLimit};
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        // Store permit for initial Idle
        notify.notify_one();
        let bulkhead = Bulkhead::new(
            "test",
            BulkheadConfig {
                semaphore: ConcurrencyLimit::Unlimited,
                backoff: BackoffConfig {
                    initial: Duration::from_millis(10),
                    max: Duration::from_secs(10),
                    multiplier: 2.0,
                    jitter: 0.0,
                },
            },
        );
        let action = MockAction::new(vec![
            Err("fail".to_owned()),
            Ok(Directive::sleep(Duration::from_mins(1))),
        ]);
        let count = action.call_count();
        let worker = WorkerBuilder::new("test", cancel.clone())
            .bulkhead(bulkhead)
            .pacing(zero_pacing())
            .notifier(notify.clone())
            .build(action);

        // Send notify after error — should wake from the Idle
        let notify_c = notify.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            notify_c.notify_one();
        });

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    // ---- Error Backoff Floor Tests ----

    #[tokio::test(start_paused = true)]
    async fn error_backoff_delays_idle() {
        use crate::bulkhead::{BackoffConfig, Bulkhead, BulkheadConfig, ConcurrencyLimit};
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        let mut bulkhead = Bulkhead::new(
            "test",
            BulkheadConfig {
                semaphore: ConcurrencyLimit::Unlimited,
                backoff: BackoffConfig {
                    initial: Duration::from_millis(200),
                    max: Duration::from_secs(10),
                    multiplier: 2.0,
                    jitter: 0.0,
                },
            },
        );
        bulkhead.escalate();
        let action = MockAction::new(vec![
            Ok(Directive::idle()),
            Ok(Directive::sleep(Duration::from_mins(1))),
        ]);
        let count = action.call_count();
        let worker = WorkerBuilder::new("test", cancel.clone())
            .bulkhead(bulkhead)
            .notifier(notify.clone())
            .pacing(zero_pacing())
            .build(action);

        // Notify to wake from initial Idle (after error backoff floor)
        // and from the action-returned Idle.
        let notify_c = notify.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            notify_c.notify_one(); // wake from initial Idle
            tokio::time::sleep(Duration::from_millis(50)).await;
            notify_c.notify_one(); // wake from action-returned Idle
        });

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 2);
        // Initial Idle waits for error backoff floor (200ms) then notify at 250ms,
        // execute returns Idle, second Idle waits for notify at 300ms.
        assert!(start.elapsed() >= Duration::from_millis(200));
    }

    #[tokio::test(start_paused = true)]
    async fn adaptive_pacing_ramps_down_on_proceed() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle
        let action = MockAction::new(vec![
            Ok(Directive::proceed()),
            Ok(Directive::proceed()),
            Ok(Directive::proceed()),
            Ok(Directive::sleep(Duration::from_mins(1))),
        ]);
        let count = action.call_count();
        // active_interval=30ms, min_interval=10ms, ramp_step=10ms
        // Proceed pacing: 30ms → 20ms → 10ms
        let worker = WorkerBuilder::new("test", cancel.clone())
            .pacing(PacingConfig {
                active_interval: Duration::from_millis(30),
                min_interval: Duration::from_millis(10),
                ramp_step: Duration::from_millis(10),
            })
            .notifier(notify)
            .build(action);

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 4);
        // Total pacing: 30 + 20 + 10 = 60ms minimum
        assert!(start.elapsed() >= Duration::from_millis(60));
    }

    #[tokio::test(start_paused = true)]
    async fn zero_pacing_no_delay() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle
        let action = MockAction::new(vec![
            Ok(Directive::proceed()),
            Ok(Directive::proceed()),
            Ok(Directive::sleep(Duration::from_mins(1))),
        ]);
        let count = action.call_count();
        let worker = WorkerBuilder::new("test", cancel.clone())
            .pacing(zero_pacing())
            .notifier(notify)
            .build(action);

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 3);
        assert!(start.elapsed() < Duration::from_millis(200));
    }

    // ---- Semaphore Integration Tests ----

    #[tokio::test(start_paused = true)]
    async fn semaphore_acquired_before_execute() {
        use crate::bulkhead::{BackoffConfig, Bulkhead, BulkheadConfig, ConcurrencyLimit};
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle
        let sem = Arc::new(tokio::sync::Semaphore::new(1));
        let bulkhead = Bulkhead::new(
            "test",
            BulkheadConfig {
                semaphore: ConcurrencyLimit::Fixed(sem),
                backoff: BackoffConfig {
                    initial: Duration::from_millis(100),
                    max: Duration::from_secs(10),
                    multiplier: 2.0,
                    jitter: 0.0,
                },
            },
        );
        let action = MockAction::new(vec![Ok(Directive::sleep(Duration::from_mins(1)))]);
        let count = action.call_count();
        let worker = WorkerBuilder::new("test", cancel.clone())
            .bulkhead(bulkhead)
            .pacing(zero_pacing())
            .notifier(notify)
            .build(action);

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            cancel_c.cancel();
        });

        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn semaphore_blocks_until_released() {
        use crate::bulkhead::{BackoffConfig, Bulkhead, BulkheadConfig, ConcurrencyLimit};
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle
        let sem = Arc::new(tokio::sync::Semaphore::new(1));
        let permit = sem.clone().acquire_owned().await.unwrap();
        let bulkhead = Bulkhead::new(
            "test",
            BulkheadConfig {
                semaphore: ConcurrencyLimit::Fixed(sem),
                backoff: BackoffConfig {
                    initial: Duration::from_millis(100),
                    max: Duration::from_secs(10),
                    multiplier: 2.0,
                    jitter: 0.0,
                },
            },
        );
        let action = MockAction::new(vec![Ok(Directive::sleep(Duration::from_mins(1)))]);
        let count = action.call_count();
        let worker = WorkerBuilder::new("test", cancel.clone())
            .bulkhead(bulkhead)
            .pacing(zero_pacing())
            .notifier(notify)
            .build(action);

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            drop(permit);
        });

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(start.elapsed() >= Duration::from_millis(50));
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_during_semaphore_wait() {
        use crate::bulkhead::{BackoffConfig, Bulkhead, BulkheadConfig, ConcurrencyLimit};
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle
        let sem = Arc::new(tokio::sync::Semaphore::new(0));
        let bulkhead = Bulkhead::new(
            "test",
            BulkheadConfig {
                semaphore: ConcurrencyLimit::Fixed(sem),
                backoff: BackoffConfig {
                    initial: Duration::from_millis(100),
                    max: Duration::from_secs(10),
                    multiplier: 2.0,
                    jitter: 0.0,
                },
            },
        );
        let action = MockAction::new(vec![]);
        let count = action.call_count();
        let worker = WorkerBuilder::new("test", cancel.clone())
            .bulkhead(bulkhead)
            .pacing(zero_pacing())
            .notifier(notify)
            .build(action);

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 0);
        assert!(start.elapsed() < Duration::from_millis(150));
    }

    // ---- Notify Semantics Tests ----

    #[tokio::test(start_paused = true)]
    async fn stored_permit() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        // Store a permit BEFORE the worker starts — consumed by initial Idle
        notify.notify_one();

        let action = MockAction::new(vec![Ok(Directive::sleep(Duration::from_mins(1)))]);
        let count = action.call_count();
        let worker = worker_with_notifier(action, notify, cancel.clone());

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn multiple_coalesce() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        // 5 notifications coalesce to one stored permit
        for _ in 0..5 {
            notify.notify_one();
        }

        let action = MockAction::new(vec![Ok(Directive::sleep(Duration::from_mins(1)))]);
        let count = action.call_count();
        let worker = worker_with_notifier(action, notify, cancel.clone());

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel_c.cancel();
        });

        let start = Instant::now();
        worker.run().await;
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    // ---- Listener Integration Tests ----

    #[derive(Default)]
    struct RecordingListener {
        events: Arc<Mutex<Vec<String>>>,
    }

    impl RecordingListener {
        fn events(&self) -> Arc<Mutex<Vec<String>>> {
            self.events.clone()
        }
    }

    impl WorkerListener for RecordingListener {
        fn on_start(&self) {
            self.events.lock().unwrap().push("start".into());
        }
        fn on_stop(&self) {
            self.events.lock().unwrap().push("stop".into());
        }
        fn on_execute_start(&self) {
            self.events.lock().unwrap().push("execute_start".into());
        }
        fn on_complete(&self, _dur: Duration, _dir: &Directive) {
            self.events.lock().unwrap().push("complete".into());
        }
        fn on_error(&self, _dur: Duration, _err: &str, _fails: u32, _backoff: Duration) {
            self.events.lock().unwrap().push("error".into());
        }
        fn on_idle(&self) {
            self.events.lock().unwrap().push("idle".into());
        }
        fn on_sleep(&self, _dur: Duration) {
            self.events.lock().unwrap().push("sleep".into());
        }
    }

    #[tokio::test(start_paused = true)]
    async fn listener_called_on_start_stop() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let listener = RecordingListener::default();
        let events = listener.events();
        let action = MockAction::new(vec![]);
        let worker = WorkerBuilder::new("test", cancel)
            .listener(listener)
            .build(action);

        worker.run().await;
        let events = events.lock().unwrap();
        assert_eq!(events.first(), Some(&"start".to_owned()));
        assert_eq!(events.last(), Some(&"stop".to_owned()));
    }

    #[tokio::test(start_paused = true)]
    async fn listener_called_on_complete() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle
        let listener = RecordingListener::default();
        let events = listener.events();
        let action = MockAction::new(vec![Ok(Directive::sleep(Duration::from_mins(1)))]);
        let worker = WorkerBuilder::new("test", cancel.clone())
            .listener(listener)
            .pacing(zero_pacing())
            .notifier(notify)
            .build(action);

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            cancel_c.cancel();
        });

        worker.run().await;
        let events = events.lock().unwrap();
        assert!(events.contains(&"complete".to_owned()));
    }

    #[tokio::test(start_paused = true)]
    async fn listener_called_on_error_with_context() {
        let cancel = CancellationToken::new();
        let notify = Arc::new(Notify::new());
        notify.notify_one(); // break initial Idle
        let listener = RecordingListener::default();
        let events = listener.events();
        let action = MockAction::new(vec![
            Err("boom".to_owned()),
            Ok(Directive::sleep(Duration::from_mins(1))),
        ]);
        let worker = WorkerBuilder::new("test", cancel.clone())
            .listener(listener)
            .pacing(zero_pacing())
            .notifier(notify.clone())
            .build(action);

        let cancel_c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            cancel_c.cancel();
        });

        worker.run().await;
        let events = events.lock().unwrap();
        assert!(events.contains(&"error".to_owned()));
    }

    #[tokio::test(start_paused = true)]
    async fn multiple_listeners_called_in_order() {
        let cancel = CancellationToken::new();
        cancel.cancel();

        let shared = Arc::new(Mutex::new(Vec::new()));

        let action = MockAction::new(vec![]);
        let worker = WorkerBuilder::new("test", cancel)
            .listener(OrderedListener {
                id: "A",
                log: shared.clone(),
            })
            .listener(OrderedListener {
                id: "B",
                log: shared.clone(),
            })
            .build(action);

        worker.run().await;
        let log = shared.lock().unwrap();
        assert_eq!(&log[..], &["A:start", "B:start", "A:stop", "B:stop"]);
    }

    // ---- Error policy ----

    /// Upper bound on a whole worker run in the error-policy tests; every one
    /// of them cancels or ends well before it on the paused clock.
    const BOUND: Duration = Duration::from_secs(5);

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    /// A listener event, with the arguments the error-policy tests assert.
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum TimedEvent {
        Start,
        Stop,
        ExecuteStart,
        Complete,
        Error {
            message: String,
            failures: u32,
            backoff: Duration,
        },
        Idle,
        Sleep(Duration),
    }

    /// Records each event with its virtual-clock offset from `start`.
    struct TimedListener {
        start: Instant,
        log: Arc<Mutex<Vec<(Duration, TimedEvent)>>>,
    }

    impl TimedListener {
        fn new() -> Self {
            Self {
                start: Instant::now(),
                log: Arc::new(Mutex::new(Vec::new())),
            }
        }

        fn log(&self) -> Arc<Mutex<Vec<(Duration, TimedEvent)>>> {
            self.log.clone()
        }

        fn record(&self, event: TimedEvent) {
            let offset = self.start.elapsed();
            self.log.lock().unwrap().push((offset, event));
        }
    }

    impl WorkerListener for TimedListener {
        fn on_start(&self) {
            self.record(TimedEvent::Start);
        }
        fn on_stop(&self) {
            self.record(TimedEvent::Stop);
        }
        fn on_execute_start(&self) {
            self.record(TimedEvent::ExecuteStart);
        }
        fn on_complete(&self, _dur: Duration, _dir: &Directive) {
            self.record(TimedEvent::Complete);
        }
        fn on_error(&self, _dur: Duration, err: &str, failures: u32, backoff: Duration) {
            self.record(TimedEvent::Error {
                message: err.to_owned(),
                failures,
                backoff,
            });
        }
        fn on_idle(&self) {
            self.record(TimedEvent::Idle);
        }
        fn on_sleep(&self, dur: Duration) {
            self.record(TimedEvent::Sleep(dur));
        }
    }

    /// One scripted pass of [`ScriptedAction`].
    enum Step {
        Idle,
        Backoff(Duration),
        Fail(&'static str),
        FailAfter(Duration, &'static str),
        Panic(&'static str),
    }

    /// Runs its steps in order, then sleeps a minute per pass, as `MockAction`
    /// does; unlike it, a step can panic or take time.
    struct ScriptedAction {
        steps: VecDeque<Step>,
        call_count: Arc<AtomicU32>,
    }

    impl ScriptedAction {
        fn new(steps: Vec<Step>) -> Self {
            Self {
                steps: steps.into(),
                call_count: Arc::new(AtomicU32::new(0)),
            }
        }

        fn call_count(&self) -> Arc<AtomicU32> {
            self.call_count.clone()
        }
    }

    impl WorkerAction for ScriptedAction {
        type Payload = ();
        type Error = String;

        async fn execute(&mut self, _cancel: &CancellationToken) -> Result<Directive, String> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            match self.steps.pop_front() {
                None => Ok(Directive::sleep(Duration::from_mins(1))),
                Some(Step::Idle) => Ok(Directive::idle()),
                Some(Step::Backoff(d)) => Ok(Directive::backoff(d)),
                Some(Step::Fail(message)) => Err(message.to_owned()),
                Some(Step::FailAfter(work, message)) => {
                    tokio::time::sleep(work).await;
                    Err(message.to_owned())
                }
                Some(Step::Panic(message)) => panic!("{message}"),
            }
        }
    }

    /// A bulkhead whose backoff is 50 ms, then 100 ms, 200 ms, ... (no jitter).
    fn bulkhead_50ms() -> Bulkhead {
        use crate::bulkhead::{BackoffConfig, BulkheadConfig, ConcurrencyLimit};
        Bulkhead::new(
            "test",
            BulkheadConfig {
                semaphore: ConcurrencyLimit::Unlimited,
                backoff: BackoffConfig {
                    initial: ms(50),
                    max: Duration::from_secs(10),
                    multiplier: 2.0,
                    jitter: 0.0,
                },
            },
        )
    }

    /// A builder with the 50 ms bulkhead, zero pacing, the listener and one
    /// notifier holding a stored permit that ends the initial Idle.
    fn error_policy_builder(
        cancel: CancellationToken,
        listener: TimedListener,
    ) -> (WorkerBuilder, Arc<Notify>) {
        let notify = Arc::new(Notify::new());
        notify.notify_one();
        let builder = WorkerBuilder::new("test", cancel)
            .bulkhead(bulkhead_50ms())
            .pacing(zero_pacing())
            .notifier(notify.clone())
            .listener(listener);
        (builder, notify)
    }

    fn cancel_after(cancel: &CancellationToken, after: Duration) {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            cancel.cancel();
        });
    }

    fn notify_after(notify: &Arc<Notify>, after: Duration) {
        let notify = notify.clone();
        tokio::spawn(async move {
            tokio::time::sleep(after).await;
            notify.notify_one();
        });
    }

    fn error(message: &str, failures: u32, backoff: Duration) -> TimedEvent {
        TimedEvent::Error {
            message: message.to_owned(),
            failures,
            backoff,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_pass_runs_again_after_its_backoff_without_a_wakeup() {
        let cancel = CancellationToken::new();
        let listener = TimedListener::new();
        let log = listener.log();
        let action = ScriptedAction::new(vec![Step::Fail("e1"), Step::Fail("e2"), Step::Idle]);
        let count = action.call_count();
        let (builder, _notify) = error_policy_builder(cancel.clone(), listener);
        let worker = builder.on_error(ErrorPolicy::Retry).build(action);
        cancel_after(&cancel, ms(1000));

        tokio::time::timeout(BOUND, worker.run())
            .await
            .expect("the worker stops on cancel");

        assert_eq!(count.load(Ordering::SeqCst), 3);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                (ms(0), TimedEvent::Start),
                (ms(0), TimedEvent::Idle),
                (ms(0), TimedEvent::ExecuteStart),
                (ms(0), error("e1", 1, ms(50))),
                (ms(50), TimedEvent::ExecuteStart),
                (ms(50), error("e2", 2, ms(100))),
                (ms(150), TimedEvent::ExecuteStart),
                (ms(150), TimedEvent::Complete),
                (ms(150), TimedEvent::Idle),
                (ms(1000), TimedEvent::Stop),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_notification_during_the_retry_backoff_does_not_end_it_early() {
        let cancel = CancellationToken::new();
        let listener = TimedListener::new();
        let log = listener.log();
        let action = ScriptedAction::new(vec![Step::Fail("e1"), Step::Idle, Step::Idle]);
        let count = action.call_count();
        let (builder, notify) = error_policy_builder(cancel.clone(), listener);
        let worker = builder.on_error(ErrorPolicy::Retry).build(action);
        notify_after(&notify, ms(10));
        cancel_after(&cancel, ms(1000));

        tokio::time::timeout(BOUND, worker.run())
            .await
            .expect("the worker stops on cancel");

        // The third pass serves the permit stored at 10 ms.
        assert_eq!(count.load(Ordering::SeqCst), 3);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                (ms(0), TimedEvent::Start),
                (ms(0), TimedEvent::Idle),
                (ms(0), TimedEvent::ExecuteStart),
                (ms(0), error("e1", 1, ms(50))),
                (ms(50), TimedEvent::ExecuteStart),
                (ms(50), TimedEvent::Complete),
                (ms(50), TimedEvent::Idle),
                (ms(50), TimedEvent::ExecuteStart),
                (ms(50), TimedEvent::Complete),
                (ms(50), TimedEvent::Idle),
                (ms(1000), TimedEvent::Stop),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_during_the_retry_backoff_stops_the_worker() {
        let cancel = CancellationToken::new();
        let listener = TimedListener::new();
        let log = listener.log();
        let action = ScriptedAction::new(vec![Step::Fail("e1")]);
        let count = action.call_count();
        let (builder, _notify) = error_policy_builder(cancel.clone(), listener);
        let worker = builder.on_error(ErrorPolicy::Retry).build(action);
        cancel_after(&cancel, ms(10));

        tokio::time::timeout(BOUND, worker.run())
            .await
            .expect("the worker stops on cancel");

        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                (ms(0), TimedEvent::Start),
                (ms(0), TimedEvent::Idle),
                (ms(0), TimedEvent::ExecuteStart),
                (ms(0), error("e1", 1, ms(50))),
                (ms(10), TimedEvent::Stop),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_caught_panic_runs_again_after_its_backoff_under_error_policy_retry() {
        let cancel = CancellationToken::new();
        let listener = TimedListener::new();
        let log = listener.log();
        let action = ScriptedAction::new(vec![Step::Panic("p1"), Step::Idle]);
        let count = action.call_count();
        let (builder, _notify) = error_policy_builder(cancel.clone(), listener);
        let worker = builder
            .on_panic(PanicPolicy::CatchAndRetry)
            .on_error(ErrorPolicy::Retry)
            .build(action);
        cancel_after(&cancel, ms(1000));

        tokio::time::timeout(BOUND, worker.run())
            .await
            .expect("the worker stops on cancel");

        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                (ms(0), TimedEvent::Start),
                (ms(0), TimedEvent::Idle),
                (ms(0), TimedEvent::ExecuteStart),
                (ms(0), error("panic: p1", 1, ms(50))),
                (ms(50), TimedEvent::ExecuteStart),
                (ms(50), TimedEvent::Complete),
                (ms(50), TimedEvent::Idle),
                (ms(1000), TimedEvent::Stop),
            ]
        );
    }

    fn bulkhead_with_backoff(
        name: &str,
        semaphore: crate::bulkhead::ConcurrencyLimit,
        backoff: crate::bulkhead::BackoffConfig,
    ) -> Bulkhead {
        Bulkhead::new(name, crate::bulkhead::BulkheadConfig { semaphore, backoff })
    }

    /// The events of a worker under `ErrorPolicy::Retry` whose first two passes
    /// fail.
    async fn two_failures_under_retry(bulkhead: Bulkhead) -> Vec<(Duration, TimedEvent)> {
        let cancel = CancellationToken::new();
        let listener = TimedListener::new();
        let log = listener.log();
        let action = ScriptedAction::new(vec![Step::Fail("e1"), Step::Fail("e2"), Step::Idle]);
        let (builder, _notify) = error_policy_builder(cancel.clone(), listener);
        let worker = builder
            .bulkhead(bulkhead)
            .on_error(ErrorPolicy::Retry)
            .build(action);
        cancel_after(&cancel, ms(1000));
        tokio::time::timeout(BOUND, worker.run())
            .await
            .expect("the worker stops on cancel");
        std::mem::take(&mut *log.lock().unwrap())
    }

    /// A worker built with `bulkhead` waits exactly as one with the default
    /// backoff: about 100 ms, then about 200 ms, each with 30% jitter. The
    /// jitter depends on the bulkhead's name, so both use `name`.
    async fn assert_default_backoff(name: &str, bulkhead: Bulkhead) {
        use crate::bulkhead::{BackoffConfig, ConcurrencyLimit};
        let expected = two_failures_under_retry(bulkhead_with_backoff(
            name,
            ConcurrencyLimit::Unlimited,
            BackoffConfig::default(),
        ))
        .await;
        let waits: Vec<Duration> = expected
            .iter()
            .filter_map(|(_, event)| match event {
                TimedEvent::Error { backoff, .. } => Some(*backoff),
                _ => None,
            })
            .collect();
        assert!(
            matches!(waits[..], [first, second]
                if (ms(70)..=ms(130)).contains(&first) && (ms(140)..=ms(260)).contains(&second)),
            "{waits:?}"
        );
        assert_eq!(two_failures_under_retry(bulkhead).await, expected);
    }

    #[tokio::test(start_paused = true)]
    async fn error_policy_retry_without_a_backoff_uses_the_default_backoff() {
        assert_default_backoff("", Bulkhead::default()).await;
    }

    #[tokio::test(start_paused = true)]
    async fn error_policy_retry_with_a_zero_backoff_cap_uses_the_default_backoff() {
        use crate::bulkhead::{BackoffConfig, ConcurrencyLimit};
        let bulkhead = bulkhead_with_backoff(
            "test",
            ConcurrencyLimit::Unlimited,
            BackoffConfig {
                initial: ms(100),
                max: Duration::ZERO,
                multiplier: 2.0,
                jitter: 0.0,
            },
        );
        assert_default_backoff("test", bulkhead).await;
    }

    #[tokio::test(start_paused = true)]
    async fn error_policy_retry_with_a_zero_initial_backoff_uses_the_default_backoff() {
        use crate::bulkhead::{BackoffConfig, ConcurrencyLimit};
        let bulkhead = bulkhead_with_backoff(
            "test",
            ConcurrencyLimit::Unlimited,
            BackoffConfig {
                initial: Duration::ZERO,
                max: Duration::from_secs(30),
                multiplier: 2.0,
                jitter: 0.0,
            },
        );
        assert_default_backoff("test", bulkhead).await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_default_backoff_keeps_the_bulkheads_concurrency_limit() {
        use crate::bulkhead::{BackoffConfig, ConcurrencyLimit};
        let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
        let _held = semaphore
            .clone()
            .try_acquire_owned()
            .expect("the only permit is free");
        let bulkhead = bulkhead_with_backoff(
            "test",
            ConcurrencyLimit::Fixed(semaphore),
            BackoffConfig {
                initial: Duration::ZERO,
                max: Duration::ZERO,
                multiplier: 2.0,
                jitter: 0.0,
            },
        );
        let cancel = CancellationToken::new();
        let listener = TimedListener::new();
        let log = listener.log();
        let action = ScriptedAction::new(vec![Step::Idle]);
        let count = action.call_count();
        let (builder, _notify) = error_policy_builder(cancel.clone(), listener);
        let worker = builder
            .bulkhead(bulkhead)
            .on_error(ErrorPolicy::Retry)
            .build(action);
        cancel_after(&cancel, ms(1000));

        tokio::time::timeout(BOUND, worker.run())
            .await
            .expect("the worker stops on cancel");

        assert_eq!(count.load(Ordering::SeqCst), 0);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                (ms(0), TimedEvent::Start),
                (ms(0), TimedEvent::Idle),
                (ms(1000), TimedEvent::Stop),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_retry_backoff_counts_from_the_end_of_the_failed_pass() {
        let cancel = CancellationToken::new();
        let listener = TimedListener::new();
        let log = listener.log();
        let action = ScriptedAction::new(vec![Step::FailAfter(ms(80), "e1"), Step::Idle]);
        let count = action.call_count();
        let (builder, _notify) = error_policy_builder(cancel.clone(), listener);
        let worker = builder.on_error(ErrorPolicy::Retry).build(action);
        cancel_after(&cancel, ms(1000));

        tokio::time::timeout(BOUND, worker.run())
            .await
            .expect("the worker stops on cancel");

        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                (ms(0), TimedEvent::Start),
                (ms(0), TimedEvent::Idle),
                (ms(0), TimedEvent::ExecuteStart),
                (ms(80), error("e1", 1, ms(50))),
                (ms(130), TimedEvent::ExecuteStart),
                (ms(130), TimedEvent::Complete),
                (ms(130), TimedEvent::Idle),
                (ms(1000), TimedEvent::Stop),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn under_error_policy_idle_the_floor_still_counts_from_the_pass_start() {
        let cancel = CancellationToken::new();
        let listener = TimedListener::new();
        let log = listener.log();
        let action = ScriptedAction::new(vec![Step::FailAfter(ms(80), "e1"), Step::Idle]);
        let count = action.call_count();
        let (builder, notify) = error_policy_builder(cancel.clone(), listener);
        let worker = builder.build(action);
        notify_after(&notify, ms(90));
        cancel_after(&cancel, ms(1000));

        tokio::time::timeout(BOUND, worker.run())
            .await
            .expect("the worker stops on cancel");

        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                (ms(0), TimedEvent::Start),
                (ms(0), TimedEvent::Idle),
                (ms(0), TimedEvent::ExecuteStart),
                (ms(80), error("e1", 1, ms(50))),
                (ms(80), TimedEvent::Idle),
                (ms(90), TimedEvent::ExecuteStart),
                (ms(90), TimedEvent::Complete),
                (ms(90), TimedEvent::Idle),
                (ms(1000), TimedEvent::Stop),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_panic_under_propagate_ends_the_worker_even_under_error_policy_retry() {
        let cancel = CancellationToken::new();
        let listener = TimedListener::new();
        let log = listener.log();
        let action = ScriptedAction::new(vec![Step::Panic("p1")]);
        let count = action.call_count();
        let (builder, _notify) = error_policy_builder(cancel.clone(), listener);
        let worker = builder.on_error(ErrorPolicy::Retry).build(action);

        let handle = tokio::spawn(worker.run());
        let joined = tokio::time::timeout(BOUND, handle)
            .await
            .expect("the worker task ends on the panic");

        let Err(join_error) = joined else {
            panic!("the worker task returned instead of panicking");
        };
        assert!(join_error.is_panic());
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                (ms(0), TimedEvent::Start),
                (ms(0), TimedEvent::Idle),
                (ms(0), TimedEvent::ExecuteStart),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_caught_panic_waits_for_a_wakeup_under_error_policy_idle() {
        let cancel = CancellationToken::new();
        let listener = TimedListener::new();
        let log = listener.log();
        let action = ScriptedAction::new(vec![Step::Panic("p1"), Step::Idle]);
        let count = action.call_count();
        let (builder, notify) = error_policy_builder(cancel.clone(), listener);
        let worker = builder.on_panic(PanicPolicy::CatchAndRetry).build(action);
        let count_before_wakeup = Arc::new(AtomicU32::new(0));
        {
            let count = count.clone();
            let count_before_wakeup = count_before_wakeup.clone();
            tokio::spawn(async move {
                tokio::time::sleep(ms(999)).await;
                count_before_wakeup.store(count.load(Ordering::SeqCst), Ordering::SeqCst);
            });
        }
        notify_after(&notify, ms(1000));
        cancel_after(&cancel, ms(2000));

        tokio::time::timeout(BOUND, worker.run())
            .await
            .expect("the worker stops on cancel");

        assert_eq!(count_before_wakeup.load(Ordering::SeqCst), 1);
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                (ms(0), TimedEvent::Start),
                (ms(0), TimedEvent::Idle),
                (ms(0), TimedEvent::ExecuteStart),
                (ms(0), error("panic: p1", 1, ms(50))),
                (ms(0), TimedEvent::Idle),
                (ms(1000), TimedEvent::ExecuteStart),
                (ms(1000), TimedEvent::Complete),
                (ms(1000), TimedEvent::Idle),
                (ms(2000), TimedEvent::Stop),
            ]
        );
    }

    /// The bulkhead name whose first 1 ns backoff jitters below half a
    /// nanosecond and rounds to zero.
    const ZERO_FLOOR_NAME: &str = "w7";

    #[tokio::test(start_paused = true)]
    async fn a_retry_backoff_that_rounds_to_zero_still_waits_before_the_next_pass() {
        use crate::bulkhead::{BackoffConfig, BulkheadConfig, ConcurrencyLimit};
        let cancel = CancellationToken::new();
        let listener = TimedListener::new();
        let log = listener.log();
        let action = ScriptedAction::new(vec![Step::Fail("e1"), Step::Idle]);
        let count = action.call_count();
        let bulkhead = Bulkhead::new(
            ZERO_FLOOR_NAME,
            BulkheadConfig {
                semaphore: ConcurrencyLimit::Unlimited,
                backoff: BackoffConfig {
                    initial: Duration::from_nanos(1),
                    max: Duration::from_nanos(1),
                    multiplier: 1.0,
                    jitter: 1.0,
                },
            },
        );
        let (builder, _notify) = error_policy_builder(cancel.clone(), listener);
        let worker = builder
            .bulkhead(bulkhead)
            .on_error(ErrorPolicy::Retry)
            .build(action);
        cancel_after(&cancel, ms(1000));

        tokio::time::timeout(BOUND, worker.run())
            .await
            .expect("the worker stops on cancel");

        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                (ms(0), TimedEvent::Start),
                (ms(0), TimedEvent::Idle),
                (ms(0), TimedEvent::ExecuteStart),
                (ms(0), error("e1", 1, Duration::ZERO)),
                (ms(1), TimedEvent::ExecuteStart),
                (ms(1), TimedEvent::Complete),
                (ms(1), TimedEvent::Idle),
                (ms(1000), TimedEvent::Stop),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_notification_during_a_backoff_does_not_end_it_early() {
        let cancel = CancellationToken::new();
        let listener = TimedListener::new();
        let log = listener.log();
        let action = ScriptedAction::new(vec![Step::Backoff(ms(50)), Step::Idle, Step::Idle]);
        let count = action.call_count();
        let (builder, notify) = error_policy_builder(cancel.clone(), listener);
        let worker = builder.on_error(ErrorPolicy::Retry).build(action);
        notify_after(&notify, ms(10));
        cancel_after(&cancel, ms(1000));

        tokio::time::timeout(BOUND, worker.run())
            .await
            .expect("the worker stops on cancel");

        // The third pass serves the permit stored at 10 ms.
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                (ms(0), TimedEvent::Start),
                (ms(0), TimedEvent::Idle),
                (ms(0), TimedEvent::ExecuteStart),
                (ms(0), TimedEvent::Complete),
                (ms(0), TimedEvent::Sleep(ms(50))),
                (ms(50), TimedEvent::ExecuteStart),
                (ms(50), TimedEvent::Complete),
                (ms(50), TimedEvent::Idle),
                (ms(50), TimedEvent::ExecuteStart),
                (ms(50), TimedEvent::Complete),
                (ms(50), TimedEvent::Idle),
                (ms(1000), TimedEvent::Stop),
            ]
        );
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn cancelling_during_a_backoff_stops_the_worker_at_once() {
        let cancel = CancellationToken::new();
        let listener = TimedListener::new();
        let log = listener.log();
        let action = ScriptedAction::new(vec![Step::Backoff(Duration::from_mins(1))]);
        let count = action.call_count();
        let (builder, _notify) = error_policy_builder(cancel.clone(), listener);
        let worker = builder.on_error(ErrorPolicy::Retry).build(action);
        cancel_after(&cancel, ms(10));

        tokio::time::timeout(BOUND, worker.run())
            .await
            .expect("the worker stops on cancel");

        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                (ms(0), TimedEvent::Start),
                (ms(0), TimedEvent::Idle),
                (ms(0), TimedEvent::ExecuteStart),
                (ms(0), TimedEvent::Complete),
                (ms(0), TimedEvent::Sleep(Duration::from_mins(1))),
                (ms(10), TimedEvent::Stop),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_backoff_pass_resets_the_bulkhead_like_any_completed_pass() {
        let cancel = CancellationToken::new();
        let listener = TimedListener::new();
        let log = listener.log();
        let action = ScriptedAction::new(vec![
            Step::Fail("e1"),
            Step::Fail("e2"),
            Step::Backoff(ms(20)),
            Step::Fail("e3"),
            Step::Idle,
        ]);
        let count = action.call_count();
        let (builder, _notify) = error_policy_builder(cancel.clone(), listener);
        let worker = builder.on_error(ErrorPolicy::Retry).build(action);
        cancel_after(&cancel, ms(1000));

        tokio::time::timeout(BOUND, worker.run())
            .await
            .expect("the worker stops on cancel");

        assert_eq!(count.load(Ordering::SeqCst), 5);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                (ms(0), TimedEvent::Start),
                (ms(0), TimedEvent::Idle),
                (ms(0), TimedEvent::ExecuteStart),
                (ms(0), error("e1", 1, ms(50))),
                (ms(50), TimedEvent::ExecuteStart),
                (ms(50), error("e2", 2, ms(100))),
                (ms(150), TimedEvent::ExecuteStart),
                (ms(150), TimedEvent::Complete),
                (ms(150), TimedEvent::Sleep(ms(20))),
                (ms(170), TimedEvent::ExecuteStart),
                (ms(170), error("e3", 1, ms(50))),
                (ms(220), TimedEvent::ExecuteStart),
                (ms(220), TimedEvent::Complete),
                (ms(220), TimedEvent::Idle),
                (ms(1000), TimedEvent::Stop),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_zero_backoff_still_waits_before_the_next_pass() {
        let cancel = CancellationToken::new();
        let listener = TimedListener::new();
        let log = listener.log();
        let action = ScriptedAction::new(vec![Step::Backoff(Duration::ZERO), Step::Idle]);
        let count = action.call_count();
        let (builder, _notify) = error_policy_builder(cancel.clone(), listener);
        let worker = builder.on_error(ErrorPolicy::Retry).build(action);
        cancel_after(&cancel, ms(1000));

        tokio::time::timeout(BOUND, worker.run())
            .await
            .expect("the worker stops on cancel");

        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(
            *log.lock().unwrap(),
            vec![
                (ms(0), TimedEvent::Start),
                (ms(0), TimedEvent::Idle),
                (ms(0), TimedEvent::ExecuteStart),
                (ms(0), TimedEvent::Complete),
                (ms(0), TimedEvent::Sleep(Duration::ZERO)),
                (ms(1), TimedEvent::ExecuteStart),
                (ms(1), TimedEvent::Complete),
                (ms(1), TimedEvent::Idle),
                (ms(1000), TimedEvent::Stop),
            ]
        );
    }
}
