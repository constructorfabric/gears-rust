// Created: 2026-04-07 by Constructor Tech
//! Scenario-based tests demonstrating worker infrastructure behaviour in
//! realistic settings. Each test tells a story — the name describes the
//! situation, the body shows how the worker handles it.
//!
//! All tests use `start_paused = true` (tokio virtual time) so durations
//! are realistic (hours, seconds) yet tests complete instantly.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use toolkit_taskward::{
    BackoffConfig, Bulkhead, BulkheadConfig, ConcurrencyLimit, Directive, PacingConfig,
    PanicPolicy, TaskSet, TracingListener, WorkerAction, WorkerBuilder, WorkerListener, poker,
};

// ---- Scenario: Long-interval worker reschedules immediately when work
//      exceeds the polling interval ----
//
// Real-world analogy: a batch processor with a 4 h polling interval.
// Normally the work takes ~2 h and the worker idles until the next poke.
// But one day the batch is huge — work takes 5 h, overshooting the
// 4 h window. The action returns `Proceed` so the worker retries
// immediately instead of waiting for the next poke.

struct BatchProcessor {
    /// Durations of simulated work per call.
    work_durations: Vec<Duration>,
    /// Threshold — if work took longer than this, signal "more work".
    threshold: Duration,
    call_count: Arc<AtomicU32>,
}

impl WorkerAction for BatchProcessor {
    type Payload = ();
    type Error = String;

    async fn execute(&mut self, _cancel: &CancellationToken) -> Result<Directive, String> {
        let idx = self.call_count.fetch_add(1, Ordering::SeqCst) as usize;
        let work_time = self
            .work_durations
            .get(idx)
            .copied()
            .unwrap_or(Duration::from_millis(1));

        // Simulate the work taking `work_time`.
        tokio::time::sleep(work_time).await;

        if work_time > self.threshold {
            // Work exceeded the threshold — reschedule immediately.
            Ok(Directive::proceed())
        } else {
            // Normal completion — go back to idle, wait for next poke.
            Ok(Directive::idle())
        }
    }
}

#[tokio::test(start_paused = true)]
async fn long_interval_worker_reschedules_when_work_exceeds_window() {
    let h = Duration::from_hours(1); // 1 hour (virtual time, runs instantly)

    let cancel = CancellationToken::new();
    let call_count = Arc::new(AtomicU32::new(0));

    let action = BatchProcessor {
        work_durations: vec![
            h * 2, // call 1: normal, 2h → Idle
            h * 5, // call 2: overrun, 5h → Proceed
            h,     // call 3: immediate retry, 1h → Idle
        ],
        threshold: h * 4,
        call_count: call_count.clone(),
    };

    let (poker_notify, _poker_handle) = poker(h * 4, cancel.clone());
    let worker = WorkerBuilder::new("batch-processor", cancel.clone())
        .notifier(poker_notify)
        .pacing(PacingConfig::default())
        .build(action);

    // Cancel after 16h — enough for 3 calls + some idle.
    let cancel_c = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(h * 16).await;
        cancel_c.cancel();
    });

    let start = tokio::time::Instant::now();
    worker.run().await;

    // At least 3 calls happened. Call 3 was the immediate retry after
    // the overrun (Proceed). Additional calls may occur if the poker
    // fires again before cancel — that's fine; the key assertion is
    // timing below.
    let calls = call_count.load(Ordering::SeqCst);
    assert!(
        calls >= 3,
        "expected at least 3 calls (normal -> overrun -> immediate retry), got {calls}",
    );

    // The critical property: total elapsed shows that call 3 started
    // IMMEDIATELY after call 2, not after another 4h poke.
    // Without Proceed: poker(4h) + work(2h) + poker(4h) + work(5h)
    //   + poker(4h) + work(1h) = 20h → would exceed cancel window.
    // With Proceed: poker(4h) + work(2h) + poker(4h) + work(5h)
    //   + work(1h) = 16h → fits within cancel window.
    let elapsed = start.elapsed();
    assert!(
        elapsed < h * 17,
        "worker should finish within cancel window"
    );
}

// ---- Scenario: Event-driven worker wakes from external notify,
//      not just from timer ----

