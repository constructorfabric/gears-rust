//! One tenant's consumer, kept started: started again when its start fails,
//! when it does not join its group in time, or when it cannot re-join it.

use std::convert::Infallible;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use toolkit_taskward::{Directive, TaskSet, WorkerAction, WorkerBuilder};
use uuid::Uuid;

use super::attempts::StartAttempts;
use super::watch::REJOIN_RESTART_AT;
use super::{TenantWatch, WorkerReadiness, WorkerWiringError};

/// How long a started consumer may take to join its group before it is
/// stopped and started again. A timer, not an event: no event says that a
/// consumer will never join. Its slot ends without one when its first JOIN is
/// refused, or when the attempts for its first JOIN are spent; a first JOIN
/// that fails in transport is tried again, and that may outlast the 20 s
/// (`first_join`,
/// `gears/system/event-broker/event-broker-sdk/src/consumer/dispatcher.rs`).
/// A join ends the wait early: the tenant's join notifier wakes the
/// supervisor.
///
/// Bound: a consumer that has not joined 20 s after its start is stopped
/// then. The stop waits for the broker request each of its slots has in
/// flight, a JOIN, a SEEK or a LEAVE
/// (`gears/system/event-broker/event-broker-sdk/src/consumer/runtime.rs:478-486`):
/// milliseconds while the broker answers, and up to the broker client's 35 s
/// request timeout per request while it accepts connections and never
/// answers (`gears/system/event-broker/event-broker-sdk/src/rest/client.rs:54-56`,
/// `:132`). The next start follows the end of the stop after the backoff
/// (1 s, doubling up to 30 s), so it comes at most 20 s, plus the stop, plus
/// 30 s after the last start.
const JOIN_BOUND: Duration = Duration::from_secs(20);

/// How long a supervisor's pass may go on once the worker is stopped before
/// it is dropped. A pass that starts a consumer drops the start at once; only
/// a pass that stops a consumer to restart it (one that did not join in time,
/// or one that cannot re-join its group) runs on, and its stop ends within
/// milliseconds while the broker answers. Against a broker that never answers
/// the stop is dropped at this bound, and that consumer's slots end only when
/// their requests time out. Every supervisor is stopped at the same moment, so
/// their graces overlap: stopping them all takes at most this long.
const SUPERVISOR_STOP_GRACE: Duration = Duration::from_secs(10);

/// Starts and stops one tenant's consumer for its supervisor.
#[async_trait]
pub trait TenantConsumerStart: Send + Sync + 'static {
    /// The started consumer, which [`TenantConsumerStart::stop`] stops.
    type Running: Send;

    /// Starts the consumer, with `watch` registered as one of its listeners.
    /// The first call uses the group the wiring start found; each later call
    /// checks the tenant's group again first.
    ///
    /// # Errors
    ///
    /// [`WorkerWiringError`] naming the step that failed.
    async fn start(&self, watch: Arc<TenantWatch>) -> Result<Self::Running, WorkerWiringError>;

    /// Stops `running` and waits until it stopped.
    async fn stop(&self, running: Self::Running);
}

/// Starts one tenant's consumer and keeps it started, as a taskward worker
/// whose every pass takes one step: a start that fails is tried again after
/// the backoff, a consumer that does not join its group within
/// [`JOIN_BOUND`] is stopped and started again, and so is a consumer that
/// joined and then cannot re-join its group: its [`TenantWatch`] counted
/// [`REJOIN_RESTART_AT`] re-join attempts in a row.
///
/// A pass with no consumer starts one, with a new watch, once the backoff ran
/// out, cut short by the worker's cancel, and sleeps until the join deadline;
/// a pass whose consumer did not join by the deadline stops it, forgets any
/// join it recorded meanwhile, and sleeps the backoff. A pass with a consumer
/// that joined reads its watch: below [`REJOIN_RESTART_AT`] it goes idle; at
/// or past it, the pass stops the consumer, forgets its join and sleeps the
/// backoff, as for a consumer that did not join. A pass woken early, by a
/// join, by the watch or by a stale wakeup, reads again what its step
/// depends on (the clock, the join or the watch) and sleeps what is left of
/// the wait, or goes idle again. The consumer it holds sits in a slot its
/// [`HeldConsumer`] shares, which stops it once the worker ended.
pub struct ConsumerSupervisor<S: TenantConsumerStart> {
    starter: Arc<S>,
    /// The started consumer, if any. The lock is never held across an
    /// await.
    held: Arc<Mutex<Option<S::Running>>>,
    readiness: Arc<WorkerReadiness>,
    tenant: Uuid,
    phase: Phase,
    /// Consecutive failed or restarted starts, for the backoff.
    failures: u32,
    /// The worker notifier every watch of this supervisor wakes.
    rejoin_wake: Arc<Notify>,
    /// The watch of the held consumer, if any.
    watch: Option<Arc<TenantWatch>>,
}

