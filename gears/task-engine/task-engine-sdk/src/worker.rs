//! The worker runtime: the loop every worker needs.
//!
//! A [`Worker`] claims tasks from its queues, starts each one, runs the
//! [`TaskHandler`] for it, and reports how it ended. While handlers run,
//! one heartbeat keeps the session and all its leases alive.
//!
//! The runtime speaks [`TaskEngineApi`], so the same worker runs inside
//! the process of the engine and in a process of its own. There it signs in:
//! [`Worker::signed_in`] takes a [`WorkerIdentity`] that keeps the token of
//! the worker fresh.
//!
//! What a handler must know:
//!
//! - Execution is at-least-once. A task can run again after a crash or a
//!   lost lease; a handler makes its effects safe to repeat.
//! - [`Run::lost`] fires when the lease is gone. The handler stops at
//!   once: the task belongs to someone else now, and its writes are
//!   refused. It fires when the engine says so in any answer, and when
//!   the session was not renewed for the time of its lease. The runtime
//!   then stops the handler and, if the engine did not say that the lease
//!   is over, gives the task back.
//! - [`Run::cancel_requested`] fires when someone asked to cancel the
//!   task. The handler stops when it is safe and returns a result with
//!   the code `cancelled`.
//! - A handler that panics fails its attempt: the runtime reports a
//!   retryable failure with the code `HANDLER_DROPPED`, so the task runs
//!   again while its retry rule allows it. The same failure is reported
//!   when the engine refuses what the handler returned.
//!
//! How an attempt ends is told to the engine until the engine has it. The
//! runtime keeps the lease, and its place among the tasks the worker runs,
//! until then: a task the engine still counts as running is never dropped
//! in silence.
//!
//! The heartbeat is sent as often as the engine asks for (a third of the
//! lease of the session), or more often when the config says so. It runs
//! in the future of [`Worker::run`]: dropping that future stops it.
//!
//! A claim that fails is tried again, after a wait that grows from one
//! second to thirty. Only a worker id the engine does not take can never
//! pass: [`Worker::run`] then ends with that error, so the gear that
//! hosts the worker sees that it does no work.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Notify;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use toolkit_security::SecurityContext;
use uuid::Uuid;

mod identity;

pub use identity::WorkerIdentity;

use self::identity::Caller;
use crate::api::TaskEngineApi;
use crate::enums::Fault;
use crate::error::{Reason, TaskEngineError};
use crate::lease::{Claim, ClaimRequest, Claimed, DomainId, Lease, LeaseReturned};
use crate::models::{
    HeartbeatOutcome, LeaseStatus, NewEntry, Progress, ReleaseRequest, Task, TaskEntry, TaskError,
    TaskResult,
};
use crate::wait::{WaitConditionInfo, WaitGroup};
use toolkit_canonical_errors::InvalidArgument;

/// How a handler leaves a task.
#[derive(Debug)]
// One value per attempt, moved once: a `Box` would only make handlers write it.
#[allow(clippy::large_enum_variant)]
pub enum Outcome {
    /// The task ended with this result.
    Done(TaskResult),
    /// The handler cannot do the task now; the engine offers it again.
    Release(ReleaseRequest),
    /// The task waits for its conditions and is claimed again later.
    Wait(WaitGroup),
}

/// One attempt of a task, as the handler sees it.
pub struct Run {
    /// The task.
    pub task: Task,
    /// The conditions the task waited for, when it resumes after a wait.
    pub resolved_waits: Vec<WaitConditionInfo>,
    lease: Lease,
    caller: Caller,
    signals: Signals,
    stopping: CancellationToken,
}

impl std::fmt::Debug for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Run")
            .field("task_id", &self.task.id)
            .field("attempt", &self.lease.attempt)
            .finish_non_exhaustive()
    }
}

impl Run {
    /// The lease of the task.
    #[must_use]
    pub fn lease(&self) -> &Lease {
        &self.lease
    }

    /// The context the worker acts with now. Ask for it before each use: a
    /// worker in a process of its own changes its token while the task runs.
    ///
    /// # Errors
    ///
    /// The worker cannot sign in now.
    pub async fn ctx(&self) -> Result<SecurityContext, TaskEngineError> {
        self.caller.context().await
    }

    /// Fires when the lease is gone: stop the work at once.
    #[must_use]
    pub fn lost(&self) -> &CancellationToken {
        &self.lease.lost
    }

    /// Fires when a cancel of the task waits for the handler.
    #[must_use]
    pub fn cancel_requested(&self) -> &CancellationToken {
        &self.signals.cancel
    }

    /// Fires when a pause of the task waits for the handler: return
    /// [`Outcome::Release`] when it is safe.
    #[must_use]
    pub fn pause_requested(&self) -> &CancellationToken {
        &self.signals.pause
    }

    /// Fires when the worker shuts down: finish soon or release the task.
    #[must_use]
    pub fn stopping(&self) -> &CancellationToken {
        &self.stopping
    }

    /// Reports how far the task is.
    ///
    /// # Errors
    ///
    /// What the engine answers; `LEASE_LOST` when the lease is gone.
    /// [`Run::lost`] has fired by then.
    pub async fn progress(&self, progress: Progress) -> Result<(), TaskEngineError> {
        let api = self.caller.api();
        let progress = &progress;
        let answer = self
            .caller
            .call(|ctx| async move {
                api.report_progress(&ctx, &self.lease, progress.clone())
                    .await
            })
            .await;
        self.heard(answer)
    }

    /// Attaches an entry to the task.
    ///
    /// # Errors
    ///
    /// What the engine answers; `LEASE_LOST` when the lease is gone.
    /// [`Run::lost`] has fired by then.
    pub async fn entry(&self, entry: NewEntry) -> Result<TaskEntry, TaskEngineError> {
        let api = self.caller.api();
        let entry = &entry;
        let answer = self
            .caller
            .call(|ctx| async move { api.create_entry(&ctx, &self.lease, entry.clone()).await })
            .await;
        self.heard(answer)
    }

    /// Passes an answer of the engine on. When it says that the lease is
    /// over, [`Run::lost`] fires at once: the handler need not look at the
    /// error, and does not work on until the next heartbeat says the same.
    fn heard<T>(&self, answer: Result<T, TaskEngineError>) -> Result<T, TaskEngineError> {
        if let Err(error) = &answer
            && ends_lease(error)
        {
            self.signals.over(&self.lease);
        }
        answer
    }
}

/// Whether the engine says with this error that the lease is over.
fn ends_lease(error: &TaskEngineError) -> bool {
    Reason::of(error).is_some_and(Reason::ends_lease)
}

/// The code that does the work of a task.
#[async_trait]
pub trait TaskHandler: Send + Sync + 'static {
    /// Runs one attempt.
    ///
    /// An `Err` fails the attempt: the engine tries again when the error
    /// is retryable and the retry rule of the task allows it.
    async fn run(&self, run: &Run) -> Result<Outcome, TaskError>;
}