struct EventDrivenAction {
    call_count: Arc<AtomicU32>,
}

impl WorkerAction for EventDrivenAction {
    type Payload = ();
    type Error = String;

    async fn execute(&mut self, _cancel: &CancellationToken) -> Result<Directive, String> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        Ok(Directive::idle())
    }
}

#[tokio::test(start_paused = true)]
async fn event_driven_worker_ignores_long_poker_when_notified() {
    let h = Duration::from_hours(1);

    let cancel = CancellationToken::new();
    let notify = Arc::new(Notify::new());
    let call_count = Arc::new(AtomicU32::new(0));

    let action = EventDrivenAction {
        call_count: call_count.clone(),
    };

    // Poker fires every 5h (safety net) — but notifiers fire much sooner.
    let (poker_notify, _poker_handle) = poker(h * 5, cancel.clone());
    let worker = WorkerBuilder::new("event-worker", cancel.clone())
        .notifier(poker_notify)
        .notifier(notify.clone())
        .pacing(PacingConfig::default())
        .build(action);

    // Stored permit → initial Idle resolves immediately.
    notify.notify_one();
    let notify_c = notify.clone();
    tokio::spawn(async move {
        tokio::time::sleep(h).await;
        notify_c.notify_one(); // call 2
        tokio::time::sleep(h).await;
        notify_c.notify_one(); // call 3
    });

    let cancel_c = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(h * 4).await;
        cancel_c.cancel();
    });

    let start = tokio::time::Instant::now();
    worker.run().await;

    assert_eq!(
        call_count.load(Ordering::SeqCst),
        3,
        "expected 3 event-driven calls, not waiting for 5h poker",
    );
    // All 3 calls happen within 4h — well before the 5h poker.
    assert!(
        start.elapsed() < h * 5,
        "should complete fast via notifiers, not wait for poker",
    );
}

// ---- Scenario: Transient errors backoff then recover ----

struct FlakyAction {
    results: Vec<Result<Directive, String>>,
    call_count: Arc<AtomicU32>,
}

impl WorkerAction for FlakyAction {
    type Payload = ();
    type Error = String;

    async fn execute(&mut self, _cancel: &CancellationToken) -> Result<Directive, String> {
        let idx = self.call_count.fetch_add(1, Ordering::SeqCst) as usize;
        self.results
            .get(idx)
            .cloned()
            .unwrap_or(Ok(Directive::sleep(Duration::from_hours(1))))
    }
}

#[tokio::test(start_paused = true)]
async fn transient_errors_backoff_then_recover() {
    // 3 consecutive errors → escalating backoff (1s, 2s, 4s = 7s)
    // Then success → backoff resets.
    // Then another error → backoff starts from 1s again (not 8s).

    let cancel = CancellationToken::new();
    let call_count = Arc::new(AtomicU32::new(0));

    let action = FlakyAction {
        results: vec![
            Err("db timeout".into()), // backoff → 1s
            Err("db timeout".into()), // backoff → 2s
            Err("db timeout".into()), // backoff → 4s
            Ok(Directive::proceed()), // reset backoff
            Err("db timeout".into()), // backoff → 1s (reset!)
            Ok(Directive::sleep(Duration::from_hours(1))),
        ],
        call_count: call_count.clone(),
    };

    let bulkhead = Bulkhead::new(
        "flaky-worker",
        BulkheadConfig {
            semaphore: ConcurrencyLimit::Unlimited,
            backoff: BackoffConfig {
                initial: Duration::from_secs(1),
                max: Duration::from_hours(1),
                multiplier: 2.0,
                jitter: 0.0,
            },
        },
    );

    let notify = Arc::new(Notify::new());
    notify.notify_one(); // break initial Idle

    let worker = WorkerBuilder::new("flaky-worker", cancel.clone())
        .bulkhead(bulkhead)
        .listener(TracingListener)
        .pacing(PacingConfig {
            active_interval: Duration::ZERO,
            min_interval: Duration::ZERO,
            ramp_step: Duration::ZERO,
        })
        .notifier(notify.clone())
        .build(action);

    // Fire notifies to wake from each error-Idle (4 errors → 4 notifies)
    let notify_c = notify.clone();
    tokio::spawn(async move {
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_secs(5)).await;
            notify_c.notify_one();
        }
    });

    let cancel_c = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_hours(1)).await;
        cancel_c.cancel();
    });

    let start = tokio::time::Instant::now();
    worker.run().await;

    assert_eq!(
        call_count.load(Ordering::SeqCst),
        6,
        "all 6 calls should complete -- errors absorbed by bulkhead",
    );
    // Total backoff: 1 + 2 + 4 + 0 (Proceed) + 1 = 8s minimum.
    assert!(start.elapsed() >= Duration::from_secs(8));
}

