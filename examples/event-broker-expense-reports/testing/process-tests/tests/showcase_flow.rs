//! The example's flow end to end, with both roles of the reports service on
//! one database: a user submits through the api, her ready event carries
//! only the report's id, and the api answers her read of that id at once
//! with the report the worker stored. Another user of her tenant sees the
//! tenant's count of completed reports grow by one per completed report.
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

use std::collections::BTreeMap;
use std::time::Duration;

use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use reqwest::StatusCode;
use serde_json::{Value, json};

use common::{
    Binaries, BrokerCalls, BrokerTopology, Contract, EventBases, FlightControl, PLATFORM_SECRET,
    Policy, ReportsDatabase, Role, RunningBroker, Service, Topology, assert_never_logged,
    json_body,
};

/// The bound on each request with its body, and on each wait for a ready
/// event: the stream interleaves heartbeats every 5 s.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

/// The bound on reading every ready event and its report: the worker
/// completes each request on a local SQLite file in well under a second, so
/// the 20 fit with a wide margin.
const FLOW_BOUND: Duration = Duration::from_secs(60);

/// How many reports Alice submits.
const SUBMISSIONS: u64 = 20;

const ROUTE: &str = "/reports/v1/reports";

const ACTIVITY_ROUTE: &str = "/reports/v1/tenant-activity";

/// How many reports Alice submits while Bob watches the count.
const COUNTED: u64 = 3;

const READY: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~";
const COMPLETED: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.completed.v1~";
const REPORT_SUBJECT_TYPE: &str = "gts.fabrikam.finance.reports.report.v1~";
const ACTIVITY_SUBJECT_TYPE: &str = "gts.fabrikam.finance.reports.activity.v1~";

const TENANT_A: &str = "a0000000-0000-4000-8000-000000000001";
const ALICE: &str = "11000000-0000-4000-8000-000000000001";

/// The partition tenant A's completed events go to: their subject is the
/// tenant.
const ACTIVITY_PARTITION: u32 = 5;

/// The source the worker's producer stamps on every result it publishes.
const WORKER_SOURCE: &str = "reports-worker";

/// One answer of the api: its status and its JSON body.
type Answer = (StatusCode, Option<Value>);

