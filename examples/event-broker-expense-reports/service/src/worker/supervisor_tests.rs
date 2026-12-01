use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use event_broker_sdk::{
    ConsumerGroupId, ConsumerRuntimeEvent, ConsumerRuntimeListener, EventBrokerError,
    SubscriptionId,
};
use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use toolkit::Healthcheck;
use toolkit_taskward::TaskSet;
use uuid::{Uuid, uuid};

use super::{ConsumerSupervisor, HeldConsumer, TenantConsumerStart};
use crate::worker::readiness::readiness_tests::logged;
use crate::worker::{ReplicaId, TenantWatch, WorkerReadiness, WorkerWiringError};

const TENANT: Uuid = uuid!("a0000000-0000-4000-8000-000000000001");
const GROUP: ConsumerGroupId = ConsumerGroupId(uuid!("6a000000-0000-4000-8000-000000000001"));
const SUBSCRIPTION: SubscriptionId = SubscriptionId(uuid!("5a000000-0000-4000-8000-000000000001"));
const REPLICA: &str = "reports-worker-0";

/// How long a test waits for a stopped supervisor to end and its consumer to
/// stop. On the paused clock a worker that observes its cancel ends without
/// the clock moving; one that sees it only after a wait ends after the clock
/// moved, and one that never sees it lets this wait run out.
const BOUND: Duration = Duration::from_secs(5);

/// What one start of the fake consumer does.
#[derive(Clone, Copy)]
enum Outcome {
    /// The start fails.
    Fail,
    /// The consumer joins its group inside `start`, before the supervisor
    /// begins to wait for the join.
    JoinAtOnce,
    /// The consumer joins this long after `start` returned, from another
    /// task, as a real consumer's slot does.
    JoinAfter(Duration),
    /// The consumer starts and never joins.
    NeverJoin,
    /// The consumer does not join before its stop; its stop takes 2 s, and
    /// its first JOIN is answered 1 s into the stop, as a real consumer's slot
    /// whose JOIN was in flight when the stop began.
    JoinWhileStopped,
    /// The start takes this long, then the consumer never joins.
    StartTaking(Duration),
}

/// A started fake consumer: what its stop does.
enum FakeRunning {
    /// The stop returns at once.
    Plain,
    /// The stop takes 2 s, and the consumer joins 1 s into it.
    JoinsWhileStopped,
}

/// A tenant consumer that records each start and stop with the paused clock's
/// time since the test began, and the watch each start was given, and joins as
/// its script says. A start past the end of the script never joins.
struct FakeConsumers {
    began: Instant,
    outcomes: Mutex<VecDeque<Outcome>>,
    calls: Arc<Mutex<Vec<String>>>,
    watches: Arc<Mutex<Vec<Arc<TenantWatch>>>>,
    readiness: Arc<WorkerReadiness>,
}

impl FakeConsumers {
    fn record(&self, call: &str) {
        let at = self.began.elapsed().as_millis();
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("{call}@{at}ms"));
    }

    async fn join(readiness: &Arc<WorkerReadiness>) {
        let event = ConsumerRuntimeEvent::SubscriptionStarted {
            consumer_group: GROUP,
            subscription: SUBSCRIPTION,
            assigned: Vec::new(),
        };
        readiness
            .listener(TENANT, GROUP)
            .on_consumer_event(&event)
            .await
            .unwrap_or_else(|error| panic!("the listener takes {event:?}: {error}"));
    }
}

#[async_trait]
impl TenantConsumerStart for FakeConsumers {
    type Running = FakeRunning;