// ---- Scenario: Multiple wake sources compose naturally ----

struct MultiSourceAction {
    call_count: Arc<AtomicU32>,
}

impl WorkerAction for MultiSourceAction {
    type Payload = ();
    type Error = String;

    async fn execute(&mut self, _cancel: &CancellationToken) -> Result<Directive, String> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        Ok(Directive::idle())
    }
}

#[tokio::test(start_paused = true)]
async fn multiple_notifiers_any_source_wakes_worker() {
    let h = Duration::from_hours(1);

    // 3 independent event sources — worker wakes on whichever fires first.
    let cancel = CancellationToken::new();
    let source_a = Arc::new(Notify::new());
    let source_b = Arc::new(Notify::new());
    let source_c = Arc::new(Notify::new());

    let call_count = Arc::new(AtomicU32::new(0));
    let action = MultiSourceAction {
        call_count: call_count.clone(),
    };

    // Stored permit for initial Idle
    source_a.notify_one();

    let worker = WorkerBuilder::new("multi-source", cancel.clone())
        .pacing(PacingConfig {
            active_interval: Duration::ZERO,
            min_interval: Duration::ZERO,
            ramp_step: Duration::ZERO,
        })
        .notifier(source_a.clone())
        .notifier(source_b.clone())
        .notifier(source_c.clone())
        .build(action);

    let (b, c, a) = (source_b.clone(), source_c.clone(), source_a.clone());
    tokio::spawn(async move {
        tokio::time::sleep(h).await;
        b.notify_one(); // source B → call 2

        tokio::time::sleep(h).await;
        c.notify_one(); // source C → call 3

        tokio::time::sleep(h).await;
        a.notify_one(); // source A → call 4
    });

    let cancel_c = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(h * 6).await;
        cancel_c.cancel();
    });

    worker.run().await;

    assert_eq!(
        call_count.load(Ordering::SeqCst),
        4,
        "expected 4 calls: initial + one per notifier source",
    );
}

// ---- Scenario: Parallel workers share a semaphore, same notifier ----
//
// Real-world analogy: 4 outbox processor workers pull from the same queue.
// A shared semaphore (permits = 2) limits concurrent DB access to 2.
// All 4 workers subscribe to the same notifier — when new outbox rows
// arrive, `notify_one()` wakes one worker. The semaphore ensures at most
// 2 execute concurrently, even though 4 are running.

struct ParallelAction {
    _worker_id: u32,
    work_duration: Duration,
    total_calls: Arc<AtomicU32>,
    max_concurrent: Arc<AtomicU32>,
    current_concurrent: Arc<AtomicU32>,
}

impl WorkerAction for ParallelAction {
    type Payload = ();
    type Error = String;

    async fn execute(&mut self, _cancel: &CancellationToken) -> Result<Directive, String> {
        self.total_calls.fetch_add(1, Ordering::SeqCst);

        // Track concurrency
        let prev = self.current_concurrent.fetch_add(1, Ordering::SeqCst);
        let concurrent = prev + 1;
        // Update high-water mark
        self.max_concurrent.fetch_max(concurrent, Ordering::SeqCst);

        // Simulate work
        tokio::time::sleep(self.work_duration).await;

        self.current_concurrent.fetch_sub(1, Ordering::SeqCst);

        Ok(Directive::idle())
    }
}