pub use crate::models::{CLAIM_RETRY_AFTER_MAX, HEARTBEAT_BATCH};

/// How a worker behaves.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// The queues to take tasks from.
    pub queues: Vec<String>,
    /// The name the worker gives itself; it shows in the task.
    pub worker_id: String,
    /// How many tasks the worker runs at once; at least one. A worker
    /// with `0` runs one.
    pub concurrency: u32,
    /// How long one claim waits for a task.
    pub claim_wait: Duration,
    /// The longest time between heartbeats. The engine says with every
    /// claim and heartbeat how often it wants one (a third of the lease
    /// of the session), and the worker never beats less often than that.
    /// A shorter time here makes it beat more often, so a handler hears of
    /// a cancel or a pause sooner. Values outside
    /// [`HEARTBEAT_INTERVAL_MIN`] and [`HEARTBEAT_INTERVAL_MAX`] are
    /// brought inside.
    pub heartbeat_interval: Duration,
    /// Most leases one heartbeat carries; a worker that holds more sends
    /// several heartbeats each time. The default is [`HEARTBEAT_BATCH`],
    /// which every engine takes; raise it only when `heartbeat_batch_max`
    /// of the engine was raised too, because the engine refuses a longer
    /// heartbeat and the worker would lose its session.
    pub heartbeat_batch: usize,
    /// How long handlers get to finish when the worker shuts down. After
    /// it, their tasks are released.
    pub drain_timeout: Duration,
}

impl WorkerConfig {
    /// A worker for these queues, with the defaults of everything else.
    #[must_use]
    pub fn new(queues: Vec<String>, worker_id: impl Into<String>) -> Self {
        Self {
            queues,
            worker_id: worker_id.into(),
            concurrency: 4,
            claim_wait: Duration::from_secs(20),
            heartbeat_interval: Duration::from_secs(10),
            heartbeat_batch: HEARTBEAT_BATCH,
            drain_timeout: Duration::from_secs(30),
        }
    }

    /// The config a worker can run with. A value it cannot run with is
    /// put right and logged: a worker that claims nothing, or one whose
    /// heartbeat loop spins, is worse than one that runs with the nearest
    /// value that works.
    fn usable(mut self) -> Self {
        if self.concurrency == 0 {
            tracing::warn!("`concurrency` of the worker is 0; it runs one task at a time");
            self.concurrency = 1;
        }
        let asked = self.heartbeat_interval;
        self.heartbeat_interval = asked.clamp(HEARTBEAT_INTERVAL_MIN, HEARTBEAT_INTERVAL_MAX);
        if self.heartbeat_interval != asked {
            tracing::warn!(
                ?asked,
                used = ?self.heartbeat_interval,
                "`heartbeat_interval` of the worker is out of its limits",
            );
        }
        self
    }
}

/// The shortest time between two heartbeats of a worker.
pub const HEARTBEAT_INTERVAL_MIN: Duration = Duration::from_millis(10);

/// The longest time between two heartbeats of a worker; also the longest
/// the worker takes from an engine.
pub const HEARTBEAT_INTERVAL_MAX: Duration = Duration::from_hours(24);

/// The lease of a session, counted in the heartbeat intervals the engine
/// asks for: the engine asks for a heartbeat every third of the lease.
///
/// The engine rounds the interval down to whole seconds, so three of them
/// are never longer than the lease but for a lease under three seconds,
/// where they are longer by at most two seconds.
const BEATS_IN_A_LEASE: u32 = 3;

/// The shortest time one heartbeat gets for its answer. Usually it gets the
/// time between two heartbeats: one that hangs must not hide the next ones.
const HEARTBEAT_TIME_MIN: Duration = Duration::from_secs(1);

/// The wait after the first claim that failed. It doubles with every
/// further failure in a row, up to [`CLAIM_BACKOFF_MAX`].
const CLAIM_BACKOFF: Duration = Duration::from_secs(1);
/// The longest wait of the worker's own after a claim that failed.
const CLAIM_BACKOFF_MAX: Duration = Duration::from_secs(30);
/// The shortest time one turn of the claim loop takes when it brought no
/// task and the engine did not say when to come back. A claim that waits
/// at the engine takes that long by itself; this is for an answer that
/// comes at once.
const EMPTY_CLAIM_PACE: Duration = Duration::from_secs(1);

/// How often a start is tried, and the wait after the first failure; the
/// wait doubles each time.
const START_ATTEMPTS: u32 = 3;
const START_BACKOFF: Duration = Duration::from_millis(200);

/// The wait after a final call that failed for a reason that may pass; it
/// doubles each time up to the longest wait.
const REPORT_BACKOFF: Duration = Duration::from_millis(200);
const REPORT_BACKOFF_MAX: Duration = Duration::from_secs(5);

/// How often a wait is offered to the engine before the attempt is failed
/// instead. A wait can be refused for a long time (the tenant has no room
/// for one more waiting task), and the worker must not keep the task
/// running for all of it.
const WAIT_ATTEMPTS: u32 = 5;

/// The `domain` of the task errors the runtime reports itself.
pub const WORKER_ERROR_DOMAIN: &str = "task-engine-sdk";

/// The signals of one attempt, besides `lost` of its lease.
#[derive(Clone)]
struct Signals {
    cancel: CancellationToken,
    pause: CancellationToken,
    /// Fires when the engine does not count the lease any more: it said
    /// so, or it gave the task out again. `lost` fires then too.
    ///
    /// `lost` alone fires when the worker gives a lease up on its own (its
    /// session was not renewed in time). Then the engine may still count
    /// the task as running, and the worker owes it the task back.
    gone: CancellationToken,
}

impl Signals {
    fn new() -> Self {
        Self {
            cancel: CancellationToken::new(),
            pause: CancellationToken::new(),
            gone: CancellationToken::new(),
        }
    }

    /// The engine does not count this lease any more: the handler stops,
    /// and nothing is sent for the task.
    fn over(&self, lease: &Lease) {
        // `gone` first: who wakes on `lost` reads `gone` to tell the two
        // ways to lose a lease apart.
        self.gone.cancel();
        lease.lost.cancel();
    }
}

/// Fires `lost` of the held leases of one session, and of no other: what
/// ends one session says nothing about the tasks of the next. Returns how
/// many handlers were told.
fn lose_those_of(held: &HashMap<Uuid, Held>, session_id: Uuid) -> usize {
    let mut stopped = 0;
    for task in held
        .values()
        .filter(|task| task.lease.session_id == session_id)
    {
        if !task.lease.lost.is_cancelled() {
            stopped += 1;
            task.lease.lost.cancel();
        }
    }
    stopped
}

/// What the heartbeat knows about a task the worker holds.
struct Held {
    lease: Lease,
    signals: Signals,
}

/// A claimed task with the signals of its attempt.
struct Taken {
    claim: Claim,
    signals: Signals,
}

