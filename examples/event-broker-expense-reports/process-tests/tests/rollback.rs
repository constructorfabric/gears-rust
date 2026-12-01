//! The reports worker when its report transaction rolls back, with the
//! running broker: the transaction stores nothing and enqueues nothing, the
//! handler asks for the request again, and once the cause is gone the request
//! commits once, with both results published once.
//!
//! Each test breaks the transaction while the worker runs, with one statement
//! on the worker's own database file, and restores it with one more. The
//! worker's connections see each schema change at their next statement.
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

/// The bound on each SSE frame, on the second rollback line and on the commit
/// after the restore. A rolled-back request comes again after the consumer's
/// retry backoff, 1 s at first and doubled each time
/// (`gears/system/event-broker/event-broker-sdk/src/consumer/types.rs:352-355`,
/// `consumer/dispatcher.rs:1147-1151`): the second rollback line comes about
/// 1 s after the first. The test restores right after that line, so the next
/// attempt, the one that commits, comes 2 s after it, or 4 s if a third
/// rollback came first; each attempt adds the handler's few local statements.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

/// The line a worker logs once a report and its two results committed.
const READY_COMMITTED: &str = "report ready committed";

/// The line a worker logs when the report transaction rolls back.
const ROLLED_BACK: &str = "report transaction rolled back; the request will be delivered again";

/// The line the outbox logs when a wake that holds enqueued rows is dropped
/// without being fired or discarded
/// (`libs/toolkit-db/src/outbox/wake.rs:119-128`).
const WAKE_DROPPED: &str = "Wake dropped unhandled: any committed rows wait for the cold \
                            reconciler. fire() after commit, discard() on rollback.";

/// The line the consumer logs when the seek after a re-JOIN fails
/// (`gears/system/event-broker/event-broker-sdk/src/consumer/dispatcher.rs:513-528`,
/// `:1310-1314`); a re-JOIN reads the offsets table.
const SEEK_FAILED: &str = "transactional seek after JOIN failed; re-joining";

const TOPIC: &str = "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1";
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

/// The outbox rows enqueued after the first report's two results, which take
/// ids 1 and 2 of the fresh file's `AUTOINCREMENT` ids, never reused:
/// `toolkit_outbox_body` holds each payload, `toolkit_outbox_incoming` and
/// `toolkit_outbox_outgoing` point at it before and after the outbox orders
/// it.
const OUTBOX_ROWS_AFTER_THE_FIRST_REPORT: [&str; 3] = [
    "SELECT * FROM toolkit_outbox_body WHERE id > 2",
    "SELECT * FROM toolkit_outbox_incoming WHERE body_id > 2",
    "SELECT * FROM toolkit_outbox_outgoing WHERE body_id > 2",
];

/// The `reports` row of the report id bound to `?`, whole.
const REPORT_ROW: &str = "SELECT * FROM reports WHERE report_id = ?";

/// The group id the worker stored for the tenant id bound to `?`.
const STORED_GROUP: &str = "SELECT group_id FROM worker_consumer_group WHERE tenant_id = ?";

/// The consumer offsets table, whole.
const OFFSETS: &str = "SELECT * FROM evbk_consumer_offsets ORDER BY consumer_group_id, partition";

/// The consumer offsets table under [`RENAME_OFFSETS_AWAY`]'s name, whole.
const OFFSETS_AWAY: &str =
    "SELECT * FROM evbk_consumer_offsets_away ORDER BY consumer_group_id, partition";

/// Renames the consumer offsets table, so an offset write fails.
const RENAME_OFFSETS_AWAY: &str =
    "ALTER TABLE evbk_consumer_offsets RENAME TO evbk_consumer_offsets_away";

/// Renames the consumer offsets table back from [`RENAME_OFFSETS_AWAY`].
const RENAME_OFFSETS_BACK: &str =
    "ALTER TABLE evbk_consumer_offsets_away RENAME TO evbk_consumer_offsets";

/// Creates a trigger that refuses the outbox insert of every completed result.
const REFUSE_COMPLETED: &str = "CREATE TRIGGER refuse_completed \
                                BEFORE INSERT ON toolkit_outbox_body \
                                WHEN CAST(NEW.payload AS TEXT) \
                                LIKE '%fabrikam.finance.reports.completed.v1~%' \
                                BEGIN SELECT RAISE(ABORT, \
                                'process-tests refuse a completed result'); END";