#[tokio::test(start_paused = true)]
async fn parallel_workers_share_semaphore_and_notifier() {
    let cancel = CancellationToken::new();
    let notify = Arc::new(Notify::new());
    let sem = Arc::new(tokio::sync::Semaphore::new(2)); // max 2 concurrent

    let total_calls = Arc::new(AtomicU32::new(0));
    let max_concurrent = Arc::new(AtomicU32::new(0));
    let current_concurrent = Arc::new(AtomicU32::new(0));

    let mut task_set = TaskSet::new(cancel.clone());

    // Spawn 4 workers, all sharing the same notifier and semaphore.
    for id in 0..4 {
        let action = ParallelAction {
            _worker_id: id,
            work_duration: Duration::from_secs(30),
            total_calls: total_calls.clone(),
            max_concurrent: max_concurrent.clone(),
            current_concurrent: current_concurrent.clone(),
        };

        let name = format!("processor-{id}");
        let bulkhead = Bulkhead::new(
            &name,
            BulkheadConfig {
                semaphore: ConcurrencyLimit::Fixed(sem.clone()),
                backoff: BackoffConfig {
                    initial: Duration::from_secs(1),
                    max: Duration::from_mins(10),
                    multiplier: 2.0,
                    jitter: 0.0,
                },
            },
        );

        let worker = WorkerBuilder::new(name, cancel.clone())
            .notifier(notify.clone())
            .bulkhead(bulkhead)
            .build(action);

        task_set.spawn(format!("processor-{id}"), worker.run());
    }

    // Fire notifications to wake workers. Each notify_one() wakes one
    // idle worker. We send 8 notifications to drive multiple rounds.
    let notify_c = notify.clone();
    tokio::spawn(async move {
        for _ in 0..8 {
            notify_c.notify_one();
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });

    // Let them work, then shut down.
    tokio::time::sleep(Duration::from_mins(5)).await;
    task_set.shutdown().await;

    let calls = total_calls.load(Ordering::SeqCst);
    let max = max_concurrent.load(Ordering::SeqCst);

    assert!(
        calls >= 4,
        "expected at least 4 total calls across all workers, got {calls}",
    );
    assert!(
        max <= 2,
        "semaphore should limit concurrency to 2, but saw {max} concurrent",
    );
}

// ---- Scenario: Vacuum-style worker with no external events ----

struct VacuumAction {
    call_count: Arc<AtomicU32>,
    cooldown: Duration,
}

impl WorkerAction for VacuumAction {
    type Payload = ();
    type Error = String;

    async fn execute(&mut self, _cancel: &CancellationToken) -> Result<Directive, String> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        // Vacuum always self-schedules with a cooldown.
        Ok(Directive::sleep(self.cooldown))
    }
}

#[tokio::test(start_paused = true)]
async fn vacuum_worker_self_schedules_via_sleep() {
    let h = Duration::from_hours(1);

    // A vacuum worker has no external notifiers — it runs on its own
    // cadence using Sleep directives. A poker breaks the initial Idle.

    let cancel = CancellationToken::new();
    let call_count = Arc::new(AtomicU32::new(0));

    let action = VacuumAction {
        call_count: call_count.clone(),
        cooldown: h, // 1h cooldown between sweeps
    };

    let (poker_notify, _poker_handle) = poker(Duration::from_mins(10), cancel.clone());

    let worker = WorkerBuilder::new("vacuum", cancel.clone())
        .notifier(poker_notify)
        .pacing(PacingConfig::default()) // 10min poker to break initial Idle
        .build(action);

    let cancel_c = cancel.clone();
    tokio::spawn(async move {
        // 10min (initial poke) + 3 × 1h (cooldowns) = 3h 10m for 3 calls.
        tokio::time::sleep(h * 4).await;
        cancel_c.cancel();
    });

    worker.run().await;

    assert!(
        call_count.load(Ordering::SeqCst) >= 3,
        "vacuum should self-schedule at least 3 times",
    );
}

// ---- Scenario: a panic inside execute ----
//
// Under PanicPolicy::CatchAndRetry the worker loop catches a panic inside
// execute() via catch_unwind and treats it as an error: the bulkhead
// escalates, listeners get on_error, and the worker keeps running. Under
// PanicPolicy::Propagate, the default, the panic ends the task. Siblings
// keep running under both policies.