/// Where a supervisor's consumer is between two passes.
#[derive(Debug, Clone, Copy)]
enum Phase {
    /// No consumer is held: the first pass at or after `at` starts one.
    Due { at: Instant },
    /// The held consumer has until `deadline` to join.
    Waiting { deadline: Instant },
    /// The held consumer joined.
    Joined,
}

impl<S: TenantConsumerStart> std::fmt::Debug for ConsumerSupervisor<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConsumerSupervisor")
            .field("tenant", &self.tenant)
            .field("phase", &self.phase)
            .field("failures", &self.failures)
            .finish_non_exhaustive()
    }
}

impl<S: TenantConsumerStart> ConsumerSupervisor<S> {
    /// The supervisor of `tenant`'s consumer, started with `starter`, whose
    /// joins `readiness` records.
    #[must_use]
    pub fn new(starter: Arc<S>, readiness: Arc<WorkerReadiness>, tenant: Uuid) -> Self {
        Self {
            starter,
            held: Arc::new(Mutex::new(None)),
            readiness,
            tenant,
            phase: Phase::Due { at: Instant::now() },
            failures: 0,
            rejoin_wake: Arc::new(Notify::new()),
            watch: None,
        }
    }

    /// Spawns the supervisor into `tasks` as a worker that runs until
    /// `cancel`, its first pass at once, woken early by each join of its
    /// tenant and by its consumer's watch. Returns the slot of the consumer
    /// it holds, for the caller to stop once `tasks` shut down.
    pub fn spawn(self, tasks: &mut TaskSet, cancel: CancellationToken) -> HeldConsumer<S> {
        let held = HeldConsumer {
            starter: Arc::clone(&self.starter),
            held: Arc::clone(&self.held),
        };
        let name = format!("reports-worker-consumer-{}", self.tenant);
        let first_pass = Arc::new(Notify::new());
        let joins = self.readiness.join_notifier(self.tenant);
        let rejoins = Arc::clone(&self.rejoin_wake);
        let worker = WorkerBuilder::new(name.clone(), cancel)
            .notifier(Arc::clone(&first_pass))
            .notifier(joins)
            .notifier(rejoins)
            .stop_grace(SUPERVISOR_STOP_GRACE)
            .build(self);
        tasks.spawn(name, worker.run());
        first_pass.notify_one();
        held
    }

    /// Starts the consumer with a new watch once `at` passed, unless `cancel`
    /// fires first, which drops the start. A started consumer is held with
    /// its watch and has [`JOIN_BOUND`] to join; a failed start is logged and
    /// tried again after the backoff.
    async fn start(&mut self, at: Instant, cancel: &CancellationToken) -> Directive {
        // Woken before `at`: the rest of the backoff, which is not zero, so
        // the clock moves before the next pass.
        let left = at.saturating_duration_since(Instant::now());
        if !left.is_zero() {
            return Directive::sleep(left);
        }
        let watch = Arc::new(TenantWatch::new(Arc::clone(&self.rejoin_wake)));
        let started = tokio::select! {
            biased;
            () = cancel.cancelled() => return Directive::idle(),
            started = self.starter.start(Arc::clone(&watch)) => started,
        };
        match started {
            Ok(running) => {
                *self.slot() = Some(running);
                self.watch = Some(watch);
                self.phase = Phase::Waiting {
                    deadline: Instant::now() + JOIN_BOUND,
                };
                Directive::sleep(JOIN_BOUND)
            }
            Err(error) => {
                self.failures = self.failures.saturating_add(1);
                let retry_in = StartAttempts::backoff(self.failures);
                tracing::warn!(
                    replica = %self.readiness.replica(),
                    tenant = %self.tenant,
                    attempt = self.failures,
                    retry_in_ms = u64::try_from(retry_in.as_millis()).unwrap_or(u64::MAX),
                    error = %error,
                    "worker consumer did not start; trying again"
                );
                self.phase = Phase::Due {
                    at: Instant::now() + retry_in,
                };
                Directive::sleep(retry_in)
            }
        }
    }

