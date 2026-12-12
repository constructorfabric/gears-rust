//! The reports worker's results outbox while another processor holds a
//! tenant's results lease, with the running broker: a result committed then
//! waits for the lease to run out, and the worker's safety-net wake publishes
//! it soon after, not at the worker's next result.
//!
//! The test holds the lease as a killed worker leaves it, with one statement
//! on the worker's own database file while the worker runs.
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
use tokio::time::Instant;

use common::{
    Binaries, BrokerCalls, BrokerTopology, Contract, EventBases, FlightControl, PLATFORM_SECRET,
    Policy, ReportsDatabase, Role, RunningBroker, Service, Topology, WORKER_A_SECRET,
    WORKER_B_SECRET, assert_never_logged, events,
};

/// The bound on each SSE frame but the held one, and on the second committed
/// line.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

/// How long [`HOLD_LEASE`] holds the lease: its `+20 seconds`.
const LEASE_HELD: Duration = Duration::from_secs(20);

/// The worker's results safety net, `RESULTS_SAFETY_NET` in
/// `examples/event-broker-expense-reports/reports/reports/src/worker/start.rs`: how
/// often its results processor wakes with nothing new to do.
const WORKER_SAFETY_NET: Duration = Duration::from_secs(5);

/// The bound on the held result's ready frame, counted from just before
/// [`HOLD_LEASE`] ran: 20 + 1 + 5 + 15 = 41 s. `locked_until` and
/// `datetime('now')` compare in whole seconds
/// (`libs/toolkit-db/src/outbox/statements.rs:917-923`), so the lease is free
/// by [`LEASE_HELD`] plus 1 s; the worker's next safety-net wake comes within
/// [`WORKER_SAFETY_NET`] after that; 15 s more cover that pass, its two
/// publishes to the local broker and the frame's delivery on a loaded runner.
/// Locally the frame came 24.5 s to 24.7 s after the hold over 5 runs, inside
/// the first 26 s.
const HELD_RESULT_BOUND: Duration =
    Duration::from_secs(LEASE_HELD.as_secs() + 1 + WORKER_SAFETY_NET.as_secs() + 15);

/// How much earlier than [`LEASE_HELD`] after the hold the held result's
/// frame may be read. The lease runs out by SQLite's wall clock and the test
/// reads its monotonic clock; in exact time the frame comes later than
/// [`LEASE_HELD`] after the hold, and 1 s covers a step or drift between the
/// two clocks.
const CLOCK_TOLERANCE: Duration = Duration::from_secs(1);

/// How long the test tries [`HOLD_LEASE`] again while a pass of the worker
/// holds the lease: the tail of the pass that published the first result, or a
/// pass on its safety-net wake. The worker has nothing else queued, so each
/// lasts milliseconds.
const LEASE_TAKE_BOUND: Duration = Duration::from_secs(5);

/// The pause between two tries of [`HOLD_LEASE`].
const LEASE_TAKE_PAUSE: Duration = Duration::from_millis(100);

/// Holds tenant A's results lease for [`LEASE_HELD`] as a killed worker's
/// processor would leave it, under an id no process uses. The row is the
/// processor row (`toolkit_outbox_processor`) of partition 0 of the queue
/// `report-results-<tenant>`, the queue's only partition. It takes the lease
/// only where the worker's own acquire would
/// (`libs/toolkit-db/src/outbox/statements.rs:917-923`), so it never takes a
/// lease a pass holds.
const HOLD_LEASE: &str = "UPDATE toolkit_outbox_processor \
                          SET locked_by = 'process-tests-crashed-predecessor', \
                          locked_until = datetime('now', '+20 seconds') \
                          WHERE partition_id = (SELECT id FROM toolkit_outbox_partitions \
                          WHERE queue = 'report-results-a0000000-0000-4000-8000-000000000001' \
                          AND partition = 0) \
                          AND (locked_by IS NULL OR locked_until < datetime('now'))";

/// Who holds tenant A's results lease.
const LEASE_HOLDER: &str = "SELECT locked_by FROM toolkit_outbox_processor \
                            WHERE partition_id = (SELECT id FROM toolkit_outbox_partitions \
                            WHERE queue = 'report-results-a0000000-0000-4000-8000-000000000001' \
                            AND partition = 0)";