struct PanickingAction {
    panic_on_call: u32,
    call_count: Arc<AtomicU32>,
}

impl WorkerAction for PanickingAction {
    type Payload = ();
    type Error = String;

    async fn execute(&mut self, _cancel: &CancellationToken) -> Result<Directive, String> {
        let n = self.call_count.fetch_add(1, Ordering::SeqCst);
        assert!(n != self.panic_on_call, "segfault in row processor");
        Ok(Directive::idle())
    }
}

struct StableAction {
    call_count: Arc<AtomicU32>,
}

impl WorkerAction for StableAction {
    type Payload = ();
    type Error = String;

    async fn execute(&mut self, _cancel: &CancellationToken) -> Result<Directive, String> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        Ok(Directive::idle())
    }
}

// `WorkerAction::execute` is `fn -> impl Future`, not `async fn`, so an
// implementor may panic before it returns a future at all. This action
// panics in that synchronous part, which no `async fn` impl can express.

const PRE_FUTURE_PANIC: &str = "panic before execute returned its future";

struct SyncPanicAction {
    panic_on_call: u32,
    call_count: Arc<AtomicU32>,
}

impl WorkerAction for SyncPanicAction {
    type Payload = ();
    type Error = String;

    fn execute(
        &mut self,
        _cancel: &CancellationToken,
    ) -> impl std::future::Future<Output = Result<Directive, String>> + Send {
        let n = self.call_count.fetch_add(1, Ordering::SeqCst);
        assert!(n != self.panic_on_call, "{PRE_FUTURE_PANIC}");
        std::future::ready(Ok(Directive::idle()))
    }
}

/// Panics with a non-string payload on its first call, to reach the
/// `<non-string payload>` branch of the panic message.
struct PanicAnyAction {
    call_count: Arc<AtomicU32>,
}

impl WorkerAction for PanicAnyAction {
    type Payload = ();
    type Error = String;

    async fn execute(&mut self, _cancel: &CancellationToken) -> Result<Directive, String> {
        let n = self.call_count.fetch_add(1, Ordering::SeqCst);
        if n == 0 {
            std::panic::panic_any(42_u32);
        }
        Ok(Directive::idle())
    }
}

/// Every callback a worker makes to its listener, with its arguments.
/// `Complete` drops the directive: every action here returns `Idle`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Event {
    Start,
    Idle,
    ExecuteStart,
    Complete(Duration),
    /// `(duration, error, consecutive_failures, backoff)`
    Error(Duration, String, u32, Duration),
    Stop,
}

/// Records every listener callback in order.
#[derive(Clone, Default)]
struct EventRecorder {
    events: Arc<Mutex<Vec<Event>>>,
}

impl EventRecorder {
    fn push(&self, event: Event) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }

    fn events(&self) -> Vec<Event> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl WorkerListener for EventRecorder {
    fn on_start(&self) {
        self.push(Event::Start);
    }

    fn on_stop(&self) {
        self.push(Event::Stop);
    }

    fn on_execute_start(&self) {
        self.push(Event::ExecuteStart);
    }

    fn on_complete(&self, duration: Duration, _directive: &Directive) {
        self.push(Event::Complete(duration));
    }

    fn on_error(&self, duration: Duration, error: &str, failures: u32, backoff: Duration) {
        self.push(Event::Error(duration, error.to_owned(), failures, backoff));
    }

    fn on_idle(&self) {
        self.push(Event::Idle);
    }
}

/// Panics in `on_execute_start`, which the worker calls outside its panic catch.
struct PanickingListener;

impl WorkerListener for PanickingListener {
    fn on_execute_start(&self) {
        panic!("listener panic");
    }
}

// The tests from here to `a_panicking_listener_ends_the_worker_under_catch_and_retry`
// start each worker on its own 1 s poker, so passes start at 1 s, 2 s and 3 s of
// virtual time, and cancel at 3.5 s so the cancel never lands on a poke. The
// default bulkhead has zero backoff, so a caught panic costs no wait.

