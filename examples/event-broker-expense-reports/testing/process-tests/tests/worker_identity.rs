//! The reports worker's service identity at run time, with the running
//! broker: its token provider refreshes each tenant client's token before it
//! expires, and every call the worker makes to the broker carries the
//! provider's current token, so the worker keeps publishing after its first
//! token expired.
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
    Policy, Role, RunningBroker, Service, Topology, WORKER_A_SECRET, WORKER_B_SECRET,
    assert_never_logged, events,
};

/// The bound on each SSE frame and on the second committed line. A request
/// commits within milliseconds of its delivery, and the commit wakes the
/// worker's outbox, which publishes the result at once. The broker sends a
/// heartbeat on a stream idle for 5 s (its default `heartbeat_interval_secs`),
/// 5 s inside this bound.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

/// The lifetime of every worker token the `TestIdp` issues in this test: its
/// `expires_in` and `exp - iat`.
const WORKER_TOKEN_LIFETIME: Duration = Duration::from_secs(3);

/// How long past a token's `exp` the broker's OIDC plugin accepts it here.
const CLOCK_SKEW_LEEWAY: Duration = Duration::from_secs(1);

/// How long the test waits after Alice's first ready event: past the first
/// worker token's 3 s lifetime plus the broker's 1 s leeway, so a request
/// still carrying that token is refused. `exp` and the plugin's clock are in
/// whole seconds, and the plugin refuses a token once `exp < now - leeway`:
/// at most 3 s lifetime + 1 s leeway + 1 s of rounding = 5 s after the token
/// was issued. The first token was issued at the worker's sign-in, before it
/// was ready and before Alice's first request, so it is older than 5 s when
/// the second request is published.
const TOKEN_EXPIRED_WAIT: Duration = Duration::from_secs(5);

/// The line a worker logs once a report and its two results committed.
const READY_COMMITTED: &str = "report ready committed";

/// The worker client of tenant A, the one Alice's requests reach.
const WORKER_A_CLIENT: &str = "reports-worker-a";

const READY: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~";
const REPORT_SUBJECT_TYPE: &str = "gts.fabrikam.finance.reports.report.v1~";

const TENANT_A: &str = "a0000000-0000-4000-8000-000000000001";
const ALICE: &str = "11000000-0000-4000-8000-000000000001";

/// The replica id the harness gives every worker of these tests.
const HARNESS_REPLICA_ID: &str = "reports-worker-0";

/// The source the worker's producer stamps on every result it publishes.
const WORKER_SOURCE: &str = "reports-worker";

/// Worker tokens live 3 s and the broker accepts a token 1 s past its `exp`,
/// while the worker's token provider keeps its own settings. The worker
/// publishes Alice's first report; the test waits until the first token is
/// refused; Alice's second request then commits once and its ready event
/// reaches her stream once: the worker published it with a newer token. The
/// `TestIdp` answered tenant A's client at least twice, and no secret appears
/// in any process's output.
#[tokio::test(flavor = "multi_thread")]
async fn a_worker_keeps_working_after_its_first_token_expires() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let broker = RunningBroker::start(&BrokerTopology {
        clock_skew_leeway: CLOCK_SKEW_LEEWAY,
        ..BrokerTopology::new(&binaries, &idp, &contract, &policy)
    })
    .await;
    let topology = Topology::new(&binaries, &idp, &bases, &policy).with_running_broker(&broker);
    let calls = BrokerCalls::new(&broker);
    let alice = idp.token(TestClaims::of(Persona::Alice));
    // The type's partition key is `/id`: both ids hash to partition 7 of 8.
    let first_id = "e5900000-0000-4000-8000-000000000002";
    let second_id = "e5900000-0000-4000-8000-000000000003";
    let first_report = "f5900000-0000-4000-8000-000000000002";
    let second_report = "f5900000-0000-4000-8000-000000000003";
    let read_back = |frame: &Value, member: &str| frame["payload"][member].clone();

    idp.set_client_token_lifetime(WORKER_TOKEN_LIFETIME);
    let mut worker = Service::start(&topology, Role::Worker).await;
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
                    // The ready type keeps the default partition key, the
                    // event's tenant: tenant A hashes to partition 5 of 8.
                    "partition": 5,
                    "sequence": 1,
                    "sequence_time": read_back(&first_ready, "sequence_time"),
                },
            }),
        )
    );

    tokio::time::sleep(TOKEN_EXPIRED_WAIT).await;
    let request = BrokerCalls::requested(second_id, second_report, 1);
    let published = calls.publish(&alice, &request).await;
    assert_eq!(published, (StatusCode::ACCEPTED, String::new()));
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
    // Read on the stream open since the first ready event: the worker
    // published the second one after the first token was refused.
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
                    // Each report's completed event follows its ready event
                    // on the tenant's partition.
                    "partition": 5,
                    "sequence": 3,
                    "sequence_time": read_back(&second_ready, "sequence_time"),
                },
            }),
        )
    );
    // A ready event published twice would be this frame.
    let (kind, idle) = readies.next(REQUEST_BOUND).await;
    assert_eq!(
        (kind.as_str(), &idle),
        (
            "heartbeat",
            &json!({ "kind": "heartbeat", "at": idle["at"] })
        ),
    );

    assert_eq!(
        events(&worker.output().redacted_lines(), READY_COMMITTED),
        committed
    );
    let requests = idp.client_credentials_requests(WORKER_A_CLIENT);
    assert!(
        requests >= 2,
        "token requests of {WORKER_A_CLIENT}: {requests}, expected at least 2 (the first and a \
         refresh)"
    );
    for lines in [
        worker.output(),
        policy.output(),
        bases.output(),
        contract.output(),
        flight_control.output(),
        broker.output(),
    ]
    .map(common::Output::lines_for_leak_check)
    {
        for secret in [PLATFORM_SECRET, WORKER_A_SECRET, WORKER_B_SECRET] {
            assert_never_logged(secret, &lines);
        }
    }
}