    async fn start(&self, watch: Arc<TenantWatch>) -> Result<FakeRunning, WorkerWiringError> {
        self.record("start");
        self.watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(watch);
        let outcome = self
            .outcomes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or(Outcome::NeverJoin);
        match outcome {
            Outcome::Fail => Err(WorkerWiringError::Consumer {
                tenant: TENANT,
                source: Box::new(EventBrokerError::Internal(
                    "the test broker refused the consumer".to_owned(),
                )),
            }),
            Outcome::JoinAtOnce => {
                Self::join(&self.readiness).await;
                Ok(FakeRunning::Plain)
            }
            Outcome::JoinAfter(delay) => {
                let readiness = Arc::clone(&self.readiness);
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    Self::join(&readiness).await;
                });
                Ok(FakeRunning::Plain)
            }
            Outcome::NeverJoin => Ok(FakeRunning::Plain),
            Outcome::JoinWhileStopped => Ok(FakeRunning::JoinsWhileStopped),
            Outcome::StartTaking(took) => {
                tokio::time::sleep(took).await;
                Ok(FakeRunning::Plain)
            }
        }
    }

    async fn stop(&self, running: FakeRunning) {
        self.record("stop");
        if let FakeRunning::JoinsWhileStopped = running {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Self::join(&self.readiness).await;
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

/// A running supervisor of tenant [`TENANT`]'s fake consumer, spawned into
/// `tasks` as the worker's start spawns one, the consumer it holds, the
/// calls the fake records, the watch of each start, and the readiness of a
/// worker whose only tenant is [`TENANT`].
struct Supervised {
    tasks: TaskSet,
    held: HeldConsumer<FakeConsumers>,
    calls: Arc<Mutex<Vec<String>>>,
    watches: Arc<Mutex<Vec<Arc<TenantWatch>>>>,
    readiness: Arc<WorkerReadiness>,
}

/// [`Supervised`] with a fake consumer whose starts go as `outcomes` say.
fn supervised(outcomes: &[Outcome]) -> Supervised {
    // Installs the subscriber before the first line is logged.
    logged();
    let replica = ReplicaId::try_new(REPLICA.to_owned())
        .unwrap_or_else(|error| panic!("a replica id: {error}"));
    let readiness = Arc::new(WorkerReadiness::new(replica, vec![TENANT]));
    let calls = Arc::new(Mutex::new(Vec::new()));
    let watches = Arc::new(Mutex::new(Vec::new()));
    let starter = FakeConsumers {
        began: Instant::now(),
        outcomes: Mutex::new(outcomes.iter().copied().collect()),
        calls: Arc::clone(&calls),
        watches: Arc::clone(&watches),
        readiness: Arc::clone(&readiness),
    };
    let supervisor = ConsumerSupervisor::new(Arc::new(starter), Arc::clone(&readiness), TENANT);
    let cancel = CancellationToken::new();
    let mut tasks = TaskSet::new(cancel.clone());
    let held = supervisor.spawn(&mut tasks, cancel.child_token());
    Supervised {
        tasks,
        held,
        calls,
        watches,
        readiness,
    }
}

/// Hands 8 `SubscriptionRejoining` events, as a consumer's slot emits one
/// per re-join attempt, to the watch of the latest start.
async fn rejoin_eight_times(watches: &Mutex<Vec<Arc<TenantWatch>>>) {
    let latest = watches
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .last()
        .cloned()
        .unwrap_or_else(|| panic!("no start was given a watch"));
    let event = ConsumerRuntimeEvent::SubscriptionRejoining {
        consumer_group: GROUP,
        previous_subscription: SUBSCRIPTION,
    };
    for _ in 0..8 {
        latest
            .on_consumer_event(&event)
            .await
            .unwrap_or_else(|error| panic!("the watch takes {event:?}: {error}"));
    }
}

/// Stops the supervisor in the order the running worker does: ends its
/// worker, then stops the consumer it holds. The paused time that took, or
/// `None` when it did not end within [`BOUND`].
async fn stop(tasks: TaskSet, held: HeldConsumer<FakeConsumers>) -> Option<Duration> {
    let stopping = Instant::now();
    let stopped = tokio::time::timeout(BOUND, async {
        tasks.shutdown().await;
        held.stop().await;
    })
    .await;
    stopped.ok().map(|()| stopping.elapsed())
}

fn recorded(calls: &Mutex<Vec<String>>) -> Vec<String> {
    calls.lock().unwrap_or_else(PoisonError::into_inner).clone()
}

async fn health(readiness: &WorkerReadiness) -> Value {
    serde_json::to_value(readiness.check().await)
        .unwrap_or_else(|error| panic!("the result serializes: {error}"))
}

fn unhealthy() -> Value {
    json!({
        "status": "unhealthy",
        "message": "waiting for every tenant consumer to join",
    })
}

fn restarting_line() -> Value {
    json!({
        "level": "WARN",
        "message": "worker consumer did not join its group in time; restarting it",
        "replica": REPLICA,
        "tenant": TENANT.to_string(),
        "bound_ms": 20000,
    })
}

fn cannot_rejoin_line() -> Value {
    json!({
        "level": "WARN",
        "message": "worker consumer cannot re-join its group; restarting it",
        "replica": REPLICA,
        "tenant": TENANT.to_string(),
        "attempts": 8,
    })
}

fn not_started_line(attempt: u32, retry_in_ms: u64) -> Value {
    json!({
        "level": "WARN",
        "message": "worker consumer did not start; trying again",
        "replica": REPLICA,
        "tenant": TENANT.to_string(),
        "attempt": attempt,
        "retry_in_ms": retry_in_ms,
        "error": format!(
            "the consumer of tenant {TENANT} did not start: \
             internal: the test broker refused the consumer"
        ),
    })
}

fn joined_line() -> Value {
    json!({
        "level": "INFO",
        "message": "worker joined its group",
        "replica": REPLICA,
        "tenant": TENANT.to_string(),
        "group": GROUP.to_string(),
        "partitions": "",
    })
}

fn ready_line() -> Value {
    json!({
        "level": "INFO",
        "message": "worker ready: every tenant consumer joined",
        "replica": REPLICA,
        "tenants": TENANT.to_string(),
    })
}

/// The line the task set logs once the supervisor's worker ended.
fn worker_stopped_line() -> Value {
    json!({
        "level": "DEBUG",
        "message": "task stopped",
        "name": format!("reports-worker-consumer-{TENANT}"),
    })
}

#[tokio::test(start_paused = true)]
async fn a_consumer_that_joins_in_time_is_started_once_and_kept() {
    let Supervised {
        tasks,
        held,
        calls,
        readiness,
        ..
    } = supervised(&[Outcome::JoinAtOnce]);

    tokio::time::sleep(Duration::from_secs(60)).await;
    let at_sixty = (recorded(&calls), health(&readiness).await, logged());
    let stopped = stop(tasks, held).await;

    assert_eq!(
        (at_sixty, recorded(&calls), stopped),
        (
            (
                vec!["start@0ms".to_owned()],
                json!({ "status": "healthy", "message": null }),
                vec![joined_line(), ready_line()],
            ),
            vec!["start@0ms".to_owned(), "stop@60000ms".to_owned()],
            Some(Duration::ZERO),
        )
    );
}

#[tokio::test(start_paused = true)]
async fn a_consumer_that_does_not_join_within_twenty_seconds_is_started_again() {
    let Supervised {
        tasks,
        held,
        calls,
        readiness,
        ..
    } = supervised(&[]);

    tokio::time::sleep(Duration::from_secs(50)).await;
    let at_fifty = (recorded(&calls), health(&readiness).await, logged());
    let stopped = stop(tasks, held).await;

    assert_eq!(
        (at_fifty, recorded(&calls), stopped),
        (
            (
                vec![
                    "start@0ms".to_owned(),
                    "stop@20000ms".to_owned(),
                    "start@21000ms".to_owned(),
                    "stop@41000ms".to_owned(),
                    "start@43000ms".to_owned(),
                ],
                unhealthy(),
                vec![restarting_line(), restarting_line()],
            ),
            vec![
                "start@0ms".to_owned(),
                "stop@20000ms".to_owned(),
                "start@21000ms".to_owned(),
                "stop@41000ms".to_owned(),
                "start@43000ms".to_owned(),
                "stop@50000ms".to_owned(),
            ],
            Some(Duration::ZERO),
        )
    );
}

#[tokio::test(start_paused = true)]
async fn a_consumer_start_that_fails_is_tried_again_after_the_backoff() {
    let Supervised {
        tasks,
        held,
        calls,
        readiness,
        ..
    } = supervised(&[
        Outcome::Fail,
        Outcome::Fail,
        Outcome::JoinAfter(Duration::from_secs(5)),
    ]);

    tokio::time::sleep(Duration::from_secs(30)).await;
    let at_thirty = (recorded(&calls), health(&readiness).await, logged());
    let stopped = stop(tasks, held).await;

    assert_eq!(
        (at_thirty, recorded(&calls), stopped),
        (
            (
                vec![
                    "start@0ms".to_owned(),
                    "start@1000ms".to_owned(),
                    "start@3000ms".to_owned(),
                ],
                json!({ "status": "healthy", "message": null }),
                vec![
                    not_started_line(1, 1000),
                    not_started_line(2, 2000),
                    joined_line(),
                    ready_line(),
                ],
            ),
            vec![
                "start@0ms".to_owned(),
                "start@1000ms".to_owned(),
                "start@3000ms".to_owned(),
                "stop@30000ms".to_owned(),
            ],
            Some(Duration::ZERO),
        )
    );
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_supervisor_stops_its_consumer_and_starts_no_other() {
    // Stopped while it waits for the join: the worker ends at once and the
    // consumer it holds is stopped, without the paused clock moving.
    let Supervised {
        tasks,
        held,
        calls: waiting_calls,
        ..
    } = supervised(&[Outcome::NeverJoin]);
    tokio::time::sleep(Duration::from_secs(5)).await;
    let waiting_stopped = stop(tasks, held).await;
    let waiting_case = (recorded(&waiting_calls), waiting_stopped, logged());

    // Stopped during the 1 s wait after a failed start: the wait is cut
    // short, nothing is stopped, and no second start follows. Its lines
    // follow the first case's on this thread.
    let Supervised {
        tasks,
        held,
        calls: backing_off_calls,
        ..
    } = supervised(&[Outcome::Fail]);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let backing_off_stopped = stop(tasks, held).await;
    tokio::time::sleep(Duration::from_secs(5)).await;
    let backing_off_case = (recorded(&backing_off_calls), backing_off_stopped, logged());

    assert_eq!(
        (waiting_case, backing_off_case),
        (
            (
                vec!["start@0ms".to_owned(), "stop@5000ms".to_owned()],
                Some(Duration::ZERO),
                vec![worker_stopped_line()],
            ),
            (
                vec!["start@0ms".to_owned()],
                Some(Duration::ZERO),
                vec![
                    worker_stopped_line(),
                    not_started_line(1, 1000),
                    worker_stopped_line(),
                ],
            ),
        )
    );
}

#[tokio::test(start_paused = true)]
async fn a_join_that_lands_while_a_restart_stops_the_consumer_is_forgotten() {
    let Supervised {
        tasks,
        held,
        calls,
        readiness,
        ..
    } = supervised(&[Outcome::JoinWhileStopped]);

    tokio::time::sleep(Duration::from_secs(30)).await;
    let at_thirty = (
        recorded(&calls),
        readiness.has_joined(TENANT),
        health(&readiness).await,
    );
    tokio::time::sleep(Duration::from_secs(20)).await;
    let at_fifty = (
        recorded(&calls),
        readiness.has_joined(TENANT),
        health(&readiness).await,
        logged(),
    );
    let stopped = stop(tasks, held).await;

    assert_eq!(
        (at_thirty, at_fifty, recorded(&calls), stopped),
        (
            (
                vec![
                    "start@0ms".to_owned(),
                    "stop@20000ms".to_owned(),
                    "start@23000ms".to_owned(),
                ],
                false,
                unhealthy(),
            ),
            (
                vec![
                    "start@0ms".to_owned(),
                    "stop@20000ms".to_owned(),
                    "start@23000ms".to_owned(),
                    "stop@43000ms".to_owned(),
                    "start@45000ms".to_owned(),
                ],
                false,
                unhealthy(),
                vec![
                    restarting_line(),
                    joined_line(),
                    ready_line(),
                    restarting_line(),
                ],
            ),
            vec![
                "start@0ms".to_owned(),
                "stop@20000ms".to_owned(),
                "start@23000ms".to_owned(),
                "stop@43000ms".to_owned(),
                "start@45000ms".to_owned(),
                "stop@50000ms".to_owned(),
            ],
            Some(Duration::ZERO),
        )
    );
}

#[tokio::test(start_paused = true)]
async fn a_supervisor_cancelled_during_a_start_drops_it_and_stops_nothing() {
    let Supervised {
        tasks, held, calls, ..
    } = supervised(&[Outcome::StartTaking(Duration::from_secs(10))]);

    tokio::time::sleep(Duration::from_secs(3)).await;
    let stopped = stop(tasks, held).await;
    // Past the end of the dropped start: nothing more is recorded.
    tokio::time::sleep(Duration::from_secs(20)).await;

    assert_eq!(
        (recorded(&calls), stopped, logged()),
        (
            vec!["start@0ms".to_owned()],
            Some(Duration::ZERO),
            vec![worker_stopped_line()],
        )
    );
}

#[tokio::test(start_paused = true)]
async fn a_joined_consumer_that_cannot_rejoin_is_stopped_forgotten_and_started_again() {
    let Supervised {
        tasks,
        held,
        calls,
        watches,
        readiness,
    } = supervised(&[Outcome::JoinAtOnce, Outcome::JoinAtOnce]);

    tokio::time::sleep(Duration::from_secs(30)).await;
    rejoin_eight_times(&watches).await;
    // Half the 1 s backoff: the restart's stop ran, its next start did not.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let stopped_at = (
        recorded(&calls),
        readiness.has_joined(TENANT),
        health(&readiness).await,
    );
    tokio::time::sleep(Duration::from_millis(9500)).await;
    let at_forty = (
        recorded(&calls),
        readiness.has_joined(TENANT),
        health(&readiness).await,
        logged(),
    );
    let stopped = stop(tasks, held).await;

    assert_eq!(
        (stopped_at, at_forty, stopped),
        (
            (
                vec!["start@0ms".to_owned(), "stop@30000ms".to_owned()],
                false,
                unhealthy(),
            ),
            (
                vec![
                    "start@0ms".to_owned(),
                    "stop@30000ms".to_owned(),
                    "start@31000ms".to_owned(),
                ],
                true,
                json!({ "status": "healthy", "message": null }),
                vec![
                    joined_line(),
                    ready_line(),
                    cannot_rejoin_line(),
                    joined_line(),
                    ready_line(),
                ],
            ),
            Some(Duration::ZERO),
        )
    );
}

#[tokio::test(start_paused = true)]
async fn a_rejoin_restart_after_a_join_waits_one_second_each_time() {
    let Supervised {
        tasks,
        held,
        calls,
        watches,
        ..
    } = supervised(&[
        Outcome::JoinAtOnce,
        Outcome::JoinAtOnce,
        Outcome::JoinAtOnce,
    ]);

    tokio::time::sleep(Duration::from_secs(10)).await;
    rejoin_eight_times(&watches).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    rejoin_eight_times(&watches).await;
    tokio::time::sleep(Duration::from_secs(10)).await;
    let at_thirty = recorded(&calls);
    let stopped = stop(tasks, held).await;

    assert_eq!(
        (at_thirty, stopped),
        (
            vec![
                "start@0ms".to_owned(),
                "stop@10000ms".to_owned(),
                "start@11000ms".to_owned(),
                "stop@20000ms".to_owned(),
                "start@21000ms".to_owned(),
            ],
            Some(Duration::ZERO),
        )
    );
}
