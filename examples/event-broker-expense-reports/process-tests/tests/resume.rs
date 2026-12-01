//! The reports worker across its own restarts, with the running broker: a
//! worker started again on the same reports database joins its stored group
//! and resumes after the offset it committed last, whether that offset was a
//! report's or a skipped request's. A request delivered again, because its
//! report is already stored or because its offset moved back by one, commits
//! its offset and publishes nothing.
//!
//! Each test shares one reports database between its worker processes, all
//! with the harness's replica id, and writes the file only while no worker
//! runs. A worker is stopped by a kill, which leaves its member in the group
//! and can leave its results queue's lease held, so a test starts the next
//! worker only after that lease ran out; a wait for the restarted worker's
//! first event of a partition is bounded by [`RESUME_BOUND`].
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

/// The bound on each SSE frame.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

/// The longest a restarted worker waits for a partition its killed
/// predecessor held. A JOIN evicts the members whose stream the broker has
/// seen close, so the restarted worker usually gets every partition at once.
/// When the broker has not seen the close yet, the killed member keeps its
/// partitions for the SDK's 60 s session timeout (`ConsumerBuilder`), counted
/// from when the broker notices (within two 5 s heartbeats), and the 1 s sweep
/// then reaps it: 71 s after the kill, plus 29 s for the rejoin, the seek and
/// the handler. The restarted worker starts only after the killed one's
/// outbox lease ran out ([`Service::start_after_leases`]), so that lease is
/// not in this bound.
const RESUME_BOUND: Duration = Duration::from_secs(100);

/// The line a worker logs when its handler takes a request.
const REQUEST_RECEIVED: &str = "report request received";

/// The line a worker logs once a report and its two results committed.
const READY_COMMITTED: &str = "report ready committed";

/// The line a worker logs when a request's report is already stored.
const ALREADY_PROCESSED: &str =
    "report request was already processed; offset committed, nothing published again";

/// The line a worker logs when it commits past a request whose envelope can
/// never make a report.
const SKIPPED_FOR_GOOD: &str = "report request cannot become a report; skipped";

const TOPIC: &str = "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1";
const REQUESTED: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~";
const READY: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~";
const REPORT_SUBJECT_TYPE: &str = "gts.fabrikam.finance.reports.report.v1~";

const TENANT_A: &str = "a0000000-0000-4000-8000-000000000001";
const ALICE: &str = "11000000-0000-4000-8000-000000000001";

/// The replica id the harness gives every worker of these tests.
const HARNESS_REPLICA_ID: &str = "reports-worker-0";

/// The source the worker's producer stamps on every result it publishes.
const WORKER_SOURCE: &str = "reports-worker";

/// The group id the worker stored for the tenant id bound to `?`.
const STORED_GROUP: &str = "SELECT group_id FROM worker_consumer_group WHERE tenant_id = ?";

/// The consumer offsets table, whole.
const OFFSETS: &str = "SELECT * FROM evbk_consumer_offsets ORDER BY consumer_group_id, partition";

/// Moves back by one the offset of the stored group of the tenant, topic and
/// partition bound to the `?`s.
const MOVE_OFFSET_BACK: &str = "UPDATE evbk_consumer_offsets \
                                SET committed_offset = committed_offset - 1 \
                                WHERE consumer_group_id = (SELECT group_id \
                                FROM worker_consumer_group WHERE tenant_id = ?) \
                                AND topic = ? AND partition = ?";

