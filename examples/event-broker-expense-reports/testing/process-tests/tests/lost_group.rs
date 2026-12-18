//! The reports worker's consumer group when the group its database stores is
//! gone from the broker, with the running broker: the worker creates a new
//! group, stores it in place of the lost one, and serves its tenant with it.
//!
//! The test writes the lost group into the worker's database before the
//! worker starts, and reads the stored group back while the worker runs.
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
    Binaries, BrokerCalls, BrokerTopology, Contract, EventBases, FlightControl, PLATFORM_SECRET,
    Policy, ReportsDatabase, Role, RunningBroker, Service, Topology, events,
};

/// The bound on each SSE frame.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

/// The line a worker logs when the group its database stores is gone from
/// the broker.
const GROUP_GONE: &str = "stored consumer group is gone from the broker; creating a new one";

/// The line a worker logs once a report and its two results committed.
const READY_COMMITTED: &str = "report ready committed";

const READY: &str = gts_id!("gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~");
const REPORT_SUBJECT_TYPE: &str = gts_id!("gts.fabrikam.finance.reports.report.v1~");
const CONSUMER_GROUP: &str = gts_id!("gts.cf.core.events.consumer_group.v1~");

const TENANT_A: &str = "a0000000-0000-4000-8000-000000000001";
const ALICE: &str = "11000000-0000-4000-8000-000000000001";
const WORKER_A: &str = "22000000-0000-4000-8000-000000000001";

/// The replica id the harness gives every worker of these tests.
const HARNESS_REPLICA_ID: &str = "reports-worker-0";

/// The source the worker's producer stamps on every result it publishes.
const WORKER_SOURCE: &str = "reports-worker";

/// Tenant A's row of `worker_consumer_group`.
const STORED_GROUP: &str = "SELECT tenant_id, group_id FROM worker_consumer_group \
                            WHERE tenant_id = ?";

/// Tenant A's database row names a group the broker never had. The worker
/// logs it gone once, creates a new group and stores it in its place, and
/// Alice's request completes on it: tenant A's row then names the new group,
/// the only group of worker-a's tenant at the broker.
#[tokio::test(flavor = "multi_thread")]
async fn a_stored_group_the_broker_does_not_know_is_replaced_by_a_new_one() {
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
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));
    let lost_group = "9a580000-0000-4000-8000-000000000001";
    let request_id = "e5800000-0000-4000-8000-000000000001";
    let report = "f5800000-0000-4000-8000-000000000001";
    let read_back = |item: &Value, member: &str| item[member].clone();

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let inserted = database
        .execute(
            "INSERT INTO worker_consumer_group (tenant_id, group_id) VALUES (?, ?)",
            vec![
                ReportsDatabase::uuid_value(TENANT_A),
                ReportsDatabase::uuid_value(lost_group),
            ],
        )
        .await;
    assert_eq!(inserted, 1);

    let mut worker = Service::start_with(&topology, Role::Worker, &shared).await;
    let gone = worker.wait_for_event(GROUP_GONE).await;
    assert_eq!(
        gone,
        json!({ "message": GROUP_GONE, "tenant": TENANT_A, "group": lost_group })
    );

    let request = BrokerCalls::requested(request_id, report, 0);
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
            "sequence": 1,
            "report_id": report,
            "replica": HARNESS_REPLICA_ID,
        })
    );

    let stored = database
        .read_rows_while_used(STORED_GROUP, vec![ReportsDatabase::uuid_value(TENANT_A)])
        .await;
    let [row] = stored.as_slice() else {
        panic!("tenant A's stored group: {stored:?}");
    };
    let new_group = row["group_id"].as_str().unwrap_or_default().to_owned();
    assert_eq!(
        (row, new_group == lost_group),
        (
            &json!({ "tenant_id": TENANT_A, "group_id": new_group }),
            false
        )
    );
    // Listed before Alice's first read: her reader group is a group of
    // tenant A too, and the list holds every group of the caller's tenant.
    let listed = calls.list_consumer_groups(&worker_a).await;
    let item = listed
        .1
        .as_ref()
        .map_or(Value::Null, |body| body["items"][0].clone());
    assert_eq!(
        listed,
        (
            StatusCode::OK,
            Some(json!({
                "items": [{
                    "id": format!("{CONSUMER_GROUP}{new_group}"),
                    "kind": "anonymous",
                    "tenant": TENANT_A,
                    "owner_principal": WORKER_A,
                    "description": null,
                    "created_at": read_back(&item, "created_at"),
                }],
                "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 25 },
            })),
        )
    );

    let mut readies = calls.read_from_earliest(&alice, READY, "only_mine").await;
    let (kind, ready) = readies.next_after_heartbeats(REQUEST_BOUND).await;
    let payload = &ready["payload"];
    assert_eq!(
        (kind.as_str(), &ready),
        (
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
    assert_eq!(
        events(&worker.output().redacted_lines(), GROUP_GONE),
        [gone]
    );
}