    /// Reads whether the held consumer joined: once it did, the supervisor
    /// keeps it, as [`Self::joined`] decides; before `deadline`, it sleeps
    /// until then or the next join; at the deadline, it stops the consumer
    /// and starts another after the backoff.
    async fn wait(&mut self, deadline: Instant) -> Directive {
        if self.readiness.has_joined(self.tenant) {
            self.phase = Phase::Joined;
            self.failures = 0;
            // Reads the watch now rather than on the next pass: a re-join wakeup
            // stored meanwhile would still wake that pass, so this only saves one.
            return self.joined().await;
        }
        // A sleep only while time is left: each such pass ends later than it
        // began, so the passes never spin on the same instant.
        let left = deadline.saturating_duration_since(Instant::now());
        if !left.is_zero() {
            return Directive::sleep(left);
        }
        tracing::warn!(
            replica = %self.readiness.replica(),
            tenant = %self.tenant,
            bound_ms = u64::try_from(JOIN_BOUND.as_millis()).unwrap_or(u64::MAX),
            "worker consumer did not join its group in time; restarting it"
        );
        self.restart().await
    }

    /// Reads the joined consumer's watch: below [`REJOIN_RESTART_AT`] re-join
    /// attempts in a row the supervisor keeps the consumer and waits for the
    /// next wakeup; at or past it, it stops the consumer and starts another
    /// after the backoff.
    async fn joined(&mut self) -> Directive {
        let attempts = self.watch.as_ref().map_or(0, |watch| watch.rejoins());
        if attempts < REJOIN_RESTART_AT {
            return Directive::idle();
        }
        tracing::warn!(
            replica = %self.readiness.replica(),
            tenant = %self.tenant,
            attempts,
            "worker consumer cannot re-join its group; restarting it"
        );
        self.restart().await
    }

    /// Stops the held consumer, forgets its join and sleeps the backoff
    /// before the next start.
    async fn restart(&mut self) -> Directive {
        let running = self.slot().take();
        self.watch = None;
        if let Some(running) = running {
            self.starter.stop(running).await;
        }
        // After the stop, not before: a JOIN in flight when the stop began
        // still records its join while the stop waits for it.
        self.readiness.forget(self.tenant);
        self.failures = self.failures.saturating_add(1);
        let retry_in = StartAttempts::backoff(self.failures);
        self.phase = Phase::Due {
            at: Instant::now() + retry_in,
        };
        Directive::sleep(retry_in)
    }

    /// The held consumer's slot. A panic while it was locked poisons it; the
    /// slot stays usable.
    fn slot(&self) -> MutexGuard<'_, Option<S::Running>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<S: TenantConsumerStart> WorkerAction for ConsumerSupervisor<S> {
    type Payload = ();
    type Error = Infallible;

    /// Never an `Err`: the worker would then wait for a wakeup, and the
    /// supervisor times its own retries.
    async fn execute(&mut self, cancel: &CancellationToken) -> Result<Directive, Infallible> {
        Ok(match self.phase {
            Phase::Due { at } => self.start(at, cancel).await,
            Phase::Waiting { deadline } => self.wait(deadline).await,
            Phase::Joined => self.joined().await,
        })
    }
}

/// The slot of the consumer a [`ConsumerSupervisor`] holds, shared with its
/// worker: stops that consumer once the worker ended.
pub struct HeldConsumer<S: TenantConsumerStart> {
    starter: Arc<S>,
    held: Arc<Mutex<Option<S::Running>>>,
}

impl<S: TenantConsumerStart> std::fmt::Debug for HeldConsumer<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldConsumer").finish_non_exhaustive()
    }
}

impl<S: TenantConsumerStart> HeldConsumer<S> {
    /// Takes the held consumer out of the slot, if there is one, and waits
    /// until it stopped. Called after the supervisor's worker ended, so no
    /// pass puts another consumer in.
    pub async fn stop(self) {
        let running = self
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(running) = running {
            self.starter.stop(running).await;
        }
    }
}

#[cfg(test)]
#[path = "supervisor_tests.rs"]
mod supervisor_tests;
