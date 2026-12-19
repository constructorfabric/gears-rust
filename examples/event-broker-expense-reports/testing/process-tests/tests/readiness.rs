//! The reports worker's readiness: its `/readyz` answers 200 only once every
//! tenant consumer joined its group, which it logs per tenant and then once
//! for the worker. Without a broker it never becomes ready and keeps trying
//! to start, waiting longer after each failed attempt. A SIGTERM during its
//! start-up ends it well within its stop timeout. A consumer that cannot
//! re-join its group while the broker is down is restarted, and the worker is
//! unready until it joined again.
//!
//! A test goes to the target of the process it asserts; past about 25 tests, split by subject.

#[expect(
    dead_code,
    reason = "the harness serves every process-tests target; this target starts every \
              process but not in every way the others do, so some items are unused here"
)]
#[expect(
    unused_imports,
    reason = "the harness serves every process-tests target; this target starts every \
              process but not in every way the others do, so some items are unused here"
)]
mod common;

use std::time::Duration;

use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use reqwest::StatusCode;
use serde_json::{Value, json};
use toolkit_gts::gts_id;

use common::{
    Binaries, BrokerCalls, BrokerTopology, Changes, Contract, EventBases, FlightControl,
    PLATFORM_SECRET, POLL_INTERVAL, Policy, ReportsDatabase, Role, RunningBroker, START_BOUND,
    Service, Topology, events,
};

/// The line a worker logs when a tenant consumer joined its group.
const JOINED: &str = "worker joined its group";

/// The line a worker logs when a tenant consumer's partitions change after it
/// joined.
const REASSIGNED: &str = "partitions reassigned";

/// The line a worker logs per partition a tenant consumer starts reading.
const RESUMING: &str = "resuming partition from the stored offset";

/// The line a worker logs once every tenant consumer joined.
const WORKER_READY: &str = "worker ready: every tenant consumer joined";

/// The line a worker logs after each start-up attempt that failed.
const START_FAILED: &str = "worker start failed; trying again";

/// The line the runtime logs when a gear's entry task, `serve`, returns an
/// error (`libs/toolkit/src/lifecycle.rs:376-387`).
const LIFECYCLE_TASK_ERROR: &str = "lifecycle task error";

/// The line the process logs when it gets its SIGTERM
/// (`libs/toolkit/src/bootstrap/oop.rs:743`).
const SHUTDOWN_SIGNAL: &str = "shutdown: signal received in OoP bootstrap";

/// The line the runtime logs when a gear's entry task, `serve`, has not
/// returned within its 30 s stop timeout and is aborted
/// (`libs/toolkit/src/lifecycle.rs:445`).
const STOP_TIMED_OUT: &str = "lifecycle stop timed out; aborting task";

/// The longest a worker takes from its SIGTERM to its exit when its `serve`
/// observes the cancel. 5 s is well under each wait the cancel cuts short or
/// a missed cancel runs out: one tenant's 20 s sign-in attempt, the 8 s wait
/// after the fourth failed start-up attempt, and the gear's 30 s stop
/// timeout. A worker that exits within it observed the cancel.
const STOP_BOUND: Duration = Duration::from_secs(5);

/// The line a worker logs when a tenant consumer cannot re-join its group
/// and is restarted.
const REJOIN_RESTART: &str = "worker consumer cannot re-join its group; restarting it";

/// The line a worker logs when the group its database stores is gone from
/// the broker.
const GROUP_GONE: &str = "stored consumer group is gone from the broker; creating a new one";

/// The longest, from the broker's exit, until both tenants' restart lines.
/// The exit ends each consumer's stream at once, or after the REST stream's
/// one 250 ms reconnect is refused; the consumer then re-joins with a wait of
/// 0.25 s times the attempt before each attempt, so its 8th attempt, at which
/// the worker restarts it, begins 0.25 s x (1 + .. + 7) = 7 s after the
/// stream ended, each refused JOIN taking milliseconds: about 7.25 s, which
/// leaves 12.75 s.
const RESTART_BOUND: Duration = Duration::from_secs(20);

