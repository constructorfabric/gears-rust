//! The reports worker's consumer group when another pod stores its tenant's
//! group first, with the running broker: the worker deletes the group it
//! created and takes the stored one; a start-up attempt fails after three
//! rounds that never store a group, and the worker tries again until it
//! stores one.
//!
//! A `BEFORE INSERT` trigger on the worker's database stands in for the other
//! pod: it inserts its group for the tenant just before the worker's own
//! insert, which then conflicts and inserts nothing. The test creates the
//! trigger before the worker starts.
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
    Policy, ReportsDatabase, Role, RunningBroker, START_BOUND, Service, Topology, events,
};

/// The bound on each SSE frame.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

/// The line a worker logs when the group its database stores is gone from
/// the broker.
const GROUP_GONE: &str = "stored consumer group is gone from the broker; creating a new one";

/// The line a worker logs after each start-up attempt that failed.
const START_FAILED: &str = "worker start failed; trying again";

/// The line a worker logs once every tenant consumer joined its group.
const WORKER_READY: &str = "worker ready: every tenant consumer joined";

/// The line a worker logs once a report and its two results committed.
const READY_COMMITTED: &str = "report ready committed";

const READY: &str = gts_id!("gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~");
const REPORT_SUBJECT_TYPE: &str = gts_id!("gts.fabrikam.finance.reports.report.v1~");
const CONSUMER_GROUP: &str = gts_id!("gts.cf.core.events.consumer_group.v1~");

const TENANT_A: &str = "a0000000-0000-4000-8000-000000000001";
const TENANT_B: &str = "b0000000-0000-4000-8000-000000000002";
const ALICE: &str = "11000000-0000-4000-8000-000000000001";
const WORKER_A: &str = "22000000-0000-4000-8000-000000000001";

/// The replica id the harness gives every worker of these tests.
const HARNESS_REPLICA_ID: &str = "reports-worker-0";

/// The source the worker's producer stamps on every result it publishes.
const WORKER_SOURCE: &str = "reports-worker";

/// Tenant A's row of `worker_consumer_group`.
const STORED_GROUP: &str = "SELECT tenant_id, group_id FROM worker_consumer_group \
                            WHERE tenant_id = ?";

/// The triggers in the worker's database.
const TRIGGERS: &str = "SELECT name FROM sqlite_master WHERE type = 'trigger'";

/// Another pod, as worker-a, created group W and stores it just before the
/// worker's own insert. The worker deletes the group it created and takes W:
/// tenant A's row names W, W is worker-a's tenant's only group at the
/// broker, and Alice's request completes.
#[tokio::test(flavor = "multi_thread")]
async fn a_pod_that_loses_the_store_race_deletes_its_group_and_takes_the_stored_one() {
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
    let request_id = "e5800000-0000-4000-8000-000000000002";
    let report = "f5800000-0000-4000-8000-000000000002";
    let read_back = |item: &Value, member: &str| item[member].clone();

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let created = calls.create_consumer_group(&worker_a).await;
    let Some(stored_group) = created.strip_prefix(CONSUMER_GROUP) else {
        panic!("a consumer group id: {created:?}");
    };
    // The worker binds each id as a 16-byte blob; tenant B's inserts pass.
    let trigger = format!(
        "CREATE TRIGGER another_pod_stores_first BEFORE INSERT ON worker_consumer_group \
         WHEN NEW.tenant_id = X'a0000000000040008000000000000001' \
         BEGIN INSERT INTO worker_consumer_group (tenant_id, group_id) \
         VALUES (NEW.tenant_id, X'{}'); END",
        stored_group.replace('-', "")
    );
    database.execute(&trigger, Vec::new()).await;

    let mut worker = Service::start_with(&topology, Role::Worker, &shared).await;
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
    // The worker's groups are settled before its consumers start.
    database
        .execute_while_used("DROP TRIGGER another_pod_stores_first")
        .await;
    let triggers = database.read_rows_while_used(TRIGGERS, Vec::new()).await;
    assert_eq!(triggers, Vec::<Value>::new());

    let stored = database
        .read_rows_while_used(STORED_GROUP, vec![ReportsDatabase::uuid_value(TENANT_A)])
        .await;
    assert_eq!(
        stored,
        [json!({ "tenant_id": TENANT_A, "group_id": stored_group })]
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
                    "id": created,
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
        Vec::<Value>::new()
    );
}