/// A worker commits a report, then commits past a request that can never be
/// one, and is killed. A second worker on the same database finds the
/// group, resumes after the skipped request, the last offset committed, and
/// completes the next request on the partition; it never sees either earlier
/// request again. Alice reads exactly the two ready events, in order.
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_worker_resumes_after_its_last_committed_offset() {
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
    // The type's partition key is `/id`: the three ids hash to partition 2
    // of 8.
    let first_id = "e5600000-0000-4000-8000-000000000003";
    let skipped_id = "e5600000-0000-4000-8000-000000000001";
    let next_id = "e5600000-0000-4000-8000-000000000007";
    let first_report = "f5600000-0000-4000-8000-000000000003";
    let next_report = "f5600000-0000-4000-8000-000000000007";
    let read_back = |frame: &Value, member: &str| frame["payload"][member].clone();

    let mut first_run = Service::start_with(&topology, Role::Worker, &shared).await;
    let request = BrokerCalls::requested(first_id, first_report, 0);
    let published = calls.publish(&alice, &request).await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
    let committed = first_run.wait_for_event(READY_COMMITTED).await;
    assert_eq!(
        committed,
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
    let request = BrokerCalls::requested(skipped_id, "not-a-report-id", 1);
    let published = calls.publish(&alice, &request).await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
    let skipped = first_run.wait_for_event(SKIPPED_FOR_GOOD).await;
    assert_eq!(
        skipped,
        json!({
            "message": SKIPPED_FOR_GOOD,
            "tenant": TENANT_A,
            "sequence": 2,
            "missing": "subject",
        })
    );
    // Read before the kill: the first run published this ready event, and
    // the reads after the restart find it again as Alice's first frame.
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
    let first_run = first_run.stop().await;

    // The killed worker's results lease would hold back the restarted
    // worker's results until it ran out, plus up to the worker's results
    // safety-net interval, so it starts once that lease ran out.
    let mut second_run = Service::start_after_leases(&topology, Role::Worker, &database).await;
    let request = BrokerCalls::requested(next_id, next_report, 2);
    let published = calls.publish(&alice, &request).await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
    let committed = second_run
        .wait_for_event_by(READY_COMMITTED, Instant::now() + RESUME_BOUND)
        .await;
    assert_eq!(
        committed,
        json!({
            "message": READY_COMMITTED,
            "tenant": TENANT_A,
            "owner": ALICE,
            "event_type": READY,
            "sequence": 3,
            "report_id": next_report,
            "replica": HARNESS_REPLICA_ID,
        })
    );
    // One consumer takes a partition's requests in order, so a line for
    // sequence 1 or 2 would be logged before this one.
    let lines = second_run.output().redacted_lines();
    assert_eq!(
        events(&lines, REQUEST_RECEIVED),
        [json!({
            "message": REQUEST_RECEIVED,
            "tenant": TENANT_A,
            "owner": ALICE,
            "event_type": REQUESTED,
            "sequence": 3,
            "replica": HARNESS_REPLICA_ID,
        })]
    );
    assert_eq!(events(&lines, SKIPPED_FOR_GOOD), Vec::<Value>::new());
    assert_eq!(events(&lines, ALREADY_PROCESSED), Vec::<Value>::new());

    let mut readies = calls.read_from_earliest(&alice, READY, "only_mine").await;
    let (kind, ready) = readies.next_after_heartbeats(REQUEST_BOUND).await;
    assert_eq!((kind.as_str(), &ready), ("event", &first_ready));
    let (kind, ready) = readies.next_after_heartbeats(REQUEST_BOUND).await;
    assert_eq!(
        (kind.as_str(), &ready),
        (
            "event",
            &json!({
                "kind": "event",
                "payload": {
                    "id": read_back(&ready, "id"),
                    "type": READY,
                    "subject_tenant": TENANT_A,
                    "source": WORKER_SOURCE,
                    "subject": next_report,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": read_back(&ready, "occurred_at"),
                    "trace_parent": null,
                    "data": { "report_id": next_report },
                    // Each report's completed event follows its ready
                    // event on the tenant's partition.
                    "partition": 5,
                    "sequence": 3,
                    "sequence_time": read_back(&ready, "sequence_time"),
                },
            }),
        )
    );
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
    for output in [&first_run.output, second_run.output(), broker.output()] {
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &output.lines_for_leak_check());
        }
    }
}