/// How long the broker stays down from its exit: past the 34 s after the
/// stream ended at which a consumer's own re-join attempts run out (16
/// attempts, waits of 0.25 s x (1 + .. + 16) = 34 s), so only the worker's
/// restart brings the consumer back. 40 s leaves 5.75 s past the latest end
/// of those attempts (34.25 s).
const BROKER_DOWN: Duration = Duration::from_secs(40);

/// The longest, from both restart lines, until `/readyz` answers 503. Each
/// restart stops its consumer at once (it is in a wait between attempts, and
/// its LEAVE is refused at once), then forgets its join; `/readyz` serves a
/// report cached for 2 s (`libs/toolkit/src/healthcheck.rs:217`), polled
/// every 100 ms: about 2.1 s, which leaves 7.9 s.
const UNREADY_BOUND: Duration = Duration::from_secs(10);

/// The longest, from the restarted broker's readiness, until both tenant
/// consumers joined again: a start under way at that moment fails within
/// about 1.5 s (its group check against the down broker), the next start
/// comes at most 30 s (the supervisor's wait's cap) after a failed one, and
/// a start (the group check, the event types, the JOIN and the SEEK) takes
/// about a second against a broker that answers: about 32.5 s, which leaves
/// 17.5 s.
const REJOINED_BOUND: Duration = Duration::from_secs(50);

/// The bound on each SSE frame.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

const READY: &str = gts_id!("gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~");
const REPORT_SUBJECT_TYPE: &str = gts_id!("gts.fabrikam.finance.reports.report.v1~");
const ALICE: &str = "11000000-0000-4000-8000-000000000001";

/// The source the worker's producer stamps on every result it publishes.
const WORKER_SOURCE: &str = "reports-worker";

/// The replica id the harness gives every worker of these tests.
const HARNESS_REPLICA_ID: &str = "reports-worker-0";

const TENANT_A: &str = "a0000000-0000-4000-8000-000000000001";
const TENANT_B: &str = "b0000000-0000-4000-8000-000000000002";

/// Every partition of the example's topic: the broker gives every topic 8.
const ALL_PARTITIONS: &str = "0, 1, 2, 3, 4, 5, 6, 7";

/// The rows of `worker_consumer_group`, tenant A first.
const STORED_GROUPS: &str =
    "SELECT tenant_id, group_id FROM worker_consumer_group ORDER BY tenant_id";

/// With the running broker the worker's two tenant consumers join their
/// groups, each logging the group its database stores and all 8 partitions,
/// with no reassignment, and each partition starts from the earliest event,
/// as the database stores no offset yet. Only after both joined lines does
/// the worker log, once, that it is ready, naming both tenants; then its
/// `/readyz` answers 200.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_is_ready_only_after_every_tenant_consumer_joined() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let read_back = |row: &Value, member: &str| row[member].clone();

    let mut worker = Service::start_unready(&topology, Role::Worker, &database.changes()).await;
    let ready = worker.wait_for_event(WORKER_READY).await;
    let resuming = worker
        .wait_for_events_by(RESUMING, 16, tokio::time::Instant::now() + START_BOUND)
        .await;
    worker.wait_until_ready().await;

    let stored = database
        .read_rows_while_used(STORED_GROUPS, Vec::new())
        .await;
    let [row_a, row_b] = stored.as_slice() else {
        panic!("one stored group per tenant: {stored:?}");
    };
    assert_eq!(
        stored,
        [
            json!({ "tenant_id": TENANT_A, "group_id": read_back(row_a, "group_id") }),
            json!({ "tenant_id": TENANT_B, "group_id": read_back(row_b, "group_id") }),
        ]
    );
    let lines = worker.output().redacted_lines();
    // The two consumers join on their own tasks, in either order.
    let mut joined = events(&lines, JOINED);
    joined.sort_by_key(|fields| fields["tenant"].to_string());
    assert_eq!(
        joined,
        [
            json!({
                "message": JOINED,
                "replica": HARNESS_REPLICA_ID,
                "tenant": TENANT_A,
                "group": read_back(row_a, "group_id"),
                "partitions": ALL_PARTITIONS,
            }),
            json!({
                "message": JOINED,
                "replica": HARNESS_REPLICA_ID,
                "tenant": TENANT_B,
                "group": read_back(row_b, "group_id"),
                "partitions": ALL_PARTITIONS,
            }),
        ]
    );
    assert_eq!(events(&lines, REASSIGNED), Vec::<Value>::new());
    assert_eq!(
        (ready, events(&lines, WORKER_READY).len()),
        (
            json!({
                "message": WORKER_READY,
                "replica": HARNESS_REPLICA_ID,
                "tenants": format!("{TENANT_A}, {TENANT_B}"),
            }),
            1,
        )
    );
    let at = |message: &str| -> Vec<usize> {
        lines
            .iter()
            .enumerate()
            .filter(|(_, line)| {
                serde_json::from_str::<Value>(line)
                    .is_ok_and(|event| event["fields"]["message"] == message)
            })
            .map(|(index, _)| index)
            .collect()
    };
    let (joined_at, ready_at) = (at(JOINED), at(WORKER_READY));
    let ([_, last_joined], [ready_line]) = (joined_at.as_slice(), ready_at.as_slice()) else {
        panic!("two joined lines and one ready line: {joined_at:?}, {ready_at:?}");
    };
    assert!(
        last_joined < ready_line,
        "the ready line ({ready_line}) after both joined lines ({joined_at:?})"
    );
    // Each consumer seeks its partitions on its own task: sorted by tenant,
    // then partition.
    let mut resumed = resuming;
    resumed.sort_by_key(|fields| (fields["tenant"].to_string(), fields["partition"].as_u64()));
    let expected: Vec<Value> = [TENANT_A, TENANT_B]
        .into_iter()
        .flat_map(|tenant| {
            (0..8_u64).map(move |partition| {
                json!({
                    "message": RESUMING,
                    "replica": HARNESS_REPLICA_ID,
                    "tenant": tenant,
                    "partition": partition,
                    "position": "earliest",
                })
            })
        })
        .collect();
    assert_eq!(resumed, expected);
    assert_eq!(worker.readyz().await, StatusCode::OK);
}