/// A second handle on a lease. Both handles share the `lost` signal.
fn handle_of(lease: &Lease) -> Lease {
    Lease {
        task_id: lease.task_id,
        domain: lease.domain.clone(),
        session_id: lease.session_id,
        lease_token: lease.lease_token,
        lease_epoch: lease.lease_epoch,
        attempt: lease.attempt,
        deadline: lease.deadline,
        lost: lease.lost.clone(),
    }
}

/// The session of the worker, and what the engine said about keeping it.
#[derive(Clone)]
struct Session {
    id: Uuid,
    domain: DomainId,
    /// The time between heartbeats the engine asked for; `None` when it
    /// did not say.
    beat_every: Option<Duration>,
    /// Until when the engine keeps the session for sure, on the clock of
    /// this process. `None` after the worker gave the leases of the
    /// session up, until the engine renews the session again.
    alive_until: Option<Instant>,
}

/// What told the worker that the engine renewed its session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Renewed {
    /// The answer of a heartbeat. The time that goes with it is the time
    /// the heartbeat was sent: the engine renewed the session after it.
    ByBeat,
    /// The answer of a claim. The time that goes with it is the time the
    /// answer came: the engine renewed the session before it, and a claim
    /// can wait long for work, so the time it was sent says nothing.
    ByClaim,
}

impl Session {
    /// The engine renewed the session and asked for a heartbeat every
    /// `asked`. `own` is the interval of the config, for an engine that
    /// does not say. What `at` is depends on `by`.
    fn renew(&mut self, asked: Option<Duration>, at: Instant, own: Duration, by: Renewed) {
        // An interval no engine can mean (none at all, or one that does
        // not fit the clock) is cut to what a worker can run with.
        let asked = asked.map(|asked| asked.clamp(HEARTBEAT_INTERVAL_MIN, HEARTBEAT_INTERVAL_MAX));
        let lease_of =
            |every: Option<Duration>| every.unwrap_or(own).saturating_mul(BEATS_IN_A_LEASE);
        let before = lease_of(self.beat_every);
        // The lease of a session never grows: an answer that names a
        // longer one was made before the one the worker knows.
        self.beat_every = match (self.beat_every, asked) {
            (Some(known), Some(asked)) => Some(known.min(asked)),
            (known, asked) => asked.or(known),
        };
        let lease = lease_of(self.beat_every);
        let until = at + lease;
        self.alive_until = Some(match (self.alive_until, by) {
            // The answer of a claim came after the renewal it tells of, by
            // a time the worker does not know. So it never moves an end the
            // worker knows to later (the next heartbeat does that), and the
            // end the worker counts is never later than the one of the
            // engine. A shorter lease can move it to sooner.
            (Some(known), Renewed::ByClaim) => known.min(until),
            // The same lease renewed twice: the later end counts. The
            // answers of two calls can come in any order.
            (Some(known), Renewed::ByBeat) if lease >= before => known.max(until),
            // A shorter lease starts anew at the engine. And a session
            // with no end the worker knows (a new one, or one it gave up)
            // takes what it is told.
            _ => until,
        });
    }
}

/// The state the loops of a worker share.
struct Shared {
    caller: Caller,
    config: WorkerConfig,
    handler: Arc<dyn TaskHandler>,
    /// The tasks the worker holds, by task. The engine gives a task one
    /// lease at a time, so one entry per task is enough.
    held: Mutex<HashMap<Uuid, Held>>,
    session: Mutex<Option<Session>>,
    slot_free: Notify,
    /// Wakes the heartbeat when a claim opened a session or changed how
    /// often the engine wants a heartbeat.
    pace_changed: Notify,
    stopping: CancellationToken,
}

impl Shared {
    fn held_count(&self) -> usize {
        self.held
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Takes the tasks of a claim into the tasks the worker holds.
    fn hold(&self, claims: Vec<Claim>) -> Vec<Taken> {
        let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        let mut taken = Vec::with_capacity(claims.len());
        for claim in claims {
            let task_id = claim.task.id;
            let signals = Signals::new();
            let entry = Held {
                lease: handle_of(&claim.lease),
                signals: signals.clone(),
            };
            if let Some(older) = held.insert(task_id, entry) {
                // The engine gave the task out again, so the lease of the
                // attempt that was here is over. Its handler may still run
                // (the session ended and the task came back, or the end of
                // the attempt is just being reported). Nothing else would
                // tell it: its lease is not in the heartbeat any more.
                tracing::info!(%task_id, "a task was claimed again while an older attempt of it was still here; the older attempt is stopped");
                older.signals.over(&older.lease);
            }
            taken.push(Taken { claim, signals });
        }
        taken
    }

    /// An attempt is over: frees its place. The entry of the task is taken
    /// out only when it is the entry of this attempt; a newer attempt of
    /// the same task keeps its own.
    fn forget(&self, task_id: Uuid, lease_token: Uuid) {
        {
            let mut held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
            if held
                .get(&task_id)
                .is_some_and(|task| task.lease.lease_token == lease_token)
            {
                held.remove(&task_id);
            }
        }
        self.slot_free.notify_one();
    }

    fn session(&self) -> Option<Session> {
        self.session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The time between two heartbeats: what the config says, and not
    /// longer than the engine asked for.
    fn pace(&self, session: &Session) -> Duration {
        let own = self.config.heartbeat_interval;
        session.beat_every.map_or(own, |asked| asked.min(own))
    }

    /// A claim took tasks: the engine opened this session for them, or
    /// renewed it, at `at` at the latest.
    fn claimed_in(&self, id: Uuid, domain: &DomainId, asked: Option<Duration>, at: Instant) {
        let left = {
            let mut session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
            let before = session.take();
            let (known, left) = match before {
                Some(known) if known.id == id => (Some(known), None),
                other => (None, other),
            };
            let mut renewed = known.unwrap_or_else(|| Session {
                id,
                domain: domain.clone(),
                beat_every: None,
                alive_until: None,
            });
            renewed.renew(asked, at, self.config.heartbeat_interval, Renewed::ByClaim);
            *session = Some(renewed);
            left
        };
        if let Some(left) = left {
            // The engine opens a new session only when the one the worker
            // named is over, and with it every lease it kept.
            let stopped = self.give_up(left.id);
            tracing::warn!(session_id = %left.id, stopped, "the engine opened a new session: the old one is over, its handlers are stopped");
        }
        self.pace_changed.notify_one();
    }

    /// A heartbeat of the session got through; it was sent at `at`.
    fn beaten(&self, id: Uuid, asked: Option<Duration>, at: Instant) {
        let mut session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        // An answer about a session the worker left says nothing about
        // the session it has now.
        if let Some(known) = session.as_mut().filter(|known| known.id == id) {
            known.renew(asked, at, self.config.heartbeat_interval, Renewed::ByBeat);
        }
    }

    /// Whether this is the session the worker has now.
    fn has_session(&self, id: Uuid) -> bool {
        self.session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|known| known.id == id)
    }

    /// Until when the session is alive for sure, if that is known.
    fn alive_until(&self, id: Uuid) -> Option<Instant> {
        self.session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .filter(|known| known.id == id)
            .and_then(|known| known.alive_until)
    }

    /// The time of the session ran out with no renewal: the engine may
    /// have given its tasks to other workers, so this one must not go on
    /// with them. Does nothing when the session was renewed meanwhile.
    fn out_of_time(&self, id: Uuid) {
        {
            let mut session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(known) = session.as_mut().filter(|known| known.id == id) else {
                return;
            };
            if known.alive_until.is_none_or(|until| until > Instant::now()) {
                return;
            }
            known.alive_until = None;
        }
        let stopped = self.give_up(id);
        if stopped > 0 {
            tracing::warn!(session_id = %id, stopped, "the session was not renewed in the time of its lease; its handlers are stopped and their tasks are given back");
        }
    }

    /// The engine does not know the session any more: it expired there.
    /// The worker drops it, so the next claim opens a new one.
    fn session_gone(&self, id: Uuid) {
        {
            let mut session = self.session.lock().unwrap_or_else(PoisonError::into_inner);
            if session.as_ref().is_some_and(|known| known.id == id) {
                *session = None;
            }
        }
        let stopped = self.give_up(id);
        tracing::warn!(session_id = %id, stopped, "the engine does not know the session of the worker any more; its handlers are stopped");
    }

    /// Takes the leases of a session for lost, without a word of the
    /// engine about them: the handlers stop. Each attempt then gives its
    /// task back, because the engine may still count it as running.
    /// Returns how many handlers were told.
    fn give_up(&self, session_id: Uuid) -> usize {
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        lose_those_of(&held, session_id)
    }

    /// Tells the handlers what a heartbeat said about their leases.
    ///
    /// `sent` are the leases the heartbeat carried. An answer counts only
    /// for the lease it was asked about: while the heartbeat was on its
    /// way, the task can have been given back and claimed again, and the
    /// answer about the old lease says nothing about the new one.
    fn pass_on(&self, outcome: &HeartbeatOutcome, sent: &[Lease]) {
        let held = self.held.lock().unwrap_or_else(PoisonError::into_inner);
        for lease in &outcome.leases {
            let Some(task) = held.get(&lease.task_id) else {
                continue;
            };
            let asked = sent
                .iter()
                .find(|sent| sent.task_id == lease.task_id)
                .map(|sent| sent.lease_token);
            if asked != Some(task.lease.lease_token) {
                continue;
            }
            match lease.status {
                LeaseStatus::Lost => task.signals.over(&task.lease),
                LeaseStatus::Active {
                    pause_requested,
                    cancel_requested,
                } => {
                    if cancel_requested {
                        task.signals.cancel.cancel();
                    }
                    if pause_requested {
                        task.signals.pause.cancel();
                    }
                }
            }
        }
    }

    /// How long one heartbeat may take: the time to the next one. A call
    /// that hangs must not keep the worker from asking again while the
    /// session still lives.
    fn heartbeat_time(&self, session: &Session) -> Duration {
        self.pace(session).max(HEARTBEAT_TIME_MIN)
    }
}

/// A worker: claims tasks and runs a handler for each.
pub struct Worker {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for Worker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Worker")
            .field("config", &self.shared.config)
            .finish_non_exhaustive()
    }
}