/// The database holds a report before any worker runs. Alice's request for
/// that report id is taken as one processed before: the worker commits its
/// offset, logs that, stores and publishes nothing for it, and leaves the
/// stored row as it was. Her next request on the partition completes, and its
/// ready event is the first she reads.
#[tokio::test(flavor = "multi_thread")]
async fn a_redelivery_of_a_request_whose_report_exists_publishes_nothing() {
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
    // The type's partition key is `/id`: both ids hash to partition 6 of 8.
    let stored_id = "e5610000-0000-4000-8000-000000000001";
    let next_id = "e5610000-0000-4000-8000-000000000006";
    let stored_report = "f5610000-0000-4000-8000-000000000001";
    let next_report = "f5610000-0000-4000-8000-000000000006";

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let inserted = database
        .execute(
            "INSERT INTO reports (report_id, tenant_id, owner_id, travel_cents, meals_cents, \
             total_cents, handled_by, completed_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                ReportsDatabase::uuid_value(stored_report),
                ReportsDatabase::uuid_value(TENANT_A),
                ReportsDatabase::uuid_value(ALICE),
                1000_i64.into(),
                500_i64.into(),
                1500_i64.into(),
                "process-tests-seed".into(),
                "2026-12-02T09:00:00+00:00".into(),
            ],
        )
        .await;
    assert_eq!(inserted, 1);

    let mut worker = Service::start_with(&topology, Role::Worker, &shared).await;
    // Other amounts than the stored row's, so a write over it would show.
    let request = BrokerCalls::requested(stored_id, stored_report, 0);
    let published = calls.publish(&alice, &request).await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
    let already = worker.wait_for_event(ALREADY_PROCESSED).await;
    assert_eq!(
        already,
        json!({
            "message": ALREADY_PROCESSED,
            "tenant": TENANT_A,
            "owner": ALICE,
            "sequence": 1,
            "report_id": stored_report,
            "replica": HARNESS_REPLICA_ID,
        })
    );
    let request = BrokerCalls::requested(next_id, next_report, 1);
    let published = calls.publish(&alice, &request).await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
    let committed = worker.wait_for_event(READY_COMMITTED).await;
    assert_eq!(
        committed,
        json!({
            "message": READY_COMMITTED,
            "tenant": TENANT_A,
            "owner": ALICE,
            "event_type": READY,
            "sequence": 2,
            "report_id": next_report,
            "replica": HARNESS_REPLICA_ID,
        })
    );
    let lines = worker.output().redacted_lines();
    assert_eq!(events(&lines, ALREADY_PROCESSED), [already]);
    assert_eq!(events(&lines, READY_COMMITTED), [committed]);

    let mut readies = calls.read_from_earliest(&alice, READY, "only_mine").await;
    let (kind, ready) = readies.next_after_heartbeats(REQUEST_BOUND).await;
    let read_back = |frame: &Value, member: &str| frame["payload"][member].clone();
    assert_eq!(
        (kind.as_str(), &ready),
        (
            "event",
            &json!({
                "kind": "event",
                "payload": {
                    "id": read_back(&ready, "id"),
                    "type": READY,
                    "subject_tenant": TENANT_A,
                    "source": WORKER_SOURCE,
                    "subject": next_report,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": read_back(&ready, "occurred_at"),
                    "trace_parent": null,
                    "data": { "report_id": next_report },
                    "partition": 5,
                    "sequence": 1,
                    "sequence_time": read_back(&ready, "sequence_time"),
                },
            }),
        )
    );
    let (kind, idle) = readies.next(REQUEST_BOUND).await;
    assert_eq!(
        (kind.as_str(), &idle),
        (
            "heartbeat",
            &json!({ "kind": "heartbeat", "at": idle["at"] })
        ),
    );

    let worker = worker.stop().await;
    let reports = database
        .rows("SELECT * FROM reports ORDER BY report_id", Vec::new())
        .await;
    let [_, next_row] = reports.as_slice() else {
        panic!("two reports: {reports:?}");
    };
    // The worker stamps `completed_at` with its clock: read back.
    assert_eq!(
        reports,
        [
            json!({
                "report_id": stored_report,
                "tenant_id": TENANT_A,
                "owner_id": ALICE,
                "travel_cents": 1000,
                "meals_cents": 500,
                "total_cents": 1500,
                "handled_by": "process-tests-seed",
                "completed_at": "2026-12-02T09:00:00+00:00",
            }),
            json!({
                "report_id": next_report,
                "tenant_id": TENANT_A,
                "owner_id": ALICE,
                "travel_cents": 12000,
                "meals_cents": 3500,
                "total_cents": 15500,
                "handled_by": HARNESS_REPLICA_ID,
                "completed_at": next_row["completed_at"],
            }),
        ]
    );
    for output in [&worker.output, broker.output()] {
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &output.lines_for_leak_check());
        }
    }
}