/// With `broker_url` as committed, no broker answers: every start-up attempt
/// fails at tenant A's consumer group. The worker logs each failed attempt
/// and waits 1 s, 2 s, then 4 s before the next; it never joins a group, its
/// `serve` returns no error, and its `/readyz` answers 503.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_without_its_broker_stays_unready_and_keeps_trying_to_start() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy);
    let read_back = |fields: &Value| fields["error"].clone();

    let mut worker = Service::start_unready(&topology, Role::Worker, &Changes::default()).await;
    let failed = worker
        .wait_for_events_by(START_FAILED, 3, tokio::time::Instant::now() + START_BOUND)
        .await;
    let readyz = worker.readyz().await;

    let [first, second, third] = failed.as_slice() else {
        panic!("three failed attempts: {failed:?}");
    };
    let failed_line = |attempt: u32, retry_in_ms: u64, fields: &Value| {
        json!({
            "message": START_FAILED,
            "replica": HARNESS_REPLICA_ID,
            "attempt": attempt,
            "retry_in_ms": retry_in_ms,
            "error": read_back(fields),
        })
    };
    assert_eq!(
        failed,
        [
            failed_line(1, 1000, first),
            failed_line(2, 2000, second),
            failed_line(3, 4000, third),
        ]
    );
    for fields in &failed {
        let error = fields["error"].as_str().unwrap_or_default();
        assert!(
            error.starts_with(&format!(
                "the consumer group of tenant {TENANT_A} was not found or created: "
            )),
            "the attempt failed at tenant A's group: {fields}"
        );
    }
    assert_eq!(readyz, StatusCode::SERVICE_UNAVAILABLE);
    let lines = worker.output().redacted_lines();
    assert_eq!(
        (events(&lines, JOINED), events(&lines, LIFECYCLE_TASK_ERROR)),
        (Vec::<Value>::new(), Vec::<Value>::new())
    );
}