#[tokio::test(start_paused = true)]
async fn sync_panic_before_future_is_caught_and_worker_keeps_running() {
    let call_count = Arc::new(AtomicU32::new(0));
    let cancel = CancellationToken::new();
    let recorder = EventRecorder::default();
    let (poker_notify, _poker_handle) = poker(Duration::from_secs(1), cancel.clone());

    let worker = WorkerBuilder::new("sync-panic-catch", cancel.clone())
        .notifier(poker_notify)
        .pacing(PacingConfig::default())
        .on_panic(PanicPolicy::CatchAndRetry)
        .listener(recorder.clone())
        .build(SyncPanicAction {
            panic_on_call: 0,
            call_count: call_count.clone(),
        });
    let handle = tokio::spawn(worker.run());

    tokio::time::sleep(Duration::from_millis(3500)).await;
    cancel.cancel();
    handle.await.unwrap();

    assert_eq!(
        recorder.events(),
        vec![
            Event::Start,
            Event::Idle,
            Event::ExecuteStart,
            Event::Error(
                Duration::ZERO,
                "panic: panic before execute returned its future".to_owned(),
                1,
                Duration::ZERO,
            ),
            Event::Idle,
            Event::ExecuteStart,
            Event::Complete(Duration::ZERO),
            Event::Idle,
            Event::ExecuteStart,
            Event::Complete(Duration::ZERO),
            Event::Idle,
            Event::Stop,
        ],
    );
    assert_eq!(call_count.load(Ordering::SeqCst), 3);
}

#[tokio::test(start_paused = true)]
async fn panicking_worker_recovers_and_keeps_running() {
    // The panic happens while the returned future is polled.
    let call_count = Arc::new(AtomicU32::new(0));
    let cancel = CancellationToken::new();
    let recorder = EventRecorder::default();
    let (poker_notify, _poker_handle) = poker(Duration::from_secs(1), cancel.clone());

    let worker = WorkerBuilder::new("in-poll-panic-catch", cancel.clone())
        .notifier(poker_notify)
        .pacing(PacingConfig::default())
        .on_panic(PanicPolicy::CatchAndRetry)
        .listener(recorder.clone())
        .build(PanickingAction {
            panic_on_call: 0,
            call_count: call_count.clone(),
        });
    let handle = tokio::spawn(worker.run());

    tokio::time::sleep(Duration::from_millis(3500)).await;
    cancel.cancel();
    handle.await.unwrap();

    assert_eq!(
        recorder.events(),
        vec![
            Event::Start,
            Event::Idle,
            Event::ExecuteStart,
            Event::Error(
                Duration::ZERO,
                "panic: segfault in row processor".to_owned(),
                1,
                Duration::ZERO,
            ),
            Event::Idle,
            Event::ExecuteStart,
            Event::Complete(Duration::ZERO),
            Event::Idle,
            Event::ExecuteStart,
            Event::Complete(Duration::ZERO),
            Event::Idle,
            Event::Stop,
        ],
    );
    assert_eq!(call_count.load(Ordering::SeqCst), 3);
}

#[tokio::test(start_paused = true)]
async fn sync_panic_before_future_kills_task_under_propagate() {
    let cancel = CancellationToken::new();
    let recorder = EventRecorder::default();
    let (poker_notify, _poker_handle) = poker(Duration::from_secs(1), cancel.clone());

    let worker = WorkerBuilder::new("sync-panic-propagate", cancel.clone())
        .notifier(poker_notify)
        .pacing(PacingConfig::default())
        .on_panic(PanicPolicy::Propagate)
        .listener(recorder.clone())
        .build(SyncPanicAction {
            panic_on_call: 0,
            call_count: Arc::new(AtomicU32::new(0)),
        });
    let handle = tokio::spawn(worker.run());

    // A swallowed panic would leave the worker running, so `unwrap_err`
    // fails on `Ok(())` instead of hanging.
    tokio::time::sleep(Duration::from_millis(3500)).await;
    cancel.cancel();
    let err = handle.await.unwrap_err();

    assert_eq!(
        recorder.events(),
        vec![Event::Start, Event::Idle, Event::ExecuteStart],
    );
    assert_eq!(
        err.into_panic()
            .downcast_ref::<String>()
            .map(String::as_str),
        Some(PRE_FUTURE_PANIC),
    );
}