impl Worker {
    /// A worker that acts as `ctx` through `api`, for as long as it runs.
    ///
    /// A worker in a process of its own needs a token that is renewed: see
    /// [`Worker::signed_in`].
    ///
    /// A value of `config` the worker cannot run with is put right and
    /// logged (see [`WorkerConfig`]).
    #[must_use]
    pub fn new(
        api: Arc<dyn TaskEngineApi>,
        ctx: SecurityContext,
        config: WorkerConfig,
        handler: Arc<dyn TaskHandler>,
    ) -> Self {
        Self::signed_in(api, Arc::new(ctx), config, handler)
    }

    /// A worker that asks `identity` for the context of every call.
    #[must_use]
    pub fn signed_in(
        api: Arc<dyn TaskEngineApi>,
        identity: Arc<dyn WorkerIdentity>,
        config: WorkerConfig,
        handler: Arc<dyn TaskHandler>,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                caller: Caller::new(api, identity),
                config: config.usable(),
                handler,
                held: Mutex::new(HashMap::new()),
                session: Mutex::new(None),
                slot_free: Notify::new(),
                pace_changed: Notify::new(),
                stopping: CancellationToken::new(),
            }),
        }
    }

    /// Runs until `stop` fires, then lets the handlers finish and releases
    /// the tasks that are still held after the drain time.
    ///
    /// The heartbeat runs inside this future, next to the claims. So it
    /// cannot stop unseen while the worker goes on (a panic in it ends
    /// `run` with that panic), and it cannot go on when `run` is dropped
    /// and keep alive the session of handlers that no longer run.
    ///
    /// # Errors
    ///
    /// The engine refused a claim of this worker for a reason that cannot
    /// pass: `invalid_argument`, for example a queue the engine does not
    /// know, or a worker id it does not take. The worker cannot work as it
    /// is configured, so it does not go on claiming: it ends as at a stop
    /// (the handlers that run get the drain time) and returns that error.
    /// Every other failure of a claim is waited out, with a wait that
    /// grows from one second to thirty while the claims keep failing.
    pub async fn run(self, stop: CancellationToken) -> Result<(), TaskEngineError> {
        let shared = self.shared;
        let work = async {
            let mut running = JoinSet::new();
            // The claims that failed in a row.
            let mut failed = 0_u32;
            let mut refused = None;
            while !stop.is_cancelled() {
                reap(&mut running);
                let free = (shared.config.concurrency as usize).saturating_sub(shared.held_count());
                if free == 0 {
                    tokio::select! {
                        () = shared.slot_free.notified() => {}
                        () = stop.cancelled() => {}
                    }
                    continue;
                }
                let claimed = tokio::select! {
                    claimed = claim(&shared, free, &mut failed) => claimed,
                    () = stop.cancelled() => break,
                };
                match claimed {
                    Ok(claimed) => {
                        for taken in claimed {
                            running.spawn(attempt(Arc::clone(&shared), taken));
                        }
                    }
                    Err(error) => {
                        tracing::error!(%error, "the engine refuses the claims of this worker for a reason that cannot pass; the worker stops");
                        refused = Some(error);
                        break;
                    }
                }
            }
            drain(&shared, &mut running).await;
            refused.map_or(Ok(()), Err)
        };
        tokio::select! {
            ended = work => ended,
            never = heartbeats(&shared) => match never {},
        }
    }
}

/// Takes the finished attempts out of the set.
fn reap(running: &mut JoinSet<()>) {
    while let Some(ended) = running.try_join_next() {
        if let Err(error) = ended
            && error.is_panic()
        {
            // A panic of the handler is caught and reported in `attempt`;
            // this one is a defect of the runtime.
            tracing::error!(%error, "an attempt of the worker panicked");
        }
    }
}

/// A number that differs from call to call, for waits that must not fall
/// in step across many workers. It needs no source of randomness of its
/// own: every `RandomState` of the standard library has new keys.
fn roll() -> u64 {
    use std::hash::{BuildHasher as _, Hasher as _};
    std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish()
}

