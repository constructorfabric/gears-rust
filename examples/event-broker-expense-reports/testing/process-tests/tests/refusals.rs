//! Every publish the example's policy or the event contract forbids, refused
//! by the stock broker with its whole body, and the matching allowed publish
//! on the same partition stored. The refused events are published before
//! their canary, so a stored refused event would hold sequence 1 on the
//! partition and the canary would not.
//!
//! The broker runs out of process after both jobs, with the policy running:
//! it authenticates each token through the OIDC plugin it finds in
//! flight-control's registry, asks the policy process over REST for every
//! decision, and checks `data` against the contract the service's job
//! published.
//!
//! A test goes to the target of the process it asserts; past about 25 tests, split by subject.

#[expect(
    dead_code,
    reason = "the harness serves every process-tests target; this target starts every \
              process but the reports service's server, so the items only that needs are \
              unused here"
)]
#[expect(
    unused_imports,
    reason = "the harness serves every process-tests target; this target starts every \
              process but the reports service's server, so the items only that needs are \
              unused here"
)]
mod common;

use std::time::Duration;

use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use reqwest::StatusCode;
use serde_json::{Value, json};

use common::{
    Binaries, BrokerTopology, Contract, EventBases, FlightControl, PLATFORM_SECRET, Policy,
    RunningBroker, SseFrames, assert_never_logged, json_body, redact,
};

/// The bound on each request with its body, each SSE frame and each wait for
/// the event, so a broker that stops answering fails the test instead of
/// hanging it.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

const TOPIC: &str = "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1";
const REQUESTED: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~";
const READY: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~";
const REPORT_SUBJECT_TYPE: &str = "gts.fabrikam.finance.reports.report.v1~";

/// The example topic's partitions: the committed `event-broker.yaml` names no
/// count, so the broker gives it its built-in 8.
const PARTITIONS: u32 = 8;

const TENANT_A: &str = "a0000000-0000-4000-8000-000000000001";
const ALICE: &str = "11000000-0000-4000-8000-000000000001";
const BOB: &str = "11000000-0000-4000-8000-000000000002";
const CARA: &str = "11000000-0000-4000-8000-000000000003";

/// Sent on each refused publish, so the `trace_id` of its error body is this
/// trace's. Never on a publish that is stored.
const TRACE_PARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";

/// The calls a test makes to the running broker: each request with its body,
/// and each read of a stream, within [`REQUEST_BOUND`].
struct Calls<'a> {
    broker: &'a RunningBroker,
    client: reqwest::Client,
    /// A stream outlives any total timeout; each read waits at most the bound.
    stream_client: reqwest::Client,
}

impl<'a> Calls<'a> {
    fn new(broker: &'a RunningBroker) -> Self {
        Self {
            broker,
            client: reqwest::Client::builder()
                .timeout(REQUEST_BOUND)
                .build()
                .unwrap_or_else(|error| panic!("build the HTTP client: {error}")),
            stream_client: reqwest::Client::builder()
                .read_timeout(REQUEST_BOUND)
                .build()
                .unwrap_or_else(|error| panic!("build the stream client: {error}")),
        }
    }

    /// `POST /event-broker/v1/events` as `token`: its status and its body as
    /// redacted text (a stored publish answers 202 with an empty body).
    async fn publish(&self, token: &str, event: &Value) -> (StatusCode, String) {
        let response = self
            .client
            .post(self.broker.url("/event-broker/v1/events"))
            .bearer_auth(token)
            .json(event)
            .send()
            .await
            .unwrap_or_else(|error| panic!("publish: {error}"));
        let status = response.status();
        let body = response
            .text()
            .await
            .unwrap_or_else(|error| panic!("read the publish answer: {error}"));
        (status, redact(&body))
    }

    /// `POST /event-broker/v1/events` as `token` with [`TRACE_PARENT`]: its
    /// status and its JSON body ([`json_body`]). A publish stored by mistake
    /// answers 202 with no JSON body, so it fails the same assert as a wrong
    /// refusal.
    async fn publish_traced(&self, token: &str, event: &Value) -> (StatusCode, Option<Value>) {
        self.send(
            self.client
                .post(self.broker.url("/event-broker/v1/events"))
                .bearer_auth(token)
                .header("traceparent", TRACE_PARENT)
                .json(event),
        )
        .await
    }