/// A worker completes two requests and is killed. The test moves the
/// partition's stored offset back by one, as a late commit of an earlier
/// member would. A second worker on the same database resumes there: the
/// second request comes again, its report is stored, so the worker commits
/// its offset and publishes nothing, once. Its next request completes, and
/// Alice reads the three ready events, each once, in order.
#[expect(
    clippy::too_many_lines,
    reason = "one scenario read top to bottom; its expected bodies stay inline"
)]
#[tokio::test(flavor = "multi_thread")]
async fn an_offset_moved_back_by_one_redelivers_one_request_that_publishes_nothing() {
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
    // The type's partition key is `/id`: the three ids hash to partition 0
    // of 8.
    let first_id = "e5620000-0000-4000-8000-000000000002";
    let second_id = "e5620000-0000-4000-8000-000000000004";
    let first_report = "f5620000-0000-4000-8000-000000000002";
    let second_report = "f5620000-0000-4000-8000-000000000004";
    let third_report = "f5620000-0000-4000-8000-000000000007";
    let read_back = |frame: &Value, member: &str| frame["payload"][member].clone();

    let mut first_run = Service::start_with(&topology, Role::Worker, &shared).await;
    let request = BrokerCalls::requested(first_id, first_report, 0);
    let published = calls.publish(&alice, &request).await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
    let committed = first_run.wait_for_event(READY_COMMITTED).await;
    assert_eq!(
        committed,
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
    let request = BrokerCalls::requested(second_id, second_report, 1);
    let published = calls.publish(&alice, &request).await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
    // Read before the kill: the first run committed both requests and
    // published both ready events, which the reads after the restart find
    // again as Alice's first two frames.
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
    let (kind, second_ready) = readies.next_after_heartbeats(REQUEST_BOUND).await;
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
                    // Each report's completed event follows its ready
                    // event on the tenant's partition.
                    "partition": 5,
                    "sequence": 3,
                    "sequence_time": read_back(&second_ready, "sequence_time"),
                },
            }),
        )
    );
    let first_run = first_run.stop().await;

    let groups = database
        .rows(STORED_GROUP, vec![ReportsDatabase::uuid_value(TENANT_A)])
        .await;
    let [group] = groups.as_slice() else {
        panic!("one stored group of tenant A: {groups:?}");
    };
    let before = database.rows(OFFSETS, Vec::new()).await;
    let [row] = before.as_slice() else {
        panic!("one stored offset: {before:?}");
    };
    // The SDK stamps `updated_at` with the worker's clock: read back.
    assert_eq!(
        before,
        [json!({
            "consumer_group_id": group["group_id"],
            "topic": TOPIC,
            "partition": 0,
            "committed_offset": 2,
            "updated_at": row["updated_at"],
        })]
    );
    let tenant = ReportsDatabase::uuid_value(TENANT_A);
    let key = vec![tenant, TOPIC.into(), 0_i32.into()];
    let moved = database.execute(MOVE_OFFSET_BACK, key).await;
    assert_eq!(moved, 1);
    let after = database.rows(OFFSETS, Vec::new()).await;
    assert_eq!(
        after,
        [json!({
            "consumer_group_id": group["group_id"],
            "topic": TOPIC,
            "partition": 0,
            "committed_offset": 1,
            "updated_at": row["updated_at"],
        })]
    );

    // The killed worker's results lease would hold back the restarted
    // worker's results until it ran out, plus up to the worker's results
    // safety-net interval, so it starts once that lease ran out.
    let mut second_run = Service::start_after_leases(&topology, Role::Worker, &database).await;
    let due = Instant::now() + RESUME_BOUND;
    let already = second_run.wait_for_event_by(ALREADY_PROCESSED, due).await;
    assert_eq!(
        already,
        json!({
            "message": ALREADY_PROCESSED,
            "tenant": TENANT_A,
            "owner": ALICE,
            "sequence": 2,
            "report_id": second_report,
            "replica": HARNESS_REPLICA_ID,
        })
    );
    let request = BrokerCalls::requested("e5620000-0000-4000-8000-000000000007", third_report, 2);
    let published = calls.publish(&alice, &request).await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
    let committed = second_run.wait_for_event(READY_COMMITTED).await;
    assert_eq!(
        committed,
        json!({
            "message": READY_COMMITTED,
            "tenant": TENANT_A,
            "owner": ALICE,
            "event_type": READY,
            "sequence": 3,
            "report_id": third_report,
            "replica": HARNESS_REPLICA_ID,
        })
    );
    let lines = second_run.output().redacted_lines();
    assert_eq!(events(&lines, ALREADY_PROCESSED), [already]);
    assert_eq!(events(&lines, READY_COMMITTED), [committed]);

    let mut readies = calls.read_from_earliest(&alice, READY, "only_mine").await;
    let (kind, ready) = readies.next_after_heartbeats(REQUEST_BOUND).await;
    assert_eq!((kind.as_str(), &ready), ("event", &first_ready));
    let (kind, ready) = readies.next_after_heartbeats(REQUEST_BOUND).await;
    assert_eq!((kind.as_str(), &ready), ("event", &second_ready));
    // The first report the restarted worker completes: its ready event is due
    // by `RESUME_BOUND` after the worker's start.
    let (kind, ready) = readies.next_after_heartbeats(due - Instant::now()).await;
    assert_eq!(
        (kind.as_str(), &ready),
        (
            "event",
            &json!({
                "kind": "event",
                "payload": {
                    "id": read_back(&ready, "id"),
                    "type": READY,
                    "subject_tenant": TENANT_A,
                    "source": WORKER_SOURCE,
                    "subject": third_report,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": read_back(&ready, "occurred_at"),
                    "trace_parent": null,
                    "data": { "report_id": third_report },
                    // Each report's completed event follows its ready
                    // event on the tenant's partition: the redelivered
                    // second request added neither.
                    "partition": 5,
                    "sequence": 5,
                    "sequence_time": read_back(&ready, "sequence_time"),
                },
            }),
        )
    );
    let (kind, idle) = readies.next(REQUEST_BOUND).await;
    assert_eq!(
        (kind.as_str(), &idle),
        (
            "heartbeat",
            &json!({ "kind": "heartbeat", "at": idle["at"] })
        ),
    );
    for output in [&first_run.output, second_run.output(), broker.output()] {
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &output.lines_for_leak_check());
        }
    }
}