/// While tenant A's client signs in, the identity provider never answers its
/// token request. A SIGTERM then ends the worker within [`STOP_BOUND`]: the
/// sign-in is dropped, the runtime does not abort `serve`, the worker exits
/// with status 0, and no start-up attempt failed.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_stopped_while_it_signs_in_exits_well_within_its_stop_timeout() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker =
        RunningBroker::start(&BrokerTopology::new(&binaries, &idp, &contract, &policy)).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    idp.stall_client("reports-worker-a");

    let worker = Service::start_unready(&topology, Role::Worker, &Changes::default()).await;
    let deadline = tokio::time::Instant::now() + START_BOUND;
    while idp.client_credentials_requests("reports-worker-a") == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "tenant A's client sent no token request within {START_BOUND:?}; the worker's \
             output:\n{}",
            worker.output().text()
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
    let (finished, elapsed) = worker.terminate().await;

    let lines = finished.output.redacted_lines();
    assert!(
        elapsed < STOP_BOUND,
        "the worker exited {elapsed:?} after its SIGTERM; its output:\n{}",
        finished.output.text()
    );
    assert_eq!(
        (
            finished.status.code(),
            events(&lines, SHUTDOWN_SIGNAL),
            events(&lines, STOP_TIMED_OUT),
            events(&lines, START_FAILED),
        ),
        (
            Some(0),
            vec![json!({ "message": SHUTDOWN_SIGNAL })],
            Vec::<Value>::new(),
            Vec::<Value>::new(),
        )
    );
}

/// With `broker_url` as committed, no broker answers and every start-up
/// attempt fails. A SIGTERM during the 8 s wait after the fourth failed
/// attempt ends the worker within [`STOP_BOUND`]: the wait is cut short, no
/// fifth attempt starts, the runtime does not abort `serve`, and the worker
/// exits with status 0.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_stopped_between_start_attempts_exits_well_within_its_stop_timeout() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy);
    let read_back = |fields: &Value| fields["error"].clone();

    let mut worker = Service::start_unready(&topology, Role::Worker, &Changes::default()).await;
    worker
        .wait_for_events_by(START_FAILED, 4, tokio::time::Instant::now() + START_BOUND)
        .await;
    let (finished, elapsed) = worker.terminate().await;

    let lines = finished.output.redacted_lines();
    assert!(
        elapsed < STOP_BOUND,
        "the worker exited {elapsed:?} after its SIGTERM; its output:\n{}",
        finished.output.text()
    );
    let failed = events(&lines, START_FAILED);
    let [first, second, third, fourth] = failed.as_slice() else {
        panic!("four failed attempts: {failed:?}");
    };
    let failed_line = |attempt: u32, retry_in_ms: u64, fields: &Value| {
        json!({
            "message": START_FAILED,
            "replica": HARNESS_REPLICA_ID,
            "attempt": attempt,
            "retry_in_ms": retry_in_ms,
            "error": read_back(fields),
        })
    };
    assert_eq!(
        (
            finished.status.code(),
            events(&lines, SHUTDOWN_SIGNAL),
            events(&lines, STOP_TIMED_OUT),
            failed.clone(),
        ),
        (
            Some(0),
            vec![json!({ "message": SHUTDOWN_SIGNAL })],
            Vec::<Value>::new(),
            vec![
                failed_line(1, 1000, first),
                failed_line(2, 2000, second),
                failed_line(3, 4000, third),
                failed_line(4, 8000, fourth),
            ],
        )
    );
    for fields in &failed {
        let error = fields["error"].as_str().unwrap_or_default();
        assert!(
            error.starts_with(&format!(
                "the consumer group of tenant {TENANT_A} was not found or created: "
            )),
            "the attempt failed at tenant A's group: {fields}"
        );
    }
}