/// `base`, up to 20% shorter or longer, as `roll` says.
fn spread(base: Duration, roll: u64) -> Duration {
    let per_mille = 800 + u32::try_from(roll % 401).unwrap_or(0);
    base.saturating_mul(per_mille) / 1000
}

/// Whether a claim that failed with this error can never work, whatever
/// happens at the engine.
///
/// Only a worker id the engine does not take: it comes from the config of
/// the worker and from nothing else, so no later claim is any better. No
/// other refusal is of this kind. A queue can be registered after the
/// worker started, its settings can be put right, a policy can be rolled
/// out later, and a credential can be renewed: ending the worker for one
/// of these would leave a gear with no worker for good.
fn never_passes(error: &TaskEngineError) -> bool {
    let TaskEngineError::InvalidArgument {
        ctx: InvalidArgument::FieldViolations { field_violations },
        ..
    } = error
    else {
        return false;
    };
    !field_violations.is_empty()
        && field_violations
            .iter()
            .all(|wrong| wrong.field == WORKER_ID_FIELD)
}

/// The name of the field of a claim that carries the worker id, as the
/// engine names it when it refuses one.
const WORKER_ID_FIELD: &str = "worker_id";

/// Whether somebody has to act before a claim that failed with this error
/// can work: it is logged as an error, not as a warning.
fn needs_somebody(error: &TaskEngineError) -> bool {
    matches!(
        error,
        TaskEngineError::PermissionDenied { .. }
            | TaskEngineError::Unauthenticated { .. }
            | TaskEngineError::InvalidArgument { .. }
    )
}

/// Whether the engine refused a claim only because the tasks it has are
/// held back by a concurrency limit (`429` with `CONCURRENCY_LIMIT`).
///
/// That is no failure. The engine works, the claim waited its time there,
/// and a place can get free at any moment: the worker comes back as after
/// a claim that found nothing, and does not wait longer each time.
fn at_the_limit(error: &TaskEngineError) -> bool {
    matches!(Reason::of(error), Some(Reason::ConcurrencyLimit))
}

/// How long the worker waits after `failed` claims that failed in a row.
///
/// Its own wait doubles with every failure, up to [`CLAIM_BACKOFF_MAX`],
/// and is spread so that many workers do not come back to an engine that
/// recovers at the same moment. When the engine said how long to stay away
/// (`429` or `503` with advice), the longer of the two counts, and never
/// more than [`CLAIM_RETRY_AFTER_MAX`].
fn wait_after_failure(failed: u32, advised: Option<Duration>, roll: u64) -> Duration {
    let doubled = CLAIM_BACKOFF
        .saturating_mul(2_u32.saturating_pow(failed.saturating_sub(1)))
        .min(CLAIM_BACKOFF_MAX);
    let own = spread(doubled, roll);
    advised.map_or(own, |advised| advised.min(CLAIM_RETRY_AFTER_MAX).max(own))
}

/// How long the worker stays away after a claim that brought no task and
/// took `took`.
///
/// What the engine advised counts, but never more than
/// [`CLAIM_RETRY_AFTER_MAX`]: one wrong answer must not park the worker
/// for a day. With no advice the turn takes at least [`EMPTY_CLAIM_PACE`]
/// (or `claim_wait`, when that is shorter): an engine that answers at once
/// and says nothing would else be asked again and again with no pause.
fn wait_after_nothing(
    advised: Option<Duration>,
    took: Duration,
    claim_wait: Duration,
    roll: u64,
) -> Duration {
    // Advice of no time at all is no advice: followed, it would let the
    // worker ask in a loop with no pause.
    if let Some(advised) = advised.filter(|advised| !advised.is_zero()) {
        return advised.min(CLAIM_RETRY_AFTER_MAX);
    }
    let pace = if claim_wait.is_zero() {
        EMPTY_CLAIM_PACE
    } else {
        claim_wait.min(EMPTY_CLAIM_PACE)
    };
    spread(pace, roll).saturating_sub(took)
}

/// One claim; `failed` counts the claims that failed in a row.
///
/// A failure that may pass is logged and waited out, and the worker goes
/// on. `Err` is a failure that cannot pass, see [`never_passes`].
async fn claim(
    shared: &Arc<Shared>,
    free: usize,
    failed: &mut u32,
) -> Result<Vec<Taken>, TaskEngineError> {
    let session = shared.session();
    let request = ClaimRequest {
        queues: shared.config.queues.clone(),
        max_tasks: u32::try_from(free).unwrap_or(u32::MAX),
        wait: shared.config.claim_wait,
        worker_id: shared.config.worker_id.clone(),
        domain: session.as_ref().map(|session| session.domain.clone()),
        session_id: session.map(|session| session.id),
    };
    let sent = Instant::now();
    let api = shared.caller.api();
    let request = &request;
    let claimed = shared
        .caller
        .call(|ctx| async move { api.claim_tasks(&ctx, request.clone()).await })
        .await;
    match claimed {
        Ok(claimed) => {
            *failed = 0;
            Ok(taken(shared, claimed, sent).await)
        }
        Err(error) if at_the_limit(&error) => {
            let advised = error.retry_after_seconds().map(Duration::from_secs);
            stay_away(shared, advised, sent).await;
            Ok(Vec::new())
        }
        Err(error) if never_passes(&error) => Err(error),
        Err(error) => {
            *failed = failed.saturating_add(1);
            wait_out(&error, *failed).await;
            Ok(Vec::new())
        }
    }
}

/// What a claim brought, sent at `sent`: its session is renewed and its
/// tasks are held. After an answer with no task the worker stays away for
/// a while first, see [`wait_after_nothing`].
async fn taken(shared: &Shared, claimed: Claimed, sent: Instant) -> Vec<Taken> {
    // An empty answer names no session: the worker keeps the one its
    // tasks belong to.
    if let Some(session_id) = claimed.session_id {
        // The engine renewed the session when it took the tasks, some time
        // before this answer came. For a session the worker did not know,
        // the lease is counted from now: the start of a call that may have
        // waited long for work says nothing. For one it knows, the
        // heartbeats say how long it lives.
        shared.claimed_in(
            session_id,
            &claimed.domain,
            claimed.heartbeat_interval,
            Instant::now(),
        );
    }
    if claimed.claims.is_empty() {
        stay_away(shared, claimed.retry_after, sent).await;
    }
    shared.hold(claimed.claims)
}

/// The pause after a claim, sent at `sent`, that brought no task: the
/// worker comes back when the engine says, and not at once when it says
/// nothing.
async fn stay_away(shared: &Shared, advised: Option<Duration>, sent: Instant) {
    let wait = wait_after_nothing(advised, sent.elapsed(), shared.config.claim_wait, roll());
    tokio::time::sleep(wait).await;
}

