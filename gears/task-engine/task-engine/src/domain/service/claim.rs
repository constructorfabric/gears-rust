//! Giving queued tasks to workers.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, Instant};

use task_engine_sdk::{Claim, ClaimRequest, Claimed, DomainId, Lease, QueueKind, QueueOrder};
use time::OffsetDateTime;
use tokio::sync::futures::Notified;
use tokio_util::sync::CancellationToken;
use toolkit_macros::domain_model;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use super::DbProvider;
use crate::config::TaskEngineConfig;
use crate::domain::authz::{Authorizer, EngineScopeReason, TaskAction, TaskScopes, engine_scope};
use crate::domain::catalog::{Catalog, CatalogError, QueueSettings};
use crate::domain::dispatch::{
    Budgets, ClaimRound, DEFAULT_DOMAIN, QueuePlan, RoundOutcome, heartbeat_interval, rotate,
};
use crate::domain::error::{DomainError, reason};
use crate::domain::gate::{Gate, Share, Shares};
use crate::domain::ready::{Readiness, ReadyIndex};
use crate::domain::repos::claim::claim_tx;
use crate::domain::repos::{ClaimStore, StoreError};
use crate::domain::signals::{QueueSignal, Signals};
use crate::domain::tasks::model::TaskRecord;

/// Longest worker name, in characters.
pub const WORKER_ID_MAX_CHARS: usize = 128;

pub(super) fn valid_worker_id(worker_id: &str) -> bool {
    !worker_id.is_empty()
        && worker_id.len() <= WORKER_ID_MAX_CHARS
        && worker_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

/// Gives queued tasks to workers.
#[domain_model]
pub struct ClaimService<S: ClaimStore + 'static> {
    db: Arc<DbProvider>,
    store: Arc<S>,
    catalog: Arc<dyn Catalog>,
    authorizer: Authorizer,
    config: Arc<TaskEngineConfig>,
    signals: Arc<Signals>,
    /// Where the next round starts among the queues of its claim.
    rotation: AtomicUsize,
    /// What this node knows about queued work (ADR-0020), and per
    /// `round_robin` queue and scope the tenant this node served last.
    ready: ReadyIndex,
    /// Claims that wait for work on this node now.
    parked: AtomicUsize,
    /// How many of them each subject has.
    parked_by: Arc<Shares>,
    /// The shared admission permits of the node; `None` for an engine
    /// that is not behind an admission layer.
    gate: Option<Arc<Gate>>,
    /// Unreadable tasks this node tried to end, and when.
    unreadable_tried: Mutex<HashMap<Uuid, Instant>>,
    /// Looks at the database for the ready index, since the start.
    probes: AtomicU64,
    /// Claim rounds, since the start.
    rounds: AtomicU64,
    /// Claim requests, since the start.
    requests: AtomicU64,
    /// The time of the engine: the clock of the node, corrected by the
    /// clock of the database.
    clock: Arc<crate::domain::clock::Clock>,
}

/// Queues of a claim that got the same decision, with its scope.
type QueueGroup = (TaskScopes, Vec<Arc<QueueSettings>>);

/// How many rounds in a row a claim runs again at once after it lost every
/// task it chose to another claim.
const LOST_RACE_ROUNDS: u32 = 8;

/// What a round that took nothing says about its queues.
///
/// `None` when it says nothing: the round chose tasks and another claim took
/// them first, so more work may be queued. Writing "empty" then would hide
/// that work from every claim of the same scope until the index is read
/// again.
fn found_by(outcome: &RoundOutcome) -> Option<Readiness> {
    if outcome.lost_races > 0 {
        None
    } else if outcome.skipped_for_capacity {
        Some(Readiness::Blocked)
    } else {
        Some(Readiness::Empty)
    }
}

/// What the claims of one node cost the database so far.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimLoad {
    /// Claim requests.
    pub requests: u64,
    /// Reads that asked whether a queue has queued work.
    pub probes: u64,
    /// Claim rounds: transactions that tried to take tasks.
    pub rounds: u64,
    /// Claims that wait for work now.
    pub parked: usize,
}

/// `None` in place of the refusal of a busy node, for a claim that waits.
fn unless_busy<T>(result: Result<T, DomainError>, waits: bool) -> Result<Option<T>, DomainError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(DomainError::Overloaded { .. }) if waits => Ok(None),
        Err(error) => Err(error),
    }
}

/// The error of a round whose transaction did not end, as the claim reads
/// it. A session that is over, a database that could not be reached and a
/// service that is not ready keep their kind: the first is handled by the
/// claim itself, and the other two tell the worker to come again (`503`)
/// and not that the engine failed (`500`).
fn round_failure(error: DomainError) -> StoreError {
    match error {
        DomainError::SessionExpired => StoreError::SessionExpired,
        DomainError::DatabaseUnavailable => StoreError::Unreachable,
        DomainError::Unavailable(what) => StoreError::Unavailable(match what.as_str() {
            EVENT_PUBLISHING => EVENT_PUBLISHING,
            _ => "a service the claim needs",
        }),
        other => StoreError::Failed(other.to_string().into()),
    }
}