/// Drops [`REFUSE_COMPLETED`]'s trigger.
const ACCEPT_COMPLETED: &str = "DROP TRIGGER refuse_completed";

/// A worker completes Alice's first request. The test then renames the
/// offsets table away, so the next transaction fails at the offset write,
/// after the report row. Alice's second request rolls back and comes again:
/// no row, no outbox row, no committed line. Once the table is back, the
/// request commits once and both of its results are published once.
#[expect(
    clippy::too_many_lines,
    reason = "one scenario read top to bottom; its expected bodies stay inline"
)]
#[tokio::test(flavor = "multi_thread")]
async fn a_rollback_after_the_report_row_stores_nothing_and_retries_until_the_offset_commits() {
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
    // The type's partition key is `/id`: both ids hash to partition 3 of 8.
    let first_id = "e5700000-0000-4000-8000-000000000003";
    let second_id = "e5700000-0000-4000-8000-000000000005";
    let first_report = "f5700000-0000-4000-8000-000000000003";
    let second_report = "f5700000-0000-4000-8000-000000000005";
    let read_back = |frame: &Value, member: &str| frame["payload"][member].clone();

    // Warm-up: the consumer has loaded its offset and the outbox has
    // published, so its pipeline runs.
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

    database.execute_while_used(RENAME_OFFSETS_AWAY).await;
    let request = BrokerCalls::requested(second_id, second_report, 1);
    let published = calls.publish(&alice, &request).await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
    let rollbacks = worker
        .wait_for_events_by(ROLLED_BACK, 2, Instant::now() + REQUEST_BOUND)
        .await;
    let rolled_back = json!({
        "message": ROLLED_BACK,
        "tenant": TENANT_A,
        "owner": ALICE,
        "sequence": 2,
        // The offset write's error, the SDK's offset-manager variant, which
        // shows no source.
        "error": "offset manager error",
    });
    // Exactly two: a third attempt comes at least 2 s after the second (the
    // consumer's retry backoff, 1 s and then doubled,
    // `gears/system/event-broker/event-broker-sdk/src/consumer/types.rs:352-355`,
    // `consumer/dispatcher.rs:1147-1151`), and the wait returns within one
    // 100 ms poll of the second line (`POLL_INTERVAL`,
    // `tests/common/process.rs:28`, `:472-487`): about 1.9 s of margin, both
    // sides on monotonic clocks.
    assert_eq!(rollbacks, [rolled_back.clone(), rolled_back.clone()]);
    let second_key = vec![ReportsDatabase::uuid_value(second_report)];
    let second_rows = database
        .read_rows_while_used(REPORT_ROW, second_key.clone())
        .await;
    assert_eq!(second_rows, Vec::<Value>::new());
    for sql in OUTBOX_ROWS_AFTER_THE_FIRST_REPORT {
        let rows = database.read_rows_while_used(sql, Vec::new()).await;
        assert_eq!(rows, Vec::<Value>::new(), "{sql}");
    }
    let tenant = vec![ReportsDatabase::uuid_value(TENANT_A)];
    let groups = database.read_rows_while_used(STORED_GROUP, tenant).await;
    let [group] = groups.as_slice() else {
        panic!("one stored group of tenant A: {groups:?}");
    };
    let offsets = database
        .read_rows_while_used(OFFSETS_AWAY, Vec::new())
        .await;
    let [offset] = offsets.as_slice() else {
        panic!("one stored offset: {offsets:?}");
    };
    // The SDK stamps `updated_at` with the worker's clock: read back.
    assert_eq!(
        offsets,
        [json!({
            "consumer_group_id": group["group_id"],
            "topic": TOPIC,
            "partition": 3,
            "committed_offset": 1,
            "updated_at": offset["updated_at"],
        })]
    );
    // Read after the second rollback line: an attempt logs its lines before
    // its rollback line.
    let lines = worker.output().redacted_lines();
    assert_eq!(
        events(&lines, READY_COMMITTED),
        vec![first_committed.clone()]
    );
    // The offset write fails before either enqueue, so no wake exists yet.
    assert_eq!(events(&lines, WAKE_DROPPED), Vec::<Value>::new());
    // A retry keeps the stream; a re-JOIN would seek through the missing
    // table.
    assert_eq!(events(&lines, SEEK_FAILED), Vec::<Value>::new());

    database.execute_while_used(RENAME_OFFSETS_BACK).await;
    let committed = worker
        .wait_for_events_by(READY_COMMITTED, 2, Instant::now() + REQUEST_BOUND)
        .await;
    assert_eq!(
        committed,
        [
            first_committed,
            json!({
                "message": READY_COMMITTED,
                "tenant": TENANT_A,
                "owner": ALICE,
                "event_type": READY,
                "sequence": 2,
                "report_id": second_report,
                "replica": HARNESS_REPLICA_ID,
            }),
        ]
    );
    let second_rows = database.read_rows_while_used(REPORT_ROW, second_key).await;
    let [second_row] = second_rows.as_slice() else {
        panic!("the second report: {second_rows:?}");
    };
    // The worker stamps `completed_at` with its clock: read back.
    assert_eq!(
        second_rows,
        [json!({
            "report_id": second_report,
            "tenant_id": TENANT_A,
            "owner_id": ALICE,
            "travel_cents": 12000,
            "meals_cents": 3500,
            "total_cents": 15500,
            "handled_by": HARNESS_REPLICA_ID,
            "completed_at": second_row["completed_at"],
        })]
    );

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
                    "subject": second_report,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": read_back(&ready, "occurred_at"),
                    "trace_parent": null,
                    "data": { "report_id": second_report },
                    // Each report's completed event follows its ready event
                    // on the tenant's partition: the rolled-back attempts
                    // published nothing in between.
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
    assert_eq!(events(&lines, READY_COMMITTED), committed);
    let rollbacks = events(&lines, ROLLED_BACK);
    assert_eq!(rollbacks, vec![rolled_back; rollbacks.len()]);
    assert_eq!(events(&lines, WAKE_DROPPED), Vec::<Value>::new());
    assert_eq!(events(&lines, SEEK_FAILED), Vec::<Value>::new());
    for output in [worker.output(), broker.output()] {
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &output.lines_for_leak_check());
        }
    }
}