/// The wait after a claim that failed for a reason that may pass; it was
/// the `failed`th in a row.
async fn wait_out(error: &TaskEngineError, failed: u32) {
    let advised = error.retry_after_seconds().map(Duration::from_secs);
    let wait = wait_after_failure(failed, advised, roll());
    if needs_somebody(error) {
        tracing::error!(%error, failed, ?wait, "a claim was refused; the worker tries again, but somebody has to act first");
    } else {
        tracing::warn!(%error, failed, ?wait, "a claim failed; the worker tries again");
    }
    tokio::time::sleep(wait).await;
}

/// A handler future that gives a panic back as a value.
///
/// Without it a panic would unwind the whole attempt: the lease would stay
/// in the heartbeat, the engine would keep the task running until its
/// execution timeout, and the worker would be one place short for good.
struct NoUnwind<F>(F);

impl<F: Future + Unpin> Future for NoUnwind<F> {
    type Output = Result<F::Output, String>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let inner = Pin::new(&mut self.0);
        // The future is dropped right after a panic and never polled
        // again, so no broken state of it is seen.
        match std::panic::catch_unwind(AssertUnwindSafe(|| inner.poll(cx))) {
            Ok(Poll::Pending) => Poll::Pending,
            Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
            Err(panic) => Poll::Ready(Err(panic
                .downcast_ref::<&str>()
                .map(|text| (*text).to_owned())
                .or_else(|| panic.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "a panic without a message".to_owned()))),
        }
    }
}

/// The failure of an attempt whose handler gave the engine no end it
/// could take: retryable, the fault of the task, so it uses the retry
/// rule of the task and does not count against the worker.
fn dropped(message: String) -> TaskError {
    TaskError {
        domain: WORKER_ERROR_DOMAIN.to_owned(),
        code: Reason::HandlerDropped.as_str().to_owned(),
        message,
        retryable: true,
        fault: Fault::Task,
        details: None,
    }
}

/// Frees the place of a task when its attempt unwinds. A panic of the
/// handler never gets here (see [`NoUnwind`]); this is for a defect of the
/// runtime itself, so the worker is not one place short after it.
struct Place<'a> {
    shared: &'a Shared,
    task_id: Uuid,
    lease_token: Uuid,
}

impl Drop for Place<'_> {
    fn drop(&mut self) {
        // Not on an abort at shutdown: `drain` gives those tasks back and
        // needs their leases.
        if std::thread::panicking() {
            self.shared.forget(self.task_id, self.lease_token);
        }
    }
}

/// Why a task is given back that could not be started.
const NOT_STARTED: &str = "the worker could not start the task";

/// Why a task is given back whose handler the worker stopped on its own.
const OUT_OF_TOUCH: &str = "the worker lost touch with the engine and stopped the handler";

/// The handler was stopped because `lost` of its lease fired. What is
/// left to do depends on who took the lease for lost.
async fn stopped(shared: &Shared, lease: Lease, gone: &CancellationToken) {
    let task_id = lease.task_id;
    if gone.is_cancelled() {
        tracing::info!(%task_id, "the lease is lost; the attempt is dropped");
        return;
    }
    // The worker stopped the handler on its own. The engine has not said
    // that the lease is over: when its session lives on (or is renewed by
    // the next heartbeat that gets through), the engine counts the task as
    // running with nobody working on it, until its execution time runs out
    // and ends it for good.
    tracing::warn!(%task_id, "the worker stopped the handler without a word of the engine about its lease; the task is given back");
    give_back(shared, lease, gone, OUT_OF_TOUCH).await;
}

/// One attempt of one task: start it, run the handler, report the end.
async fn attempt(shared: Arc<Shared>, taken: Taken) {
    let Taken { claim, signals } = taken;
    let task_id = claim.task.id;
    let lease_token = claim.lease.lease_token;
    let _place = Place {
        shared: &shared,
        task_id,
        lease_token,
    };
    let Some(task) = started(&shared, &claim.lease, &signals).await else {
        give_back(&shared, claim.lease, &signals.gone, NOT_STARTED).await;
        shared.forget(task_id, lease_token);
        return;
    };
    let run = Run {
        task,
        resolved_waits: claim.resolved_waits,
        lease: claim.lease,
        caller: shared.caller.clone(),
        signals: signals.clone(),
        stopping: shared.stopping.clone(),
    };
    let outcome = tokio::select! {
        // A handler that is done counts first: when its end and `lost`
        // come at the same moment, the work is not thrown away. The engine
        // decides whether it still takes the end.
        biased;
        outcome = NoUnwind(shared.handler.run(&run)) => Some(outcome),
        () = run.lease.lost.cancelled() => None,
    };
    let Some(outcome) = outcome else {
        stopped(&shared, run.lease, &signals.gone).await;
        shared.forget(task_id, lease_token);
        return;
    };
    // The error of a handler is the `TaskError` the engine is told, by value.
    #[allow(clippy::result_large_err)]
    let outcome = outcome.unwrap_or_else(|panic| {
        tracing::error!(%task_id, %panic, "the handler panicked; the attempt is failed");
        Err(dropped(format!("the handler panicked: {panic}")))
    });
    // The lease stays in the heartbeat until the engine has the end: the
    // engine counts the task as running for as long, and so must the
    // worker.
    report(&shared, run.lease, &signals.gone, outcome).await;
    shared.forget(task_id, lease_token);
}

/// Starts a claimed task; `None` when the engine does not let it start.
///
/// A start that fails for a reason that may pass is tried again: a task
/// that is claimed and not started is work nobody does.
async fn started(shared: &Shared, lease: &Lease, signals: &Signals) -> Option<Task> {
    let mut wait = START_BACKOFF;
    for attempt in 1..=START_ATTEMPTS {
        match start_once(shared, lease, signals, attempt).await {
            StartTry::Started(task) => return Some(*task),
            StartTry::LeaseLost => return None,
            StartTry::Failed => {}
        }
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = lease.lost.cancelled() => return None,
        }
        wait *= 2;
    }
    None
}

/// How one try of a start ended.
enum StartTry {
    Started(Box<Task>),
    /// The lease is gone: the task belongs to someone else.
    LeaseLost,
    /// An error that may pass.
    Failed,
}

async fn start_once(shared: &Shared, lease: &Lease, signals: &Signals, attempt: u32) -> StartTry {
    let task_id = lease.task_id;
    let api = shared.caller.api();
    let started = shared
        .caller
        .call(|ctx| async move { api.start_task(&ctx, lease).await })
        .await;
    match started {
        Ok(task) => StartTry::Started(Box::new(task)),
        Err(error) if ends_lease(&error) => {
            tracing::info!(%task_id, "the lease was lost before the start");
            signals.over(lease);
            StartTry::LeaseLost
        }
        Err(error) => {
            tracing::warn!(%task_id, %error, attempt, "a claimed task could not be started");
            StartTry::Failed
        }
    }
}

/// What comes back from a call that took the lease by value: the lease,
/// unless the error ended it.
///
/// Such a call can be made twice (see [`Caller::call`]), so it gets a second
/// handle on the lease, and `lease` is the one the worker kept.
fn returned(lease: Lease, error: TaskEngineError) -> LeaseReturned {
    let over = ends_lease(&error);
    LeaseReturned {
        lease: (!over).then_some(lease),
        error,
    }
}