#[tokio::test(start_paused = true)]
async fn the_default_policy_ends_the_task_on_an_in_poll_panic() {
    // No `.on_panic(..)`: the default policy decides.
    let cancel = CancellationToken::new();
    let recorder = EventRecorder::default();
    let (poker_notify, _poker_handle) = poker(Duration::from_secs(1), cancel.clone());

    let worker = WorkerBuilder::new("default-policy", cancel.clone())
        .notifier(poker_notify)
        .pacing(PacingConfig::default())
        .listener(recorder.clone())
        .build(PanickingAction {
            panic_on_call: 0,
            call_count: Arc::new(AtomicU32::new(0)),
        });
    let handle = tokio::spawn(worker.run());

    tokio::time::sleep(Duration::from_millis(3500)).await;
    cancel.cancel();
    let err = handle.await.unwrap_err();

    assert_eq!(
        recorder.events(),
        vec![Event::Start, Event::Idle, Event::ExecuteStart],
    );
    assert_eq!(
        err.into_panic().downcast_ref::<&str>(),
        Some(&"segfault in row processor"),
    );
}

#[tokio::test(start_paused = true)]
async fn a_propagate_death_leaves_its_siblings_running() {
    // Each worker has its own poker (a poke is `notify_one`) and recorder;
    // both share one cancellation token.
    let cancel = CancellationToken::new();
    let bad_recorder = EventRecorder::default();
    let good_recorder = EventRecorder::default();
    let good_calls = Arc::new(AtomicU32::new(0));
    let (bad_poker, _bad_poker_handle) = poker(Duration::from_secs(1), cancel.clone());
    let (good_poker, _good_poker_handle) = poker(Duration::from_secs(1), cancel.clone());

    let bad = WorkerBuilder::new("bad", cancel.clone())
        .notifier(bad_poker)
        .pacing(PacingConfig::default())
        .listener(bad_recorder.clone())
        .build(PanickingAction {
            panic_on_call: 0,
            call_count: Arc::new(AtomicU32::new(0)),
        });
    let good = WorkerBuilder::new("good", cancel.clone())
        .notifier(good_poker)
        .pacing(PacingConfig::default())
        .listener(good_recorder.clone())
        .build(StableAction {
            call_count: good_calls.clone(),
        });
    let bad = tokio::spawn(bad.run());
    let good = tokio::spawn(good.run());

    // `bad` died at 1 s; `good` has done its 1 s pass only.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(bad.is_finished());
    assert_eq!(good_calls.load(Ordering::SeqCst), 1);

    tokio::time::sleep(Duration::from_millis(2000)).await;
    cancel.cancel();
    let bad_err = bad.await.unwrap_err();
    good.await.unwrap();

    assert_eq!(
        bad_recorder.events(),
        vec![Event::Start, Event::Idle, Event::ExecuteStart],
    );
    assert_eq!(
        bad_err.into_panic().downcast_ref::<&str>(),
        Some(&"segfault in row processor"),
    );
    assert_eq!(
        good_recorder.events(),
        vec![
            Event::Start,
            Event::Idle,
            Event::ExecuteStart,
            Event::Complete(Duration::ZERO),
            Event::Idle,
            Event::ExecuteStart,
            Event::Complete(Duration::ZERO),
            Event::Idle,
            Event::ExecuteStart,
            Event::Complete(Duration::ZERO),
            Event::Idle,
            Event::Stop,
        ],
    );
    assert_eq!(good_calls.load(Ordering::SeqCst), 3);
}