/// Before every insert of the worker, another pod stores group U, which the
/// broker never had. Each round the worker loses the insert and deletes its own
/// group; a round that finds U stored finds it gone and forgets it first:
/// rounds 2 and 3 of the first attempt, every round of the later ones. After
/// the third round the start-up attempt fails and the worker tries again 1 s
/// later, then 2 s later, answering `/readyz` 503 meanwhile. Once the other pod
/// stops storing first, the next attempt stores the worker's own group: the
/// worker logs that it is ready, tenant A's row names that group, and it is
/// worker-a's tenant's only group at the broker.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_that_cannot_store_its_group_keeps_trying_and_is_ready_once_it_can() {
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
    let worker_a = idp.token(TestClaims::of(Persona::WorkerA));
    let unknown_group = "9a580000-0000-4000-8000-000000000003";
    let read_back = |item: &Value, member: &str| item[member].clone();

    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    // The worker binds each id as a 16-byte blob; tenant B's inserts pass.
    let trigger = "CREATE TRIGGER another_pod_always_stores_first BEFORE INSERT \
                   ON worker_consumer_group \
                   WHEN NEW.tenant_id = X'a0000000000040008000000000000001' \
                   BEGIN INSERT INTO worker_consumer_group (tenant_id, group_id) \
                   VALUES (NEW.tenant_id, X'9a580000000040008000000000000003'); END";
    database.execute(trigger, Vec::new()).await;

    let mut worker = Service::start_unready(&topology, Role::Worker, &shared).await;
    let failed = worker
        .wait_for_events_by(START_FAILED, 2, tokio::time::Instant::now() + START_BOUND)
        .await;
    let gone_lines = events(&worker.output().redacted_lines(), GROUP_GONE);
    let readyz = worker.readyz().await;
    database
        .execute_while_used("DROP TRIGGER another_pod_always_stores_first")
        .await;
    let ready = worker.wait_for_event(WORKER_READY).await;
    worker.wait_until_ready().await;

    // A third attempt may already have begun when the lines are read: only
    // the first two failed attempts, and their five lost-group lines (two,
    // then three), are asserted.
    let failed_line = |attempt: u32, retry_in_ms: u64| {
        json!({
            "message": START_FAILED,
            "replica": HARNESS_REPLICA_ID,
            "attempt": attempt,
            "retry_in_ms": retry_in_ms,
            "error": "the consumer group of tenant a0000000-0000-4000-8000-000000000001 was \
                      not found or created: no consumer group was stored for the tenant in 3 \
                      rounds",
        })
    };
    let gone = json!({ "message": GROUP_GONE, "tenant": TENANT_A, "group": unknown_group });
    let (Some(first_failed), Some(first_gone)) = (failed.get(..2), gone_lines.get(..5)) else {
        panic!("two failed attempts and five lost-group lines: {failed:?}, {gone_lines:?}");
    };
    assert_eq!(
        (first_failed, first_gone, readyz),
        (
            &[failed_line(1, 1000), failed_line(2, 2000)][..],
            &[gone.clone(), gone.clone(), gone.clone(), gone.clone(), gone][..],
            StatusCode::SERVICE_UNAVAILABLE,
        )
    );
    assert_eq!(
        ready,
        json!({
            "message": WORKER_READY,
            "replica": HARNESS_REPLICA_ID,
            "tenants": format!("{TENANT_A}, {TENANT_B}"),
        })
    );

    let triggers = database.read_rows_while_used(TRIGGERS, Vec::new()).await;
    assert_eq!(triggers, Vec::<Value>::new());
    let listed = calls.list_consumer_groups(&worker_a).await;
    let item = listed
        .1
        .as_ref()
        .map_or(Value::Null, |body| body["items"][0].clone());
    let own_group = read_back(&item, "id");
    let Some(own_group_id) = own_group
        .as_str()
        .and_then(|id| id.strip_prefix(CONSUMER_GROUP))
    else {
        panic!("a consumer group id: {own_group}");
    };
    let stored = database
        .read_rows_while_used(STORED_GROUP, vec![ReportsDatabase::uuid_value(TENANT_A)])
        .await;
    assert_eq!(
        stored,
        [json!({ "tenant_id": TENANT_A, "group_id": own_group_id })]
    );
    assert_eq!(
        listed,
        (
            StatusCode::OK,
            Some(json!({
                "items": [{
                    "id": own_group,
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
    assert_ne!(own_group_id, unknown_group);
}