/// Gives a task back to its queue.
#[allow(clippy::result_large_err)]
async fn release(
    shared: &Shared,
    lease: Lease,
    request: &ReleaseRequest,
) -> Result<Task, LeaseReturned> {
    let api = shared.caller.api();
    let held = &lease;
    let released = shared
        .caller
        .call(|ctx| async move {
            api.release_task(&ctx, handle_of(held), request.clone())
                .await
                .map_err(|returned| returned.error)
        })
        .await;
    released.map_err(|error| returned(lease, error))
}

/// Gives a task the worker will not go on with back to its queue, so
/// another attempt can take it at once: a task that could not be started,
/// or one whose handler the worker stopped on its own.
///
/// Nothing is sent when the engine said that the lease is over. Else the
/// task is given back as every end of an attempt is told: until the engine
/// has it or says that the lease is over. One try would not do: while the
/// session of the worker lives, the engine keeps the task with this worker.
async fn give_back(shared: &Shared, lease: Lease, gone: &CancellationToken, reason: &str) {
    if gone.is_cancelled() {
        return;
    }
    let request = ReleaseRequest {
        delay: None,
        reason: Some(reason.to_owned()),
    };
    report(shared, lease, gone, Ok(Outcome::Release(request))).await;
}

/// What the worker tells the engine at the end of an attempt.
enum End {
    Done(TaskResult),
    Release(ReleaseRequest),
    Wait(WaitGroup),
    Fail(TaskError),
}

/// How one final call ended.
enum Sent {
    /// The engine has the end, or the lease is over: nothing is left to
    /// send.
    Over,
    /// The engine did not take the end, and the lease is still valid.
    Kept(Box<(Lease, TaskEngineError)>),
}

/// Whether a call that failed with this error can succeed when it is sent
/// again as it is.
fn may_pass(error: &TaskEngineError) -> bool {
    matches!(
        error,
        TaskEngineError::ServiceUnavailable { .. }
            | TaskEngineError::DeadlineExceeded { .. }
            | TaskEngineError::ResourceExhausted { .. }
            | TaskEngineError::Internal { .. }
            | TaskEngineError::Unknown { .. }
            | TaskEngineError::Aborted { .. }
            | TaskEngineError::Cancelled { .. }
            | TaskEngineError::Unauthenticated { .. }
    )
}

/// One final call. `gone` says that the engine does not count the lease
/// any more; `lost` of the lease does not say that (the worker fires it on
/// its own too), so an end is sent for a lease that is only `lost`.
async fn send(shared: &Shared, lease: Lease, gone: &CancellationToken, end: &End) -> Sent {
    let task_id = lease.task_id;
    let (api, held) = (shared.caller.api(), &lease);
    let ended = match end {
        End::Done(result) => {
            let call = |ctx: SecurityContext| async move {
                api.complete_task(&ctx, held, result.clone()).await
            };
            shared.caller.call(call).await
        }
        End::Fail(error) => {
            let call = |ctx: SecurityContext| async move {
                api.fail_task(&ctx, held, error.clone()).await
            };
            shared.caller.call(call).await
        }
        End::Release(request) => {
            return sent(task_id, gone, release(shared, lease, request).await);
        }
        End::Wait(group) => {
            let call = |ctx: SecurityContext| async move {
                api.set_wait(&ctx, handle_of(held), group.clone())
                    .await
                    .map_err(|returned| returned.error)
            };
            shared.caller.call(call).await
        }
    };
    sent(task_id, gone, ended.map_err(|error| returned(lease, error)))
}

/// What a final call left to do.
fn sent(task_id: Uuid, gone: &CancellationToken, ended: Result<Task, LeaseReturned>) -> Sent {
    let Err(LeaseReturned { lease, error }) = ended else {
        return Sent::Over;
    };
    if ends_lease(&error) {
        tracing::info!(%task_id, "the lease was lost before the end was reported");
        return Sent::Over;
    }
    match lease {
        Some(lease) if !gone.is_cancelled() => Sent::Kept(Box::new((lease, error))),
        _ => Sent::Over,
    }
}

/// Sends one end until the engine has it or the lease is over.
///
/// A failure that may pass is sent again, `at_most` times in all when a
/// number is given. Returns the lease and the last error when the end
/// was not delivered and the lease is still valid: the engine refused it
/// for good, or that number was reached.
async fn deliver(
    shared: &Shared,
    mut lease: Lease,
    gone: &CancellationToken,
    end: &End,
    at_most: Option<u32>,
) -> Option<(Lease, TaskEngineError)> {
    let task_id = lease.task_id;
    let mut wait = REPORT_BACKOFF;
    let mut sent: u32 = 0;
    loop {
        sent = sent.saturating_add(1);
        let error = match send(shared, lease, gone, end).await {
            Sent::Over => return None,
            Sent::Kept(kept) => {
                let (back, error) = *kept;
                lease = back;
                error
            }
        };
        if !may_pass(&error) || at_most.is_some_and(|most| sent >= most) {
            return Some((lease, error));
        }
        tracing::warn!(%task_id, %error, sent, "the end of a task was not reported; the worker sends it again");
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            // The heartbeat learned that the task belongs to someone else.
            () = gone.cancelled() => return None,
        }
        wait = wait.saturating_mul(2).min(REPORT_BACKOFF_MAX);
    }
}

/// Tells the engine how an attempt ended, and does not leave before the
/// engine has it or the lease is over.
///
/// The engine keeps a task running for as long as the session of the
/// worker lives, so an end that is not delivered would leave the task
/// running until its execution timeout. What the handler returned is sent
/// until the engine takes it. When the engine refuses it for good (a
/// result that does not match the schema of the type, a wait it cannot
/// arm), the attempt is failed instead, as a retryable failure with the
/// code `HANDLER_DROPPED`: the task runs again while its retry rule
/// allows it.
async fn report(
    shared: &Shared,
    lease: Lease,
    gone: &CancellationToken,
    outcome: Result<Outcome, TaskError>,
) {
    let task_id = lease.task_id;
    let end = match outcome {
        Ok(Outcome::Done(result)) => End::Done(result),
        Ok(Outcome::Release(request)) => End::Release(request),
        Ok(Outcome::Wait(group)) => End::Wait(group),
        Err(error) => End::Fail(error),
    };
    let at_most = matches!(end, End::Wait(_)).then_some(WAIT_ATTEMPTS);
    let Some((lease, error)) = deliver(shared, lease, gone, &end, at_most).await else {
        return;
    };
    tracing::warn!(%task_id, %error, "the engine did not take the end of an attempt; the attempt is failed instead");
    let failure = End::Fail(dropped(format!(
        "the engine did not take the end of the attempt: {error}"
    )));
    if let Some((_, error)) = deliver(shared, lease, gone, &failure, None).await {
        // Nothing is left to send. The engine ends the task when its
        // execution time runs out.
        tracing::error!(%task_id, %error, "the failure of an attempt was refused by the engine");
    }
}