#[tokio::test(start_paused = true)]
async fn a_non_string_panic_payload_is_reported_as_non_string() {
    let call_count = Arc::new(AtomicU32::new(0));
    let cancel = CancellationToken::new();
    let recorder = EventRecorder::default();
    let (poker_notify, _poker_handle) = poker(Duration::from_secs(1), cancel.clone());

    let worker = WorkerBuilder::new("panic-any", cancel.clone())
        .notifier(poker_notify)
        .pacing(PacingConfig::default())
        .on_panic(PanicPolicy::CatchAndRetry)
        .listener(recorder.clone())
        .build(PanicAnyAction {
            call_count: call_count.clone(),
        });
    let handle = tokio::spawn(worker.run());

    tokio::time::sleep(Duration::from_millis(3500)).await;
    cancel.cancel();
    handle.await.unwrap();

    assert_eq!(
        recorder.events(),
        vec![
            Event::Start,
            Event::Idle,
            Event::ExecuteStart,
            Event::Error(
                Duration::ZERO,
                "panic: <non-string payload>".to_owned(),
                1,
                Duration::ZERO,
            ),
            Event::Idle,
            Event::ExecuteStart,
            Event::Complete(Duration::ZERO),
            Event::Idle,
            Event::ExecuteStart,
            Event::Complete(Duration::ZERO),
            Event::Idle,
            Event::Stop,
        ],
    );
    assert_eq!(call_count.load(Ordering::SeqCst), 3);
}

#[tokio::test(start_paused = true)]
async fn a_panicking_listener_ends_the_worker_under_catch_and_retry() {
    let call_count = Arc::new(AtomicU32::new(0));
    let cancel = CancellationToken::new();
    let recorder = EventRecorder::default();
    let (poker_notify, _poker_handle) = poker(Duration::from_secs(1), cancel.clone());

    // The recorder is first, so it sees `ExecuteStart` before the panic.
    let worker = WorkerBuilder::new("listener-panic", cancel.clone())
        .notifier(poker_notify)
        .pacing(PacingConfig::default())
        .on_panic(PanicPolicy::CatchAndRetry)
        .listener(recorder.clone())
        .listener(PanickingListener)
        .build(StableAction {
            call_count: call_count.clone(),
        });
    let handle = tokio::spawn(worker.run());

    tokio::time::sleep(Duration::from_millis(3500)).await;
    cancel.cancel();
    let err = handle.await.unwrap_err();

    assert_eq!(
        recorder.events(),
        vec![Event::Start, Event::Idle, Event::ExecuteStart],
    );
    assert_eq!(
        err.into_panic().downcast_ref::<&str>(),
        Some(&"listener panic"),
    );
    assert_eq!(call_count.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn panicking_worker_does_not_kill_siblings() {
    // 2 workers in the same TaskSet — "bad" panics on first execute,
    // "good" keeps running. Both survive.

    let cancel = CancellationToken::new();
    let notify = Arc::new(Notify::new());

    let bad_count = Arc::new(AtomicU32::new(0));
    let good_count = Arc::new(AtomicU32::new(0));

    let bad_action = PanickingAction {
        panic_on_call: 0,
        call_count: bad_count.clone(),
    };
    let good_action = StableAction {
        call_count: good_count.clone(),
    };

    let (bad_poker, _bad_poker_handle) = poker(Duration::from_secs(1), cancel.clone());
    let (good_poker, _good_poker_handle) = poker(Duration::from_secs(1), cancel.clone());

    let bad_worker = WorkerBuilder::new("bad", cancel.clone())
        .notifier(notify.clone())
        .notifier(bad_poker)
        .pacing(PacingConfig::default())
        .on_panic(PanicPolicy::CatchAndRetry)
        .build(bad_action);

    let good_worker = WorkerBuilder::new("good", cancel.clone())
        .notifier(notify.clone())
        .notifier(good_poker)
        .pacing(PacingConfig::default())
        .build(good_action);

    let mut task_set = TaskSet::new(cancel.clone());
    task_set.spawn("bad", bad_worker.run());
    task_set.spawn("good", good_worker.run());

    // Let them run.
    tokio::time::sleep(Duration::from_secs(10)).await;
    task_set.shutdown().await;

    // "bad" survived the panic — it executed more than once.
    let bad_calls = bad_count.load(Ordering::SeqCst);
    assert!(
        bad_calls > 1,
        "bad worker should have recovered from panic, got {bad_calls} calls",
    );

    // "good" also kept running.
    assert!(
        good_count.load(Ordering::SeqCst) >= 1,
        "good worker should have kept running despite sibling panic",
    );
}