/// A worker completes Alice's first request. The test then adds a trigger
/// that refuses the outbox insert of a completed result, so the next
/// transaction enqueues the ready result and fails at the completed one, and
/// the handler discards the ready result's wake. Alice's second request rolls
/// back and comes again: no row, no outbox row, no committed line, no wake
/// dropped unhandled. Once the trigger is gone, the request commits once and
/// both of its results are published once.
#[expect(
    clippy::too_many_lines,
    reason = "one scenario read top to bottom; its expected bodies stay inline"
)]
#[tokio::test(flavor = "multi_thread")]
async fn a_failing_second_enqueue_discards_the_first_wake_and_retries_until_both_results_commit() {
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
    // The type's partition key is `/id`: both ids hash to partition 4 of 8.
    let first_id = "e5710000-0000-4000-8000-000000000001";
    let second_id = "e5710000-0000-4000-8000-000000000003";
    let first_report = "f5710000-0000-4000-8000-000000000001";
    let second_report = "f5710000-0000-4000-8000-000000000003";
    let read_back = |frame: &Value, member: &str| frame["payload"][member].clone();

    // Warm-up: the consumer has loaded its offset and the outbox has
    // published, so its pipeline runs: a wake dropped unfired now logs
    // `WAKE_DROPPED`.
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

    // A trigger fires only for inserts after it exists, so the first report's
    // completed result, enqueued before, never meets it; the ready result's
    // payload names another type.
    database.execute_while_used(REFUSE_COMPLETED).await;
    let request = BrokerCalls::requested(second_id, second_report, 1);
    let published = calls.publish(&alice, &request).await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
    let rollbacks = worker
        .wait_for_events_by(ROLLED_BACK, 2, Instant::now() + REQUEST_BOUND)
        .await;
    let rolled_back = json!({
        "message": ROLLED_BACK,
        "tenant": TENANT_A,
        "owner": ALICE,
        "sequence": 2,
        // The trigger's refusal, as the producer's outbox error shows it:
        // SQLite's extended code 1811, a constraint a trigger raised.
        "error": "outbox: Query Error: error returned from database: (code: 1811) \
                  process-tests refuse a completed result",
    });
    // Exactly two: a third attempt comes at least 2 s after the second (the
    // consumer's retry backoff, 1 s and then doubled,
    // `gears/system/event-broker/event-broker-sdk/src/consumer/types.rs:352-355`,
    // `consumer/dispatcher.rs:1147-1151`), and the wait returns within one
    // 100 ms poll of the second line (`POLL_INTERVAL`,
    // `tests/common/process.rs:28`, `:472-487`): about 1.9 s of margin, both
    // sides on monotonic clocks.
    assert_eq!(rollbacks, [rolled_back.clone(), rolled_back.clone()]);
    let second_key = vec![ReportsDatabase::uuid_value(second_report)];
    let second_rows = database
        .read_rows_while_used(REPORT_ROW, second_key.clone())
        .await;
    assert_eq!(second_rows, Vec::<Value>::new());
    for sql in OUTBOX_ROWS_AFTER_THE_FIRST_REPORT {
        let rows = database.read_rows_while_used(sql, Vec::new()).await;
        assert_eq!(rows, Vec::<Value>::new(), "{sql}");
    }
    let tenant = vec![ReportsDatabase::uuid_value(TENANT_A)];
    let groups = database.read_rows_while_used(STORED_GROUP, tenant).await;
    let [group] = groups.as_slice() else {
        panic!("one stored group of tenant A: {groups:?}");
    };
    let offsets = database.read_rows_while_used(OFFSETS, Vec::new()).await;
    let [offset] = offsets.as_slice() else {
        panic!("one stored offset: {offsets:?}");
    };
    // The SDK stamps `updated_at` with the worker's clock: read back.
    assert_eq!(
        offsets,
        [json!({
            "consumer_group_id": group["group_id"],
            "topic": TOPIC,
            "partition": 4,
            "committed_offset": 1,
            "updated_at": offset["updated_at"],
        })]
    );
    // Read after the second rollback line: an attempt logs its lines, a
    // dropped wake's included, before its rollback line.
    let lines = worker.output().redacted_lines();
    assert_eq!(
        events(&lines, READY_COMMITTED),
        vec![first_committed.clone()]
    );
    assert_eq!(events(&lines, WAKE_DROPPED), Vec::<Value>::new());

    database.execute_while_used(ACCEPT_COMPLETED).await;
    let committed = worker
        .wait_for_events_by(READY_COMMITTED, 2, Instant::now() + REQUEST_BOUND)
        .await;
    assert_eq!(
        committed,
        [
            first_committed,
            json!({
                "message": READY_COMMITTED,
                "tenant": TENANT_A,
                "owner": ALICE,
                "event_type": READY,
                "sequence": 2,
                "report_id": second_report,
                "replica": HARNESS_REPLICA_ID,
            }),
        ]
    );
    let second_rows = database.read_rows_while_used(REPORT_ROW, second_key).await;
    let [second_row] = second_rows.as_slice() else {
        panic!("the second report: {second_rows:?}");
    };
    // The worker stamps `completed_at` with its clock: read back.
    assert_eq!(
        second_rows,
        [json!({
            "report_id": second_report,
            "tenant_id": TENANT_A,
            "owner_id": ALICE,
            "travel_cents": 12000,
            "meals_cents": 3500,
            "total_cents": 15500,
            "handled_by": HARNESS_REPLICA_ID,
            "completed_at": second_row["completed_at"],
        })]
    );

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
                    "subject": second_report,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": read_back(&ready, "occurred_at"),
                    "trace_parent": null,
                    "data": { "report_id": second_report },
                    // Each report's completed event follows its ready event
                    // on the tenant's partition: the ready results the
                    // rolled-back attempts enqueued were never published.
                    "partition": 5,
                    "sequence": 3,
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
    assert_eq!(events(&lines, READY_COMMITTED), committed);
    let rollbacks = events(&lines, ROLLED_BACK);
    assert_eq!(rollbacks, vec![rolled_back; rollbacks.len()]);
    assert_eq!(events(&lines, WAKE_DROPPED), Vec::<Value>::new());
    for output in [worker.output(), broker.output()] {
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &output.lines_for_leak_check());
        }
    }
}