/// Waits until `when`; for ever when there is no such moment.
async fn at(when: Option<Instant>) {
    match when {
        Some(when) => tokio::time::sleep_until(when).await,
        None => std::future::pending().await,
    }
}

/// Keeps the session and its leases alive, passes on what the engine says
/// about each lease, and takes the leases for lost when the session was
/// not renewed for the time of its lease. Never returns.
async fn heartbeats(shared: &Shared) -> Infallible {
    // The start of the last beat. The next one is due one interval later,
    // whatever woke the loop in between.
    let mut last = Instant::now();
    loop {
        let session = shared.session();
        // A worker with no session holds no task: it has nothing to keep.
        let due = session.as_ref().map(|session| last + shared.pace(session));
        let late = session.as_ref().and_then(|session| session.alive_until);
        tokio::select! {
            () = at(due) => {}
            () = shared.pace_changed.notified() => continue,
            () = at(late) => {
                if let Some(session) = &session {
                    shared.out_of_time(session.id);
                }
                continue;
            }
        }
        last = Instant::now();
        // The session as it is now: a claim may have changed it while the
        // loop slept.
        if let Some(session) = shared.session() {
            beat(shared, &session).await;
        }
    }
}

/// One beat: the heartbeats that carry every lease the worker holds.
async fn beat(shared: &Shared, session: &Session) {
    let leases: Vec<Lease> = {
        let held = shared.held.lock().unwrap_or_else(PoisonError::into_inner);
        held.values().map(|task| handle_of(&task.lease)).collect()
    };
    // Every part that gets through renews the session, and with it every
    // lease.
    let mut renewed = false;
    for part in heartbeat_parts(&leases, shared.config.heartbeat_batch) {
        let refs: Vec<&Lease> = part.iter().collect();
        // The engine renews the session after it got the call: counting
        // the lease from before the call never makes it too long.
        let sent_at = Instant::now();
        let Some(answer) = beat_part(shared, session, &refs).await else {
            // The worker has another session now. Its heartbeats are due.
            tracing::debug!(session_id = %session.id, "a heartbeat of a session the worker left was not waited for");
            return;
        };
        if !heard_part(shared, session, answer, part, sent_at, renewed) {
            return;
        }
        renewed = true;
    }
}

/// What the answer to one part of a beat means. `renewed` says that an
/// earlier part of the same beat got through. Returns whether the beat
/// goes on with its next part.
fn heard_part(
    shared: &Shared,
    session: &Session,
    answer: Result<HeartbeatOutcome, TaskEngineError>,
    part: &[Lease],
    sent_at: Instant,
    renewed: bool,
) -> bool {
    match answer {
        Ok(outcome) => {
            shared.beaten(session.id, outcome.heartbeat_interval, sent_at);
            shared.pass_on(&outcome, part);
            true
        }
        Err(error) if says_no_such_session(&error, session.id) => {
            // The session expired at the engine. No later heartbeat
            // brings it back.
            shared.session_gone(session.id);
            false
        }
        Err(error) if renewed => {
            // The engine answers: only what it says about the leases of
            // this part comes one beat later.
            tracing::warn!(%error, "a part of a heartbeat failed");
            true
        }
        Err(error) => {
            // The first part failed: the engine is taken to be away, and
            // the other parts are not tried. The session lives until its
            // time runs out.
            tracing::warn!(%error, "a heartbeat failed");
            false
        }
    }
}

/// Whether the engine answered a heartbeat with "no such worker session"
/// for this session.
///
/// The engine names the session in that answer. A `not_found` that names
/// nothing, or something else, is not the word of the engine about the
/// session: over REST any `404` on the way (a proxy, an engine that is
/// restarting) reads as `not_found`. Such an answer is a heartbeat that
/// failed, no more.
fn says_no_such_session(error: &TaskEngineError, session_id: Uuid) -> bool {
    matches!(
        error,
        TaskEngineError::NotFound { resource_name: Some(name), .. }
            if *name == session_id.to_string()
    )
}

/// One heartbeat call; `None` when the worker left the session while the
/// call was on its way.
///
/// A call can take long, with the retries of the client. After the time to
/// the next heartbeat it counts as failed, and the next one is sent. Two
/// things do not wait even for that. The time of the session can run out: the handlers are told
/// then, not when the call comes back. And a claim can come back in a new
/// session: that one needs its own heartbeats now, so the call for the old
/// one is dropped.
async fn beat_part(
    shared: &Shared,
    session: &Session,
    leases: &[&Lease],
) -> Option<Result<HeartbeatOutcome, TaskEngineError>> {
    let api = shared.caller.api();
    let call = shared.caller.call(|ctx| async move {
        api.heartbeat(&ctx, &session.domain, session.id, leases)
            .await
    });
    tokio::pin!(call);
    let too_long = Instant::now() + shared.heartbeat_time(session);
    loop {
        if !shared.has_session(session.id) {
            return None;
        }
        let late = shared.alive_until(session.id);
        tokio::select! {
            // An answer that is there counts first: it may be the renewal.
            biased;
            answer = &mut call => return Some(answer),
            () = at(late) => shared.out_of_time(session.id),
            () = at(Some(too_long)) => {
                return Some(Err(TaskEngineError::service_unavailable()
                    .with_detail("the engine did not answer the heartbeat in time")
                    .create()));
            }
            // A claim came back: the session may be another one now.
            () = shared.pace_changed.notified() => {}
        }
    }
}

/// The leases of one beat, in parts of at most `most`: the engine takes
/// no more in one heartbeat. A worker that holds nothing still sends one
/// heartbeat, which keeps its session.
fn heartbeat_parts(leases: &[Lease], most: usize) -> Vec<&[Lease]> {
    if leases.is_empty() {
        return vec![leases];
    }
    leases.chunks(most.max(1)).collect()
}

/// Lets the handlers finish; after the drain time, stops them and gives
/// their tasks back.
async fn drain(shared: &Arc<Shared>, running: &mut JoinSet<()>) {
    shared.stopping.cancel();
    let finished = async { while running.join_next().await.is_some() {} };
    if tokio::time::timeout(shared.config.drain_timeout, finished)
        .await
        .is_ok()
    {
        return;
    }
    running.abort_all();
    while running.join_next().await.is_some() {}
    let left: Vec<Lease> = {
        let mut held = shared.held.lock().unwrap_or_else(PoisonError::into_inner);
        held.drain().map(|(_, task)| task.lease).collect()
    };
    for lease in left {
        let task_id = lease.task_id;
        let request = ReleaseRequest {
            delay: None,
            reason: Some("the worker shut down".to_owned()),
        };
        if let Err(returned) = release(shared, lease, &request).await {
            tracing::warn!(%task_id, error = %returned.error, "a task was not released");
        }
    }
}

#[cfg(test)]
#[path = "worker_tests.rs"]
mod tests;