/// How the store names event publishing that is not ready yet.
const EVENT_PUBLISHING: &str = "event publishing";

/// How long the node leaves a task alone that it could not end.
const UNREADABLE_RETRY: Duration = Duration::from_secs(60);

/// Most tasks the node remembers that it tried to end.
const UNREADABLE_REMEMBERED: usize = 1_024;

/// Counts one waiting claim for as long as it lives: for the node, and
/// for its subject.
struct Parked<'a>(
    &'a AtomicUsize,
    #[allow(dead_code, reason = "held for its Drop")] Share,
);

impl Drop for Parked<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl<S: ClaimStore + 'static> ClaimService<S> {
    /// A service over the given store.
    #[must_use]
    pub fn new(
        db: Arc<DbProvider>,
        store: Arc<S>,
        catalog: Arc<dyn Catalog>,
        authorizer: Authorizer,
        config: Arc<TaskEngineConfig>,
        signals: Arc<Signals>,
    ) -> Self {
        // An answer is good for four fifths of the poll interval. A parked
        // claim looks again when its answer runs out, plus up to one fifth
        // of the interval of its own (`spread`): together never more than
        // the interval, in which a task made ready on another node must
        // reach a waiting worker (PRD §5.6 Long poll).
        let poll = Duration::from_millis(u64::from(config.claim_poll_interval_ms.max(1)));
        let ready = ReadyIndex::new(
            (poll * 4 / 5).max(Duration::from_millis(1)),
            usize::try_from(config.ready_index_max_entries).unwrap_or(usize::MAX),
        );
        let parked_by = Shares::new(config.claim_parked_max_per_subject);
        Self {
            db,
            store,
            catalog,
            authorizer,
            config,
            signals,
            rotation: AtomicUsize::new(0),
            ready,
            parked: AtomicUsize::new(0),
            parked_by,
            gate: None,
            unreadable_tried: Mutex::new(HashMap::new()),
            probes: AtomicU64::new(0),
            rounds: AtomicU64::new(0),
            requests: AtomicU64::new(0),
            clock: Arc::new(crate::domain::clock::Clock::node()),
        }
    }

    /// The same service on the clock the other services of the node use
    /// ([`Clock`](crate::domain::clock::Clock)). Without it the service
    /// reads the clock of the node.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<crate::domain::clock::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Puts the claims behind the shared admission permits of the node:
    /// the check of a claim and each of its looks at the database then
    /// hold one permit, as every other request does.
    #[must_use]
    pub fn with_gate(mut self, gate: Arc<Gate>) -> Self {
        self.gate = Some(gate);
        self
    }

    /// One shared permit, when the claims are behind the gate.
    async fn admitted(&self) -> Result<Option<tokio::sync::OwnedSemaphorePermit>, DomainError> {
        match &self.gate {
            Some(gate) => match gate.enter().await {
                Ok(permit) => Ok(Some(permit)),
                Err(error) => {
                    crate::telemetry::shed("claim");
                    Err(error)
                }
            },
            None => Ok(None),
        }
    }

    /// The signals of the queues of each group, in the order of the groups.
    fn signals_of(&self, groups: &[QueueGroup]) -> Vec<Vec<Arc<QueueSignal>>> {
        let of_group = |(_, queues): &QueueGroup| {
            queues
                .iter()
                .map(|queue| self.signals.queue(queue.uuid))
                .collect()
        };
        groups.iter().map(of_group).collect()
    }

    /// Runs one round under one permit, and ends the tasks it could not
    /// read: what the round gave, and how many tasks were ended. The
    /// permit goes back before the answer is built, and long before the
    /// claim parks.
    ///
    /// `None` when the node has no free permit and the claim `waits`.
    async fn attempt(
        &self,
        scope: &TaskScopes,
        round: ClaimRound,
        waits: bool,
    ) -> Result<Option<(Result<RoundOutcome, StoreError>, usize)>, DomainError> {
        let Some(_permit) = unless_busy(self.admitted().await, waits)? else {
            return Ok(None);
        };
        let ran = self.run(scope, round).await;
        let ended = match &ran {
            // The claim found these tasks under its scope, so they are in
            // its tenants.
            Ok(outcome) => self.end_unreadable(scope.rows(), &outcome.unreadable).await,
            Err(_) => 0,
        };
        Ok(Some((ran, ended)))
    }

    /// Ends the queued tasks a round could not read, each in a
    /// transaction of its own, and says how many it ended.
    ///
    /// Such a task can be taken by no claim. Left in its queue, it would
    /// stand before the other tasks in every round.
    async fn end_unreadable(&self, tenants: &AccessScope, unreadable: &[Uuid]) -> usize {
        let mut ended = 0;
        for task_id in unreadable {
            if !self.may_try_to_end(*task_id) {
                continue;
            }
            let store = Arc::clone(&self.store);
            let (tenants, task_id) = (tenants.clone(), *task_id);
            let clock = Arc::clone(&self.clock);
            let result = self
                .db
                .transaction(move |tx| {
                    Box::pin(async move {
                        store
                            .end_unreadable(tx, &tenants, task_id, clock.now())
                            .await
                            .map_err(DomainError::from)
                    })
                })
                .await;
            match result {
                Ok(()) => {
                    ended += 1;
                    tracing::error!(
                        %task_id,
                        "task-engine ended a queued task as failed: its stored payload cannot be read"
                    );
                }
                // Another node ended it, or it left the queue.
                Err(DomainError::LeaseLost) => {}
                Err(error) => {
                    tracing::warn!(%task_id, %error, "task-engine could not end a task it cannot read");
                }
            }
        }
        ended
    }

    /// Whether this node may try now to end an unreadable task: once per
    /// task in [`UNREADABLE_RETRY`], so that a task that cannot be ended
    /// costs no transaction and no log line in every round.
    fn may_try_to_end(&self, task_id: Uuid) -> bool {
        let now = Instant::now();
        let mut tried = self
            .unreadable_tried
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if tried
            .get(&task_id)
            .is_some_and(|at| now.duration_since(*at) < UNREADABLE_RETRY)
        {
            return false;
        }
        if tried.len() >= UNREADABLE_REMEMBERED {
            tried.retain(|_, at| now.duration_since(*at) < UNREADABLE_RETRY);
        }
        if tried.len() < UNREADABLE_REMEMBERED {
            tried.insert(task_id, now);
        }
        true
    }

    /// Claims up to `max_tasks` queued tasks, waiting up to `wait` for work.
    ///
    /// An empty answer means no work arrived in time.
    ///
    /// # Errors
    ///
    /// [`DomainError::ConcurrencyLimit`] when work exists but every task was
    /// passed over because a concurrency limit is reached; see
    /// [`DomainError`] for the rest.
    pub async fn claim(
        &self,
        ctx: &SecurityContext,
        request: ClaimRequest,
    ) -> Result<Claimed, DomainError> {
        self.requests.fetch_add(1, Ordering::Relaxed);
        let result = async {
            // The registry and the decision point are asked under a
            // permit: an unbounded number of claims must not reach them.
            let groups = {
                let _permit = self.admitted().await?;
                let queues = self.check(ctx, &request).await?;
                self.authorize(ctx, queues).await?
            };
            let worker_subject = ctx.subject_id();
            // No session is opened here: the round that takes the first
            // task opens it. A claim that takes nothing writes nothing.
            let mut session_id = request.session_id;
            let mut reopened = false;

            let max_wait = Duration::from_secs(u64::from(self.config.claim_max_wait_secs));
            let wait = request.wait.min(max_wait);
            let deadline = Instant::now() + wait;
            let poll = Duration::from_millis(u64::from(self.config.claim_poll_interval_ms.max(1)));
            let mut skipped_for_capacity = false;
            // Whether the claim came back before its time was over.
            let mut early = wait.is_zero();
            let mut parked: Option<Parked<'_>> = None;
            // Passes in a row that lost every task they chose to another claim.
            let mut races = 0_u32;
            // The signal that woke this claim, until the claim knows what
            // the signal was worth to it.
            let mut woken_by: Option<Arc<QueueSignal>> = None;
            // The signals of the queues of this claim, and of no other.
            let signals = self.signals_of(&groups);
            loop {
                // A node that stops gives out no more work: what it would
                // hand out now, it could not keep alive.
                if self.signals.stopping() {
                    early = true;
                    break;
                }
                // Armed before the look: a task that becomes ready while the
                // look or the round runs still wakes this claim.
                let stopped = self.signals.stopped();
                tokio::pin!(stopped);
                stopped.as_mut().enable();
                let mut ready: Vec<Pin<Box<Notified<'_>>>> = signals
                    .iter()
                    .flatten()
                    .map(|signal| Box::pin(signal.ready()))
                    .collect();
                for wait in &mut ready {
                    wait.as_mut().enable();
                }

                let generations: Vec<Vec<u64>> = signals
                    .iter()
                    .map(|group| group.iter().map(|signal| signal.generation()).collect())
                    .collect();
                let mut worth_a_round = false;
                let mut blocked = false;
                let mut lost_race = false;
                // How long the answers of this pass are still good: the
                // first of them that runs out is when the claim looks again.
                let mut look_again_in = self.ready.fresh_for();
                // The database gave a round up; no other claim won it.
                let mut given_up = false;
                let mut session_over = false;
                // The node gave a waiting claim no permit for this pass.
                let mut busy = false;
                // The queues of one decision are claimed together, under
                // the scope of that decision.
                for ((scopes, queues), (signals, generations)) in
                    groups.iter().zip(signals.iter().zip(&generations))
                {
                    let scope = scopes.tasks();
                    // A claim that already waits is not refused when the
                    // node has no free permit: it keeps its place and
                    // looks again later. Only a claim that just came in
                    // gets `429`.
                    let waits = parked.is_some();
                    // The look takes a permit only when it reads the
                    // database; an answer from memory costs none.
                    let looked = self.look(scope, queues, signals, generations).await;
                    let Some((seen, good_for)) = unless_busy(looked, waits)? else {
                        busy = true;
                        break;
                    };
                    look_again_in = look_again_in.min(good_for);
                    if !seen.contains(&Readiness::Ready) {
                        blocked |= seen.contains(&Readiness::Blocked);
                        continue;
                    }
                    worth_a_round = true;
                    let round = self.round(scope, queues, &request, worker_subject, session_id);
                    let attempt = self.attempt(scopes, round, waits).await?;
                    let Some((ran, ended)) = attempt else {
                        busy = true;
                        break;
                    };
                    match ran {
                        Ok(outcome) => {
                            self.remember(scope, &outcome);
                            skipped_for_capacity |= outcome.skipped_for_capacity;
                            if !outcome.won.is_empty() {
                                // The claim holds all it asked for, and the
                                // queues may have more: the next parked
                                // claim is woken (DESIGN §3.2).
                                let full = u32::try_from(outcome.won.len())
                                    .is_ok_and(|won| won >= request.max_tasks);
                                if full {
                                    for signal in signals {
                                        signal.more();
                                    }
                                }
                                return Ok(self.answer(ctx, queues, outcome).await);
                            }
                            crate::telemetry::claim_fruitless();
                            // Tasks nobody could read stood before the
                            // rest of the queue, and are gone now.
                            let found = if ended > 0 { None } else { found_by(&outcome) };
                            let Some(found) = found else {
                                // Another claim took what this round chose.
                                // More may be queued behind it, so the index
                                // keeps its answer and the round runs again.
                                lost_race = true;
                                given_up |= outcome.given_up;
                                continue;
                            };
                            // Nothing was there to take: say so in the index,
                            // so the next claim does not run the same round.
                            for ((queue, was), generation) in
                                queues.iter().zip(&seen).zip(generations)
                            {
                                if *was == Readiness::Ready {
                                    self.ready.note(queue.uuid, scope, found, *generation);
                                }
                            }
                        }
                        Err(StoreError::SessionExpired) if !reopened => {
                            // The session the worker named is over: nothing
                            // was taken. Try once more, with a new session.
                            session_over = true;
                            break;
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
                if session_over {
                    session_id = None;
                    reopened = true;
                    continue;
                }
                if busy {
                    // Whether the task of the signal was for this claim is
                    // not known, so the signal is not passed on: the next
                    // look of any claim of the queue finds the task.
                    woken_by = None;
                    crate::telemetry::claim_idle("busy");
                }
                if lost_race {
                    // Another claim took the task: the wake-up did its work.
                    woken_by = None;
                    if races < LOST_RACE_ROUNDS {
                        races += 1;
                        // Claims that lost to each other must not meet again
                        // at once: each waits a short time of its own,
                        // longer after each loss.
                        tokio::time::sleep(self.race_pause(races)).await;
                        continue;
                    }
                    // Too many claims want the same few tasks: this one
                    // goes on as if it found nothing, and the index is left
                    // as it is.
                    races = 0;
                    if Instant::now() >= deadline {
                        break;
                    }
                    if !given_up {
                        tokio::task::yield_now().await;
                        continue;
                    }
                    // Nobody took a task: the database keeps giving the
                    // round up. More rounds would only add to its load, so
                    // the claim parks and looks again at its next wake-up.
                }
                if !worth_a_round && blocked {
                    skipped_for_capacity = true;
                    crate::telemetry::claim_idle("blocked");
                }
                // A signal woke this claim and the claim found nothing it
                // may take: the task is for another worker. The next parked
                // claim is woken in its place. Not at a limit: no claim can
                // take a task there.
                if let Some(signal) = woken_by.take()
                    && !blocked
                {
                    signal.pass_on();
                }
                let now = Instant::now();
                if now >= deadline {
                    if !worth_a_round && wait.is_zero() {
                        crate::telemetry::claim_idle("empty");
                    }
                    break;
                }
                if parked.is_none() {
                    let most = usize::try_from(self.config.claim_parked_max).unwrap_or(usize::MAX);
                    if self.parked.fetch_add(1, Ordering::SeqCst) >= most {
                        self.parked.fetch_sub(1, Ordering::SeqCst);
                        crate::telemetry::claim_idle("over_cap");
                        early = true;
                        break;
                    }
                    // One subject holds only its share of the places.
                    let Some(share) = self.parked_by.take(worker_subject) else {
                        self.parked.fetch_sub(1, Ordering::SeqCst);
                        crate::telemetry::claim_idle("over_subject_cap");
                        early = true;
                        break;
                    };
                    parked = Some(Parked(&self.parked, share));
                    crate::telemetry::claim_idle("parked");
                }
                // Parked: no connection and no transaction is held.
                // Parked until the first answer it was given runs out, and a
                // little more of its own. Not a whole interval from now:
                // the answer may be one that another claim read some time
                // ago, and a task made ready on another node would then
                // wait for up to two intervals.
                let nap = (look_again_in + self.spread(poll)).min(deadline - now);
                let any_ready = std::future::poll_fn(|cx| {
                    match ready
                        .iter_mut()
                        .position(|wait| wait.as_mut().poll(cx).is_ready())
                    {
                        Some(which) => Poll::Ready(which),
                        None => Poll::Pending,
                    }
                });
                tokio::select! {
                    which = any_ready => {
                        woken_by = signals.iter().flatten().nth(which).cloned();
                    }
                    () = &mut stopped => {}
                    () = tokio::time::sleep(nap) => {}
                }
            }
            drop(parked);
            if skipped_for_capacity {
                return Err(DomainError::ConcurrencyLimit {
                    retry_after_secs: self.config.queue_depth.retry_after_secs,
                });
            }
            Ok(Claimed {
                session_id: None,
                domain: DomainId(DEFAULT_DOMAIN.to_owned()),
                heartbeat_interval: None,
                claims: Vec::new(),
                // A claim that waited its time may claim again at once: it
                // parks again. One that did not wait is told when to return.
                retry_after: early.then(|| self.retry_after()).flatten(),
            })
        }
        .await;
        crate::telemetry::claimed(&result);
        result
    }

    /// What the claims of this node cost the database so far.
    #[must_use]
    pub fn load(&self) -> ClaimLoad {
        ClaimLoad {
            requests: self.requests.load(Ordering::Relaxed),
            probes: self.probes.load(Ordering::Relaxed),
            rounds: self.rounds.load(Ordering::Relaxed),
            parked: self.parked.load(Ordering::SeqCst),
        }
    }

    /// The node stops: claims that wait come back empty, and later claims
    /// take nothing. Workers go on with what they hold and claim from
    /// another node.
    pub fn stop_taking_claims(&self) {
        self.signals.stop();
    }

    /// Checks the request and resolves its queues, in request order.
    async fn check(
        &self,
        ctx: &SecurityContext,
        request: &ClaimRequest,
    ) -> Result<Vec<Arc<QueueSettings>>, DomainError> {
        if !valid_worker_id(&request.worker_id) {
            return Err(DomainError::invalid(
                "worker_id",
                format!(
                    "must be 1 to {WORKER_ID_MAX_CHARS} characters of A-Z, a-z, 0-9, `.`, `_`, `:`, `-`"
                ),
            ));
        }
        if request.max_tasks == 0 || request.max_tasks > self.config.claim_max_batch {
            return Err(DomainError::invalid(
                "max_tasks",
                format!("must be between 1 and {}", self.config.claim_max_batch),
            ));
        }
        if let Some(domain) = &request.domain
            && domain.as_str() != DEFAULT_DOMAIN
        {
            return Err(DomainError::invalid_with(
                "domain",
                "the queues are not in this task domain",
                task_engine_sdk::Reason::TaskDomainMismatch.as_str(),
            ));
        }
        // The list comes from the caller with no bound of its own, and this
        // runs before the decision point is asked: the walk stops at the
        // first name over the limit, so it never compares a name with more
        // than `most` others.
        let most = usize::try_from(self.config.claim_max_queues).unwrap_or(usize::MAX);
        let too_many =
            || DomainError::invalid("queues", format!("must name between 1 and {most} queues"));
        let mut names: Vec<&str> = Vec::new();
        for name in &request.queues {
            if names.contains(&name.as_str()) {
                continue;
            }
            if names.len() >= most {
                return Err(too_many());
            }
            names.push(name);
        }
        if names.is_empty() {
            return Err(too_many());
        }
        let mut queues = Vec::with_capacity(names.len());
        for name in names {
            let queue = self
                .catalog
                .queue(ctx, name)
                .await
                .map_err(|error| match error {
                    CatalogError::Unavailable(_) => {
                        DomainError::Unavailable("the types registry".to_owned())
                    }
                    CatalogError::Unknown { .. } => DomainError::invalid_with(
                        "queues",
                        format!("unknown queue {name}"),
                        reason::UNKNOWN_QUEUE,
                    ),
                    CatalogError::Refused { error, .. } => DomainError::invalid(
                        "queues",
                        format!(
                            "the queue {name} cannot be used: {}: {}",
                            error.setting, error.problem
                        ),
                    ),
                })?;
            if queue.kind == QueueKind::DeadLetter {
                return Err(DomainError::invalid(
                    "queues",
                    format!("{name} is a dead-letter queue; its tasks are never dispatched"),
                ));
            }
            queues.push(queue);
        }
        Ok(queues)
    }

    /// Asks the decision point for each queue of the claim, and puts the
    /// queues that got the same answer together.
    ///
    /// The queue is part of every question, so a policy can let a worker
    /// claim from some queues only (PRD §5.11, ADR-0016): a worker allowed
    /// to claim only queue Q never gets a task from another queue. One
    /// refused queue refuses the claim; the worker asked for work it may
    /// not take.
    async fn authorize(
        &self,
        ctx: &SecurityContext,
        queues: Vec<Arc<QueueSettings>>,
    ) -> Result<Vec<QueueGroup>, DomainError> {
        let mut groups: Vec<QueueGroup> = Vec::new();
        for queue in queues {
            let answer = self
                .authorizer
                .tasks(ctx, TaskAction::Claim, Some(&queue.id))
                .await?;
            // A policy may limit the tasks a worker takes by their type,
            // creator or owner as well: the answer goes into the read that
            // chooses the tasks and into the update that takes each.
            // Each read of a claim is of one queue, so a limit on the
            // queue is decided here: queues with the same answer but for
            // that limit are read as one.
            let scope = super::bound(self.catalog.as_ref(), ctx, answer)
                .await?
                .in_queue(queue.uuid);
            match groups.iter_mut().find(|(held, _)| *held == scope) {
                Some((_, together)) => together.push(queue),
                None => groups.push((scope, vec![queue])),
            }
        }
        Ok(groups)
    }

    /// What the index says about each queue, in order; it asks the database
    /// for a queue it has no fresh answer for, once for all claims that
    /// arrive together.
    async fn look(
        &self,
        scope: &AccessScope,
        queues: &[Arc<QueueSettings>],
        signals: &[Arc<QueueSignal>],
        generations: &[u64],
    ) -> Result<(Vec<Readiness>, Duration), DomainError> {
        let fresh = self.ready.fresh_for();
        let mut good_for = fresh;
        let mut seen = Vec::with_capacity(queues.len());
        for ((queue, signal), generation) in queues.iter().zip(signals).zip(generations) {
            if let Some((known, left)) = self.ready.looked(queue.uuid, scope, *generation) {
                seen.push(known);
                good_for = good_for.min(left);
                continue;
            }
            // First the queue as a whole, which all scopes share: a queue
            // without a queued task is empty for every scope, and that
            // costs one read per queue and interval, however many scopes
            // wait on it. Only a queue that has work is read per scope.
            let (has_work, left) = self.queue_has_work(queue.uuid, signal).await?;
            if !has_work {
                seen.push(Readiness::Empty);
                good_for = good_for.min(left);
                continue;
            }
            // A worker that sees every tenant was just answered: the read
            // of the whole queue is the read of its scope.
            if *scope == engine_scope(EngineScopeReason::Dispatch) {
                self.ready
                    .note(queue.uuid, scope, Readiness::Ready, *generation);
                seen.push(Readiness::Ready);
                continue;
            }
            // A policy that covers no task has no task to find.
            if scope.is_deny_all() {
                seen.push(Readiness::Empty);
                continue;
            }
            // The database is asked: that needs a permit. It is taken
            // before the turn of this claim, so that a busy node costs
            // each claim one wait and not one for every claim before it.
            let _permit = self.admitted().await?;
            let gate = self.ready.gate(queue.uuid, scope);
            let _one_reader = gate.lock().await;
            // Another claim may have read it while this one waited.
            let generation = signal.generation();
            if let Some((known, left)) = self.ready.looked(queue.uuid, scope, generation) {
                seen.push(known);
                good_for = good_for.min(left);
                continue;
            }
            let conn = self.db.conn()?;
            self.probes.fetch_add(1, Ordering::Relaxed);
            let found = if self.store.has_queued(&conn, scope, queue.uuid).await? {
                Readiness::Ready
            } else {
                Readiness::Empty
            };
            self.ready.note(queue.uuid, scope, found, generation);
            seen.push(found);
        }
        Ok((seen, good_for))
    }

    /// Whether the queue holds a queued task of any tenant, and how long
    /// that answer is good: from the answer the index keeps for the queue
    /// as a whole or, when that is unknown or too old, from one read that
    /// all claims of the queue share.
    ///
    /// The read runs under the scope of the engine and not of the caller.
    /// Its answer is never given to the caller as such: a claim that sees
    /// none of the tasks is answered the same way whether the queue is
    /// empty or not.
    async fn queue_has_work(
        &self,
        queue_id: Uuid,
        signal: &QueueSignal,
    ) -> Result<(bool, Duration), DomainError> {
        if let Some(known) = self.ready.queue_looked(queue_id, signal.generation()) {
            return Ok(known);
        }
        let gate = self.ready.queue_gate(queue_id);
        // All claims of the queue meet at this gate, of every scope. While
        // another claim reads, this one waits for that answer without a
        // permit: thousands of claims that wake together must not take
        // the permits of the node to wait for one read.
        if gate.try_lock().is_err() {
            drop(gate.lock().await);
            if let Some(known) = self.ready.queue_looked(queue_id, signal.generation()) {
                return Ok(known);
            }
            // That read failed, or a signal came after it: this claim
            // reads for itself, as if it had come first.
        }
        // The permit before the turn at the gate, so that a busy node
        // costs each claim one wait and not one for every claim before it.
        let _permit = self.admitted().await?;
        let _one_reader = gate.lock().await;
        // Another claim may have read it while this one waited.
        let generation = signal.generation();
        if let Some(known) = self.ready.queue_looked(queue_id, generation) {
            return Ok(known);
        }
        let conn = self.db.conn()?;
        self.probes.fetch_add(1, Ordering::Relaxed);
        let everyone = engine_scope(EngineScopeReason::Dispatch);
        let has_work = self.store.has_queued(&conn, &everyone, queue_id).await?;
        self.ready.note_queue(queue_id, has_work, generation);
        Ok((has_work, self.ready.fresh_for()))
    }

    /// Up to 20% of the poll interval, different for every claim, so that
    /// the parked claims of a node do not all look again at one moment:
    /// the first reads the database, the others find its answer.
    fn spread(&self, poll: Duration) -> Duration {
        let most = u64::try_from(poll.as_micros().div_euclid(5)).unwrap_or(u64::MAX);
        let turn = u64::try_from(self.rotation.fetch_add(1, Ordering::Relaxed)).unwrap_or(0);
        Duration::from_micros(turn.wrapping_mul(7_919) % most.saturating_add(1))
    }

    /// When a worker that got nothing without waiting should come back:
    /// the configured time, 20% more or less, so a fleet does not return
    /// in one wave.
    fn retry_after(&self) -> Option<Duration> {
        let base = u64::from(self.config.claim_idle_retry_after_secs) * 1_000;
        if base == 0 {
            return None;
        }
        let spread = base.saturating_mul(2).div_euclid(5);
        let turn = u64::try_from(self.rotation.fetch_add(1, Ordering::Relaxed)).unwrap_or(0);
        // A cheap spread over the window: the claims of one node are
        // spaced evenly through it.
        let offset = turn.wrapping_mul(7_919) % (spread + 1);
        Some(Duration::from_millis(base - spread.div_euclid(2) + offset))
    }

    /// How long a claim waits before it tries again after another claim
    /// took every task it chose: up to 2 ms after the first loss, doubling
    /// to at most 32 ms, and different for every claim of the node.
    fn race_pause(&self, races: u32) -> Duration {
        let most_micros = 1_000_u64 << races.min(5);
        let turn = u64::try_from(self.rotation.fetch_add(1, Ordering::Relaxed)).unwrap_or(0);
        Duration::from_micros(turn.wrapping_mul(7_919) % (most_micros + 1))
    }

    fn round(
        &self,
        scope: &AccessScope,
        queues: &[Arc<QueueSettings>],
        request: &ClaimRequest,
        worker_subject: Uuid,
        session_id: Option<Uuid>,
    ) -> ClaimRound {
        let plans: Vec<QueuePlan> = queues
            .iter()
            .map(|queue| QueuePlan {
                queue_id: queue.uuid,
                order: queue.order,
                global_limit: u64::from(queue.global_concurrency_limit.unwrap_or(0)),
                tenant_limit: u64::from(queue.per_tenant_concurrency_limit.unwrap_or(0)),
            })
            .collect();
        let start = self.rotation.fetch_add(1, Ordering::Relaxed);
        // The turn of the tenants is kept per scope: a worker that sees
        // one tenant must not move the turn of a worker that sees many.
        let tenant_cursors = queues
            .iter()
            .filter(|queue| queue.order != QueueOrder::Fifo)
            .filter_map(|queue| Some((queue.uuid, self.ready.served(queue.uuid, scope)?)))
            .collect();
        ClaimRound {
            queues: rotate(&plans, start),
            want: request.max_tasks,
            worker_subject,
            worker_id: request.worker_id.clone(),
            session_id,
            session_lease_secs: self.config.default_lease_duration_secs,
            default_assignment_secs: self.config.default_assignment_timeout_secs,
            budgets: Budgets {
                page: self.config.claim_scan_limit,
                rows_max: self.config.claim_scan_rows_max,
                probes_max: self.config.claim_candidate_budget,
                counter_shards: self.config.counter_shards,
            },
            tenant_cursors,
            now: self.clock.now(),
        }
    }

    async fn run(&self, scope: &TaskScopes, round: ClaimRound) -> Result<RoundOutcome, StoreError> {
        self.rounds.fetch_add(1, Ordering::Relaxed);
        let store = Arc::clone(&self.store);
        let scope = scope.clone();
        let result = self
            .db
            .transaction_with_config(claim_tx(self.db.db().db_engine()), move |tx| {
                Box::pin(async move {
                    // An error of the round rolls the transaction back.
                    store
                        .claim_once(tx, &scope, &round)
                        .await
                        .map_err(DomainError::from)
                })
            })
            .await;
        match result {
            Ok(outcome) => Ok(outcome),
            // The database gave the round up for another writer (a
            // deadlock, a busy `SQLite`). Nothing was taken. For a claim
            // that is a lost race (ADR-0008 step 6): the claim runs the
            // round again after its pause, as often as for any lost race,
            // and the worker gets no error.
            Err(DomainError::Contention) => {
                crate::telemetry::contention_retry();
                Ok(RoundOutcome {
                    lost_races: 1,
                    given_up: true,
                    ..RoundOutcome::default()
                })
            }
            Err(error) => Err(round_failure(error)),
        }
    }

    /// Keeps the turn of the tenants the round ended at, for the next
    /// claim of the same scope.
    fn remember(&self, scope: &AccessScope, outcome: &RoundOutcome) {
        for (queue, tenant) in &outcome.tenant_cursors {
            self.ready.serve(*queue, scope, *tenant);
        }
    }

    /// The answer for a round that took tasks.
    ///
    /// The round is committed when this runs: the tasks are claimed and
    /// their lease tokens exist only in `outcome`. Nothing here may fail, or
    /// the worker would never learn what it holds and the tasks would stay
    /// claimed until a deadline ends them (ADR-0008).
    async fn answer(
        &self,
        ctx: &SecurityContext,
        queues: &[Arc<QueueSettings>],
        outcome: RoundOutcome,
    ) -> Claimed {
        let domain = DomainId(DEFAULT_DOMAIN.to_owned());
        // A round that took a task has a session.
        let session_id = outcome.session_id.unwrap_or_else(Uuid::nil);
        let deadline = outcome.lease_until.unwrap_or_else(OffsetDateTime::now_utc);
        let outcome_lease_secs = outcome.lease_secs;
        let mut claims = Vec::with_capacity(outcome.won.len());
        let mut resolved_waits = outcome.resolved_waits;
        for record in outcome.won {
            let lease = Lease {
                task_id: record.id,
                domain: domain.clone(),
                session_id,
                lease_token: record.lease_token.unwrap_or_else(Uuid::nil),
                lease_epoch: record.lease_epoch,
                attempt: record.attempt,
                deadline,
                lost: CancellationToken::new(),
            };
            let resolved_waits = resolved_waits.remove(&record.id).unwrap_or_default();
            let task = self.shown(ctx, queues, record).await;
            claims.push(Claim {
                task,
                lease,
                resolved_waits,
            });
        }
        Claimed {
            session_id: Some(session_id),
            domain,
            // A round that took a task says the lease of its session.
            heartbeat_interval: Some(heartbeat_interval(
                outcome_lease_secs.unwrap_or(self.config.default_lease_duration_secs),
            )),
            claims,
            retry_after: None,
        }
    }

    /// The task as the worker sees it. The name of its type is looked up
    /// for display only; when the registry cannot give it, the UUID of the
    /// type stands in, because the claim is already committed.
    async fn shown(
        &self,
        ctx: &SecurityContext,
        queues: &[Arc<QueueSettings>],
        record: TaskRecord,
    ) -> task_engine_sdk::Task {
        let queue = queues
            .iter()
            .find(|queue| queue.uuid == record.queue_id)
            .map_or_else(|| record.queue_id.to_string(), |queue| queue.id.clone());
        let task_type = match self.catalog.task_type_name(ctx, record.type_id).await {
            Ok(name) => name,
            Err(error) => {
                if let CatalogError::Unavailable(cause) = &error {
                    tracing::warn!(
                        task_id = %record.id,
                        type_id = %record.type_id,
                        %cause,
                        "the types registry gave no name for a claimed task; its type is shown by id"
                    );
                }
                record.type_id.to_string()
            }
        };
        record.into_task(task_type, queue)
    }
}

#[cfg(test)]
#[path = "claim_tests.rs"]
mod claim_tests;