/// The line a worker logs once a report and its two results committed.
const READY_COMMITTED: &str = "report ready committed";

const READY: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~";
const COMPLETED: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~";
const REPORT_SUBJECT_TYPE: &str = "gts.fabrikam.finance.reports.report.v1~";
const ACTIVITY_SUBJECT_TYPE: &str = "gts.fabrikam.finance.reports.activity.v1~";

const TENANT_A: &str = "a0000000-0000-4000-8000-000000000001";
const ALICE: &str = "11000000-0000-4000-8000-000000000001";

/// The replica id the harness gives every worker of these tests.
const HARNESS_REPLICA_ID: &str = "reports-worker-0";

/// The source the worker's producer stamps on every result it publishes.
const WORKER_SOURCE: &str = "reports-worker";

/// A worker publishes Alice's first report. The test then holds tenant A's
/// results lease as a killed predecessor would, and Alice's second request
/// commits its report and results meanwhile. Its ready event reaches Alice's
/// stream only once the lease ran out, and within the worker's safety-net
/// wake after that; both reports' ready and completed events are read once
/// each, in order.
#[tokio::test(flavor = "multi_thread")]
async fn a_result_committed_under_another_processors_lease_is_published_soon_after_it_runs_out() {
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
    let shared = database.changes();
    let calls = BrokerCalls::new(&broker);
    let alice = idp.token(TestClaims::of(Persona::Alice));
    // The type's partition key is `/id`: both ids hash to partition 2 of 8.
    let first_id = "e5500000-0000-4000-8000-000000000004";
    let second_id = "e5500000-0000-4000-8000-000000000005";
    let first_report = "f5500000-0000-4000-8000-000000000004";
    let second_report = "f5500000-0000-4000-8000-000000000005";
    let read_back = |frame: &Value, member: &str| frame["payload"][member].clone();

    let mut worker = Service::start_with(&topology, Role::Worker, &shared).await;
    let request = BrokerCalls::requested(first_id, first_report, 0);
    let published = calls.publish(&alice, &request).await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
    let first_committed = worker.wait_for_event(READY_COMMITTED).await;
    assert_eq!(
        first_committed,
        json!({
            "message": READY_COMMITTED,
            "tenant": TENANT_A,
            "owner": ALICE,
            "event_type": READY,
            "sequence": 1,
            "report_id": first_report,
            "replica": HARNESS_REPLICA_ID,
        })
    );
    // The first ready event read: the worker's processor has run on tenant
    // A's partition; the pass that published it may still hold the lease.
    let mut readies = calls.read_from_earliest(&alice, READY, "only_mine").await;
    let (kind, first_ready) = readies.next_after_heartbeats(REQUEST_BOUND).await;
    assert_eq!(
        (kind.as_str(), &first_ready),
        (
            "event",
            &json!({
                "kind": "event",
                "payload": {
                    "id": read_back(&first_ready, "id"),
                    "type": READY,
                    "subject_tenant": TENANT_A,
                    "source": WORKER_SOURCE,
                    "subject": first_report,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": read_back(&first_ready, "occurred_at"),
                    "trace_parent": null,
                    "data": { "report_id": first_report },
                    "partition": 5,
                    "sequence": 1,
                    "sequence_time": read_back(&first_ready, "sequence_time"),
                },
            }),
        )
    );

    let take_due = Instant::now() + LEASE_TAKE_BOUND;
    let held_at = loop {
        let before = Instant::now();
        let changed = database.execute_while_used(HOLD_LEASE).await;
        if changed == 1 {
            break before;
        }
        // 0 rows: a pass of the worker holds the lease right now.
        assert_eq!(changed, 0, "{HOLD_LEASE}");
        assert!(
            Instant::now() < take_due,
            "the worker held tenant A's results lease for {LEASE_TAKE_BOUND:?}"
        );
        tokio::time::sleep(LEASE_TAKE_PAUSE).await;
    };
    let holder = database
        .read_rows_while_used(LEASE_HOLDER, Vec::new())
        .await;
    assert_eq!(
        holder,
        [json!({ "locked_by": "process-tests-crashed-predecessor" })]
    );

    let request = BrokerCalls::requested(second_id, second_report, 1);
    let published = calls.publish(&alice, &request).await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
    let committed = worker
        .wait_for_events_by(READY_COMMITTED, 2, Instant::now() + REQUEST_BOUND)
        .await;
    let second_committed = json!({
        "message": READY_COMMITTED,
        "tenant": TENANT_A,
        "owner": ALICE,
        "event_type": READY,
        "sequence": 2,
        "report_id": second_report,
        "replica": HARNESS_REPLICA_ID,
    });
    assert_eq!(
        committed,
        [first_committed.clone(), second_committed.clone()]
    );

    // Read on the stream open since before the hold, so the read instant is
    // when the broker delivers the frame.
    let left = (held_at + HELD_RESULT_BOUND).saturating_duration_since(Instant::now());
    let (kind, second_ready) = readies.next_after_heartbeats(left).await;
    let arrived = held_at.elapsed();
    assert_eq!(
        (kind.as_str(), &second_ready),
        (
            "event",
            &json!({
                "kind": "event",
                "payload": {
                    "id": read_back(&second_ready, "id"),
                    "type": READY,
                    "subject_tenant": TENANT_A,
                    "source": WORKER_SOURCE,
                    "subject": second_report,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": read_back(&second_ready, "occurred_at"),
                    "trace_parent": null,
                    "data": { "report_id": second_report },
                    // Each report's completed event follows its ready event
                    // on the tenant's partition.
                    "partition": 5,
                    "sequence": 3,
                    "sequence_time": read_back(&second_ready, "sequence_time"),
                },
            }),
        )
    );
    assert!(
        arrived >= LEASE_HELD.saturating_sub(CLOCK_TOLERANCE),
        "the held result was published {arrived:?} after the hold, before the lease of \
         {LEASE_HELD:?} ran out"
    );

    let mut readies = calls.read_from_earliest(&alice, READY, "only_mine").await;
    let (kind, ready) = readies.next_after_heartbeats(REQUEST_BOUND).await;
    assert_eq!((kind.as_str(), &ready), ("event", &first_ready));
    let (kind, ready) = readies.next_after_heartbeats(REQUEST_BOUND).await;
    assert_eq!((kind.as_str(), &ready), ("event", &second_ready));
    // Stored events come first and the broker sends a heartbeat on a stream
    // idle for 5 s (its default `heartbeat_interval_secs`), 5 s inside
    // `REQUEST_BOUND`: a ready event stored twice would be this frame.
    let (kind, idle) = readies.next(REQUEST_BOUND).await;
    assert_eq!(
        (kind.as_str(), &idle),
        (
            "heartbeat",
            &json!({ "kind": "heartbeat", "at": idle["at"] })
        ),
    );
    let mut activity = calls
        .read_from_earliest(&alice, COMPLETED, "entire_tenant")
        .await;
    for sequence in [2, 4] {
        let (kind, completed) = activity.next_after_heartbeats(REQUEST_BOUND).await;
        assert_eq!(
            (kind.as_str(), &completed),
            (
                "event",
                &json!({
                    "kind": "event",
                    "payload": {
                        "id": read_back(&completed, "id"),
                        "type": COMPLETED,
                        "subject_tenant": TENANT_A,
                        "source": WORKER_SOURCE,
                        "subject": TENANT_A,
                        "subject_type": ACTIVITY_SUBJECT_TYPE,
                        "occurred_at": read_back(&completed, "occurred_at"),
                        "trace_parent": null,
                        "data": {},
                        "partition": 5,
                        "sequence": sequence,
                        "sequence_time": read_back(&completed, "sequence_time"),
                    },
                }),
            )
        );
    }
    let (kind, idle) = activity.next(REQUEST_BOUND).await;
    assert_eq!(
        (kind.as_str(), &idle),
        (
            "heartbeat",
            &json!({ "kind": "heartbeat", "at": idle["at"] })
        ),
    );

    let lines = worker.output().redacted_lines();
    assert_eq!(
        events(&lines, READY_COMMITTED),
        [first_committed, second_committed]
    );
    for output in [worker.output(), broker.output()] {
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &output.lines_for_leak_check());
        }
    }
}