/// A ready worker loses its broker: the broker's process is killed and stays
/// down for [`BROKER_DOWN`], longer than a consumer's own re-join attempts
/// last. Each tenant's consumer is restarted at its 8th attempt, logged once
/// per tenant, and `/readyz` answers 503. Once the broker is started again on
/// the same port and data directory, both consumers join the groups the
/// worker stored again, the worker logs that it is ready a second time,
/// `/readyz` answers 200, and Alice's next request reaches her stream as a
/// ready event.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_restarts_a_consumer_that_cannot_rejoin_and_is_unready_meanwhile() {
    let binaries = Binaries::from_env();
    let database = ReportsDatabase::create();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker_topology = BrokerTopology::new(&binaries, &idp, &contract, &policy);
    let broker = RunningBroker::start(&broker_topology).await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let request_id = "e6500000-0000-4000-8000-000000000001";
    let report = "f6500000-0000-4000-8000-000000000001";
    let read_back = |item: &Value, member: &str| item[member].clone();
    let by_tenant = |mut lines: Vec<Value>| {
        lines.sort_by_key(|fields| fields["tenant"].to_string());
        lines
    };

    let mut worker = Service::start_unready(&topology, Role::Worker, &database.changes()).await;
    worker.wait_for_event(WORKER_READY).await;
    worker.wait_until_ready().await;
    let first_joins = by_tenant(events(&worker.output().redacted_lines(), JOINED));

    let stopped = broker.stop_keeping_home().await;
    let down_since = tokio::time::Instant::now();
    let restarts = worker
        .wait_for_events_by(REJOIN_RESTART, 2, down_since + RESTART_BOUND)
        .await;
    let restarted_at = tokio::time::Instant::now();
    let mut readyz = worker.readyz().await;
    while readyz != StatusCode::SERVICE_UNAVAILABLE
        && tokio::time::Instant::now() < restarted_at + UNREADY_BOUND
    {
        tokio::time::sleep(POLL_INTERVAL).await;
        readyz = worker.readyz().await;
    }
    tokio::time::sleep_until(down_since + BROKER_DOWN).await;
    let broker = stopped.restart(&broker_topology).await;
    let back_at = tokio::time::Instant::now();
    let joins = worker
        .wait_for_events_by(JOINED, 4, back_at + REJOINED_BOUND)
        .await;
    let readies = worker
        .wait_for_events_by(WORKER_READY, 2, back_at + REJOINED_BOUND)
        .await;
    worker.wait_until_ready().await;
    let calls = BrokerCalls::new(&broker);
    let request = BrokerCalls::requested(request_id, report, 0);
    let published = calls.publish(&alice, &request).await;
    let mut ready_events = calls.read_from_earliest(&alice, READY, "only_mine").await;
    let (kind, ready) = ready_events.next_after_heartbeats(REQUEST_BOUND).await;

    let [joined_a, joined_b] = first_joins.as_slice() else {
        panic!("one joined line per tenant before the broker stopped: {first_joins:?}");
    };
    let [_, _, joined_again @ ..] = joins.as_slice() else {
        panic!("two joined lines before the broker stopped: {joins:?}");
    };
    let restart_line = |tenant: &str| {
        json!({
            "message": REJOIN_RESTART,
            "replica": HARNESS_REPLICA_ID,
            "tenant": tenant,
            "attempts": 8,
        })
    };
    let joined_line = |tenant: &str, joined: &Value| {
        json!({
            "message": JOINED,
            "replica": HARNESS_REPLICA_ID,
            "tenant": tenant,
            "group": read_back(joined, "group"),
            "partitions": ALL_PARTITIONS,
        })
    };
    let ready_line = json!({
        "message": WORKER_READY,
        "replica": HARNESS_REPLICA_ID,
        "tenants": format!("{TENANT_A}, {TENANT_B}"),
    });
    assert_eq!(
        (
            by_tenant(restarts),
            readyz,
            by_tenant(joined_again.to_vec()),
            readies,
        ),
        (
            vec![restart_line(TENANT_A), restart_line(TENANT_B)],
            StatusCode::SERVICE_UNAVAILABLE,
            vec![
                joined_line(TENANT_A, joined_a),
                joined_line(TENANT_B, joined_b),
            ],
            vec![ready_line.clone(), ready_line],
        )
    );
    let payload = &ready["payload"];
    assert_eq!(
        (published, kind.as_str(), &ready),
        (
            (StatusCode::ACCEPTED, String::new()),
            "event",
            &json!({
                "kind": "event",
                "payload": {
                    "id": read_back(payload, "id"),
                    "type": READY,
                    "subject_tenant": TENANT_A,
                    "source": WORKER_SOURCE,
                    "subject": report,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": read_back(payload, "occurred_at"),
                    "data": { "report_id": report },
                    "partition": 5,
                    "sequence": 1,
                    "sequence_time": read_back(payload, "sequence_time"),
                },
            }),
        )
    );
    let lines = worker.output().redacted_lines();
    assert_eq!(
        (
            events(&lines, REJOIN_RESTART).len(),
            events(&lines, GROUP_GONE),
            worker.readyz().await,
        ),
        (2, Vec::<Value>::new(), StatusCode::OK)
    );
}