    /// Joins a new anonymous group as `token` for `event_type` in tenant A
    /// with `ownership_filter`, seeks every partition to `earliest` and opens
    /// the event stream, past its topology frame.
    async fn read_from_earliest(
        &self,
        token: &str,
        event_type: &str,
        ownership_filter: &str,
    ) -> SseFrames {
        let group = self
            .send(
                self.client
                    .post(self.broker.url("/event-broker/v1/consumer-groups"))
                    .bearer_auth(token)
                    .json(&json!({ "client_agent": "process-tests" })),
            )
            .await;
        let (StatusCode::CREATED, Some(Value::String(group_id))) =
            (group.0, group.1.as_ref().map(|body| body["id"].clone()))
        else {
            panic!("create a group: {group:?}");
        };

        let join = self
            .send(
                self.client
                    .post(self.broker.url("/event-broker/v1/subscriptions"))
                    .bearer_auth(token)
                    .json(&json!({
                        "consumer_group": group_id,
                        "client_agent": "process-tests",
                        "interests": [{
                            "topic": TOPIC,
                            "subject_tenant": TENANT_A,
                            "ownership_filter": ownership_filter,
                            "types": [event_type],
                        }],
                    })),
            )
            .await;
        let (StatusCode::CREATED, Some(Value::String(subscription_id))) =
            (join.0, join.1.as_ref().map(|body| body["id"].clone()))
        else {
            panic!("join the group: {join:?}");
        };

        let earliest: Vec<_> = (0..PARTITIONS)
            .map(|partition| json!({ "partition": partition, "value": "earliest" }))
            .collect();
        let seek = self
            .send(
                self.client
                    .post(self.broker.url(&format!(
                        "/event-broker/v1/subscriptions/{subscription_id}:seek"
                    )))
                    .bearer_auth(token)
                    .json(&json!({ "topology_version": 1, "positions": { TOPIC: earliest } })),
            )
            .await;
        assert_eq!(seek.0, StatusCode::OK, "seek: {seek:?}");

        let mut frames = SseFrames::open(
            self.stream_client
                .get(self.broker.url(&format!(
                    "/event-broker/v1/events:sse?subscription={subscription_id}"
                )))
                .bearer_auth(token),
            REQUEST_BOUND,
        )
        .await;
        assert_eq!(frames.status(), StatusCode::OK);
        let (kind, _) = frames.next(REQUEST_BOUND).await;
        assert_eq!(kind, "topology");
        frames
    }

    /// Sends `request` and reads its status and JSON body ([`json_body`]).
    async fn send(&self, request: reqwest::RequestBuilder) -> (StatusCode, Option<Value>) {
        let response = request
            .send()
            .await
            .unwrap_or_else(|error| panic!("send to the broker: {error}"));
        (response.status(), json_body(response).await)
    }
}

/// An event body of tenant A about the report `report`, owned by `owner`.
fn event(id: &str, event_type: &str, report: &str, owner: &str, data: &Value) -> Value {
    json!({
        "id": id,
        "type": event_type,
        "subject_tenant": TENANT_A,
        "source": "process-tests",
        "subject": report,
        "subject_type": REPORT_SUBJECT_TYPE,
        "subject_owner": owner,
        "occurred_at": "2026-11-20T10:00:00Z",
        "data": data,
    })
}