/// Alice submits 20 reports through the api, each with its own amounts. For
/// each ready event on her own stream, its `data` is exactly the report's id,
/// and her read of that id, sent as the frame arrives, answers 200 with the
/// report: never 404, since the worker commits the row before the event is
/// published. Every submitted report arrives once.
#[tokio::test(flavor = "multi_thread")]
async fn a_ready_event_carries_only_the_id_and_the_report_is_readable_at_once() {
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
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let client = reqwest::Client::builder()
        .timeout(REQUEST_BOUND)
        .build()
        .unwrap_or_else(|error| panic!("build the HTTP client: {error}"));
    let send = |request: reqwest::RequestBuilder| async move {
        let response = request
            .send()
            .await
            .unwrap_or_else(|error| panic!("send to the api: {error}"));
        let answer: Answer = (response.status(), json_body(response).await);
        answer
    };
    let read_back = |frame: &Value, member: &str| frame["payload"][member].clone();

    // Migrated once, so the two roles never migrate the file at the same time.
    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let worker = Service::start_with(&topology, Role::Worker, &shared).await;
    let api = Service::start_with(&topology, Role::Api, &shared).await;
    let broker_calls = BrokerCalls::new(&broker);
    // Open before the first submission, so each read follows its frame.
    let mut readies = broker_calls
        .read_from_earliest(&alice, READY, "only_mine")
        .await;

    // Each report's amounts, by its id.
    let mut submitted = BTreeMap::new();
    for n in 1..=SUBMISSIONS {
        let (travel, meals) = (1000 + n, 100 + n);
        let answer = send(
            client
                .post(api.url(ROUTE))
                .bearer_auth(&alice)
                .json(&json!({ "travel_cents": travel, "meals_cents": meals })),
        )
        .await;
        let report_id = answer
            .1
            .as_ref()
            .map_or(Value::Null, |body| body["report_id"].clone());
        assert_eq!(
            answer,
            (
                StatusCode::ACCEPTED,
                Some(json!({ "report_id": report_id }))
            )
        );
        let Some(report) = report_id.as_str() else {
            panic!("a report id: {report_id}");
        };
        submitted.insert(report.to_owned(), (travel, meals));
    }

    // Each ready event and the read sent as it arrived.
    let read = tokio::time::timeout(FLOW_BOUND, async {
        let mut read = Vec::new();
        for _ in 0..SUBMISSIONS {
            let (kind, ready) = readies.next_after_heartbeats(REQUEST_BOUND).await;
            let report = ready["payload"]["subject"].as_str().unwrap_or_default();
            let answer = send(
                client
                    .get(api.url(&format!("{ROUTE}/{report}")))
                    .bearer_auth(&alice),
            )
            .await;
            read.push((kind, ready, answer));
        }
        read
    })
    .await
    .unwrap_or_else(|_| panic!("20 ready events and reads within {FLOW_BOUND:?}"));

    let mut arrived = BTreeMap::new();
    for (kind, ready, answer) in read {
        let report = read_back(&ready, "subject");
        let Some((travel, meals)) = report.as_str().and_then(|id| submitted.get(id)) else {
            panic!("a ready event of a submitted report: {ready}");
        };
        let completed_at = answer
            .1
            .as_ref()
            .map_or(Value::Null, |body| body["completed_at"].clone());
        assert_eq!(
            (kind.as_str(), &ready, answer),
            (
                "event",
                &json!({
                    "kind": "event",
                    "payload": {
                        "id": read_back(&ready, "id"),
                        "type": READY,
                        "subject_tenant": TENANT_A,
                        "source": WORKER_SOURCE,
                        "subject": report,
                        "subject_type": REPORT_SUBJECT_TYPE,
                        "subject_owner": ALICE,
                        "occurred_at": read_back(&ready, "occurred_at"),
                        "trace_parent": null,
                        "data": { "report_id": report },
                        "partition": read_back(&ready, "partition"),
                        "sequence": read_back(&ready, "sequence"),
                        "sequence_time": read_back(&ready, "sequence_time"),
                    },
                }),
                (
                    StatusCode::OK,
                    Some(json!({
                        "report_id": report,
                        "travel_cents": travel,
                        "meals_cents": meals,
                        "total_cents": travel + meals,
                        "completed_at": completed_at,
                    }))
                )
            )
        );
        *arrived
            .entry(report.as_str().unwrap_or_default().to_owned())
            .or_insert(0) += 1;
    }
    let once: BTreeMap<_, _> = submitted.keys().map(|report| (report.clone(), 1)).collect();
    assert_eq!(arrived, once);

    for output in [
        api.output(),
        worker.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// Bob, in Alice's tenant, reads the tenant's count: 0. Alice submits three
/// reports, one at a time; after each completed event on Bob's own stream of
/// his tenant's activity, published only once the worker committed the
/// report, Bob's count is one more: 1, 2, 3. Cara, in tenant B, reads 0
/// throughout.
#[tokio::test(flavor = "multi_thread")]
async fn the_tenants_count_grows_by_one_per_completed_report() {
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
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let bob = idp.token(TestClaims::of(Persona::Bob));
    let cara = idp.token(TestClaims::of(Persona::Cara));
    let client = reqwest::Client::builder()
        .timeout(REQUEST_BOUND)
        .build()
        .unwrap_or_else(|error| panic!("build the HTTP client: {error}"));
    let send = |request: reqwest::RequestBuilder| async move {
        let response = request
            .send()
            .await
            .unwrap_or_else(|error| panic!("send to the api: {error}"));
        let answer: Answer = (response.status(), json_body(response).await);
        answer
    };
    let read_back = |frame: &Value, member: &str| frame["payload"][member].clone();

    // Migrated once, so the two roles never migrate the file at the same time.
    let migrated = Service::migrate(&binaries, Role::Worker, PLATFORM_SECRET, &shared).await;
    assert_eq!(
        migrated.status.code(),
        Some(0),
        "{}",
        migrated.output.text()
    );
    let worker = Service::start_with(&topology, Role::Worker, &shared).await;
    let api = Service::start_with(&topology, Role::Api, &shared).await;
    let count_of = |token: &str| send(client.get(api.url(ACTIVITY_ROUTE)).bearer_auth(token));
    // Open before the first submission, so each count read follows its frame.
    let mut activity = BrokerCalls::new(&broker)
        .read_from_earliest(&bob, COMPLETED, "entire_tenant")
        .await;

    let none = (StatusCode::OK, Some(json!({ "completed_reports": 0 })));
    assert_eq!(count_of(&bob).await, none, "Bob before any report");
    assert_eq!(count_of(&cara).await, none, "Cara before any report");

    for completed in 1..=COUNTED {
        let answer = send(
            client
                .post(api.url(ROUTE))
                .bearer_auth(&alice)
                .json(&json!({ "travel_cents": 1000 + completed, "meals_cents": 100 })),
        )
        .await;
        let report_id = answer
            .1
            .as_ref()
            .map_or(Value::Null, |body| body["report_id"].clone());
        assert_eq!(
            answer,
            (
                StatusCode::ACCEPTED,
                Some(json!({ "report_id": report_id }))
            )
        );

        let (kind, frame) = activity.next_after_heartbeats(REQUEST_BOUND).await;
        assert_eq!(
            (kind.as_str(), &frame),
            (
                "event",
                &json!({
                    "kind": "event",
                    "payload": {
                        "id": read_back(&frame, "id"),
                        "type": COMPLETED,
                        "subject_tenant": TENANT_A,
                        "source": WORKER_SOURCE,
                        "subject": TENANT_A,
                        "subject_type": ACTIVITY_SUBJECT_TYPE,
                        "occurred_at": read_back(&frame, "occurred_at"),
                        "trace_parent": null,
                        "data": {},
                        "partition": ACTIVITY_PARTITION,
                        // Read back, not a literal: a request is partitioned
                        // by its random event id, so it can land on this
                        // partition first and shift the sequence.
                        "sequence": read_back(&frame, "sequence"),
                        "sequence_time": read_back(&frame, "sequence_time"),
                    },
                }),
            ),
            "completed event {completed}"
        );
        assert_eq!(
            count_of(&bob).await,
            (
                StatusCode::OK,
                Some(json!({ "completed_reports": completed }))
            ),
            "Bob after completed event {completed}"
        );
        assert_eq!(
            count_of(&cara).await,
            none,
            "Cara after completed event {completed}"
        );
    }

    for output in [
        api.output(),
        worker.output(),
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}