/// Cara of tenant B publishes a request into tenant A: the tenant gate denies
/// her, and so does the barrier right. Alice's request on the same partition
/// is stored, and tenant A's worker reads it first, as the partition's
/// sequence 1.
#[tokio::test(flavor = "multi_thread")]
async fn a_publish_into_another_tenant_is_refused_and_its_canary_is_stored() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let topology = BrokerTopology::new(&binaries, &idp, &contract, &policy);
    let broker = RunningBroker::start(&topology).await;
    let calls = Calls::new(&broker);
    let cara = idp.token(TestClaims::of(Persona::Cara));
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker = idp.token(TestClaims::of(Persona::WorkerA));
    let refused_id = "e8100000-0000-4000-8000-000000000001";
    let canary_id = "e8100000-0000-4000-8000-000000000007";
    let canary_report = "f8100000-0000-4000-8000-000000000007";
    let data = json!({ "travel_cents": 12000, "meals_cents": 3500 });

    let refused = calls
        .publish_traced(
            &cara,
            &event(
                refused_id,
                REQUESTED,
                "f8100000-0000-4000-8000-000000000001",
                CARA,
                &data,
            ),
        )
        .await;
    // The domain error is `Forbidden` with `TenantIdNotAuthorized`.
    assert_eq!(
        refused,
        (
            StatusCode::FORBIDDEN,
            Some(json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
                "title": "Permission Denied",
                "status": 403,
                "detail": "You do not have permission to perform this operation",
                "instance": "/event-broker/v1/events",
                "trace_id": TRACE_ID,
                "context": {
                    "reason": "access denied by policy",
                    "resource_type": "gts.cf.core.events.request.v1~",
                },
            }))
        )
    );

    let canary = calls
        .publish(
            &alice,
            &event(canary_id, REQUESTED, canary_report, ALICE, &data),
        )
        .await;
    assert_eq!(canary, (StatusCode::ACCEPTED, String::new()));

    let mut frames = calls
        .read_from_earliest(&worker, REQUESTED, "entire_tenant")
        .await;
    let (kind, stored) = frames.next_after_heartbeats(REQUEST_BOUND).await;
    // `sequence_time` is the broker's clock; it is read back, not predicted.
    let sequence_time = stored["payload"]["sequence_time"].clone();
    assert_eq!(
        (kind.as_str(), stored),
        (
            "event",
            json!({
                "kind": "event",
                "payload": {
                    "id": canary_id,
                    "type": REQUESTED,
                    "subject_tenant": TENANT_A,
                    "source": "process-tests",
                    "subject": canary_report,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "trace_parent": null,
                    "data": { "travel_cents": 12000, "meals_cents": 3500 },
                    // The type's partition key is `/id`: both ids hash to
                    // partition 7 of 8.
                    "partition": 7,
                    "sequence": 1,
                    "sequence_time": sequence_time,
                },
            }),
        )
    );
    for output in [
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// Alice may publish only a request she owns: a request owned by Bob, and a
/// ready event (a worker's type), are refused. Her own request and the
/// worker's ready event for her, on the same partitions, are stored; the
/// worker reads the request and Alice, asking for only her own events, reads
/// the ready event, each as the partition's sequence 1.
#[tokio::test(flavor = "multi_thread")]
async fn a_publish_for_another_owner_or_of_a_worker_type_is_refused() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let topology = BrokerTopology::new(&binaries, &idp, &contract, &policy);
    let broker = RunningBroker::start(&topology).await;
    let calls = Calls::new(&broker);
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker = idp.token(TestClaims::of(Persona::WorkerA));
    let refused_request_id = "e8200000-0000-4000-8000-000000000001";
    let canary_request_id = "e8200000-0000-4000-8000-00000000000e";
    let canary_request_report = "f8200000-0000-4000-8000-00000000000e";
    let refused_ready_id = "e8200000-0000-4000-8000-0000000000f1";
    let canary_ready_id = "e8200000-0000-4000-8000-0000000000f2";
    let canary_ready_report = "f8200000-0000-4000-8000-0000000000f2";
    let request_data = json!({ "travel_cents": 12000, "meals_cents": 3500 });
    // The domain error of both refusals is `Forbidden` with
    // `NotAuthorizedToProduce`.
    let refusal = json!({
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
        "title": "Permission Denied",
        "status": 403,
        "detail": "You do not have permission to perform this operation",
        "instance": "/event-broker/v1/events",
        "trace_id": TRACE_ID,
        "context": {
            "reason": "access denied by policy",
            "resource_type": "gts.cf.core.events.request.v1~",
        },
    });

    let for_bob = calls
        .publish_traced(
            &alice,
            &event(
                refused_request_id,
                REQUESTED,
                "f8200000-0000-4000-8000-000000000001",
                BOB,
                &request_data,
            ),
        )
        .await;
    assert_eq!(for_bob, (StatusCode::FORBIDDEN, Some(refusal.clone())));

    // Owned by Alice herself: were it stored, she would read it.
    let ready = calls
        .publish_traced(
            &alice,
            &event(
                refused_ready_id,
                READY,
                "f8200000-0000-4000-8000-0000000000f1",
                ALICE,
                &json!({ "report_id": "f8200000-0000-4000-8000-0000000000f1" }),
            ),
        )
        .await;
    assert_eq!(ready, (StatusCode::FORBIDDEN, Some(refusal)));

    let canary_request = calls
        .publish(
            &alice,
            &event(
                canary_request_id,
                REQUESTED,
                canary_request_report,
                ALICE,
                &request_data,
            ),
        )
        .await;
    assert_eq!(canary_request, (StatusCode::ACCEPTED, String::new()));
    let canary_ready = calls
        .publish(
            &worker,
            &event(
                canary_ready_id,
                READY,
                canary_ready_report,
                ALICE,
                &json!({ "report_id": canary_ready_report }),
            ),
        )
        .await;
    assert_eq!(canary_ready, (StatusCode::ACCEPTED, String::new()));

    let mut requests = calls
        .read_from_earliest(&worker, REQUESTED, "entire_tenant")
        .await;
    let (kind, stored) = requests.next_after_heartbeats(REQUEST_BOUND).await;
    let sequence_time = stored["payload"]["sequence_time"].clone();
    assert_eq!(
        (kind.as_str(), stored),
        (
            "event",
            json!({
                "kind": "event",
                "payload": {
                    "id": canary_request_id,
                    "type": REQUESTED,
                    "subject_tenant": TENANT_A,
                    "source": "process-tests",
                    "subject": canary_request_report,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "trace_parent": null,
                    "data": { "travel_cents": 12000, "meals_cents": 3500 },
                    // Partition key `/id`: both request ids hash to
                    // partition 6 of 8.
                    "partition": 6,
                    "sequence": 1,
                    "sequence_time": sequence_time,
                },
            }),
        )
    );

    let mut readies = calls.read_from_earliest(&alice, READY, "only_mine").await;
    let (kind, stored) = readies.next_after_heartbeats(REQUEST_BOUND).await;
    let sequence_time = stored["payload"]["sequence_time"].clone();
    assert_eq!(
        (kind.as_str(), stored),
        (
            "event",
            json!({
                "kind": "event",
                "payload": {
                    "id": canary_ready_id,
                    "type": READY,
                    "subject_tenant": TENANT_A,
                    "source": "process-tests",
                    "subject": canary_ready_report,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "trace_parent": null,
                    "data": { "report_id": canary_ready_report },
                    // The ready type keeps the default partition key, the
                    // event's tenant: tenant A hashes to partition 5 of 8.
                    "partition": 5,
                    "sequence": 1,
                    "sequence_time": sequence_time,
                },
            }),
        )
    );
    for output in [
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}

/// An amount above the contract's 1,000,000 cents is refused by the broker
/// with a 422 before it is stored; a valid request on the same partition is
/// stored, and tenant A's worker reads it first, as the partition's sequence 1.
#[tokio::test(flavor = "multi_thread")]
async fn an_out_of_range_amount_is_refused_before_any_worker_sees_it() {
    let binaries = Binaries::from_env();
    let idp = TestIdp::spawn("expense-reports").await;
    let flight_control = FlightControl::start(&binaries, &idp, PLATFORM_SECRET).await;
    let bases = EventBases::publish(&binaries, &idp, &flight_control, PLATFORM_SECRET).await;
    let policy = Policy::start(&binaries, &flight_control, PLATFORM_SECRET).await;
    let contract = Contract::publish(&binaries, &idp, &bases, PLATFORM_SECRET).await;
    let topology = BrokerTopology::new(&binaries, &idp, &contract, &policy);
    let broker = RunningBroker::start(&topology).await;
    let calls = Calls::new(&broker);
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker = idp.token(TestClaims::of(Persona::WorkerA));
    let refused_id = "e8300000-0000-4000-8000-000000000001";
    let canary_id = "e8300000-0000-4000-8000-000000000002";
    let canary_report = "f8300000-0000-4000-8000-000000000002";

    let refused = calls
        .publish_traced(
            &alice,
            &event(
                refused_id,
                REQUESTED,
                "f8300000-0000-4000-8000-000000000001",
                ALICE,
                &json!({ "travel_cents": 1_000_001, "meals_cents": 3500 }),
            ),
        )
        .await;
    // The domain error is `SchemaViolation`.
    assert_eq!(
        refused,
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some(json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
                "title": "Invalid Argument",
                "status": 422,
                "detail": "Request validation failed",
                "instance": "/event-broker/v1/events",
                "trace_id": TRACE_ID,
                "context": {
                    "field_violations": [{
                        "field": "(payload)",
                        "description": "event data does not satisfy the event type's data schema",
                        "reason": "schema_validation",
                    }],
                    "resource_type": "gts.cf.core.events.topic.v1~",
                    "resource_name": TOPIC,
                },
            }))
        )
    );

    let canary = calls
        .publish(
            &alice,
            &event(
                canary_id,
                REQUESTED,
                canary_report,
                ALICE,
                &json!({ "travel_cents": 12000, "meals_cents": 3500 }),
            ),
        )
        .await;
    assert_eq!(canary, (StatusCode::ACCEPTED, String::new()));

    let mut frames = calls
        .read_from_earliest(&worker, REQUESTED, "entire_tenant")
        .await;
    let (kind, stored) = frames.next_after_heartbeats(REQUEST_BOUND).await;
    let sequence_time = stored["payload"]["sequence_time"].clone();
    assert_eq!(
        (kind.as_str(), stored),
        (
            "event",
            json!({
                "kind": "event",
                "payload": {
                    "id": canary_id,
                    "type": REQUESTED,
                    "subject_tenant": TENANT_A,
                    "source": "process-tests",
                    "subject": canary_report,
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "trace_parent": null,
                    "data": { "travel_cents": 12000, "meals_cents": 3500 },
                    // Partition key `/id`: both ids hash to partition 1 of 8.
                    "partition": 1,
                    "sequence": 1,
                    "sequence_time": sequence_time,
                },
            }),
        )
    );
    for output in [
        broker.output(),
        contract.output(),
        policy.output(),
        bases.output(),
        flight_control.output(),
    ] {
        assert_never_logged(PLATFORM_SECRET, &output.lines_for_leak_check());
    }
}
