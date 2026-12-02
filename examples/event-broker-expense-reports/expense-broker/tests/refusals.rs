//! Every publish the example's policy or the event contract forbids, refused
//! by the `expense-broker` binary (`tests/common`) with its whole body, and the
//! matching allowed publish on the same partition stored. The refused events
//! are published before their canary, so a stored refused event would hold
//! sequence 1 on the partition and the canary would not.

#![expect(
    clippy::expect_used,
    reason = "a test helper: a failed setup step fails the test with its message"
)]

#[expect(
    unused_imports,
    dead_code,
    reason = "each test binary uses a subset of the shared harness"
)]
mod common;

use std::time::Duration;

use common::{Broker, Reply, SseFrames};
use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use serde_json::{Value, json};
use uuid::{Uuid, uuid};

/// The bound on each request with its body, each SSE frame and each wait for
/// the event, so a broker that stops answering fails the test instead of
/// hanging it.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

const TOPIC: &str = "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1";
const REQUESTED: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~";
const READY: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~";
const REPORT_SUBJECT_TYPE: &str = "gts.fabrikam.finance.reports.report.v1~";

/// The example topic's partitions, as `broker.yaml` sets them.
const PARTITIONS: u32 = 8;

const TENANT_A: Uuid = uuid!("a0000000-0000-4000-8000-000000000001");
const ALICE: Uuid = uuid!("11000000-0000-4000-8000-000000000001");
const BOB: Uuid = uuid!("11000000-0000-4000-8000-000000000002");
const CARA: Uuid = uuid!("11000000-0000-4000-8000-000000000003");

/// A running broker, its identity provider and a client that reaches it.
struct Session {
    broker: Broker,
    client: reqwest::Client,
    stream_client: reqwest::Client,
    idp: TestIdp,
}

impl Session {
    async fn start() -> Self {
        let idp = TestIdp::spawn("expense-reports").await;
        let broker = Broker::start(&idp).await;
        Self {
            broker,
            client: reqwest::Client::builder()
                .timeout(REQUEST_BOUND)
                .build()
                .expect("build the HTTP client"),
            // A stream outlives any total timeout; each read waits at most
            // the bound.
            stream_client: reqwest::Client::builder()
                .read_timeout(REQUEST_BOUND)
                .build()
                .expect("build the stream client"),
            idp,
        }
    }

    fn token(&self, persona: Persona) -> String {
        self.idp.token(TestClaims::of(persona))
    }

    /// `POST /event-broker/v1/events` as `token`.
    async fn publish(&self, token: &str, event: &Value) -> Reply {
        Reply::send(
            self.client
                .post(self.broker.url("/event-broker/v1/events"))
                .bearer_auth(token)
                .json(event),
            REQUEST_BOUND,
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
        let group = Reply::send(
            self.client
                .post(self.broker.url("/event-broker/v1/consumer-groups"))
                .bearer_auth(token)
                .json(&json!({ "client_agent": "expense-broker-test" })),
            REQUEST_BOUND,
        )
        .await;
        assert_eq!(group.status, 201, "{}", group.body);
        let group_id = group.json()["id"]
            .as_str()
            .expect("the group names its id")
            .to_owned();

        let join = Reply::send(
            self.client
                .post(self.broker.url("/event-broker/v1/subscriptions"))
                .bearer_auth(token)
                .json(&json!({
                    "consumer_group": group_id,
                    "client_agent": "expense-broker-test",
                    "interests": [{
                        "topic": TOPIC,
                        "subject_tenant": TENANT_A,
                        "ownership_filter": ownership_filter,
                        "types": [event_type],
                    }],
                })),
            REQUEST_BOUND,
        )
        .await;
        assert_eq!(join.status, 201, "{}", join.body);
        let subscription_id = join.json()["id"]
            .as_str()
            .expect("the subscription names its id")
            .to_owned();

        let earliest: Vec<_> = (0..PARTITIONS)
            .map(|partition| json!({ "partition": partition, "value": "earliest" }))
            .collect();
        let seek = Reply::send(
            self.client
                .post(self.broker.url(&format!(
                    "/event-broker/v1/subscriptions/{subscription_id}:seek"
                )))
                .bearer_auth(token)
                .json(&json!({ "topology_version": 1, "positions": { TOPIC: earliest } })),
            REQUEST_BOUND,
        )
        .await;
        assert_eq!(seek.status, 200, "{}", seek.body);

        let mut frames = SseFrames::open(
            self.stream_client
                .get(self.broker.url(&format!(
                    "/event-broker/v1/events:sse?subscription={subscription_id}"
                )))
                .bearer_auth(token),
            REQUEST_BOUND,
        )
        .await;
        assert_eq!(frames.status(), 200);
        let (kind, _) = frames.next(REQUEST_BOUND).await;
        assert_eq!(kind, "topology");
        frames
    }
}

/// An event body of tenant A about the report `report`, owned by `owner`.
fn event(id: Uuid, event_type: &str, report: Uuid, owner: Uuid, data: &Value) -> Value {
    json!({
        "id": id,
        "type": event_type,
        "subject_tenant": TENANT_A,
        "source": "expense-broker-test",
        "subject": report.to_string(),
        "subject_type": REPORT_SUBJECT_TYPE,
        "subject_owner": owner,
        "occurred_at": "2026-11-20T10:00:00Z",
        "data": data,
    })
}

/// A reply's body for a comparison that must fail on an unexpected body.
trait ReplyBody {
    /// The body as JSON, or as a JSON string when it is not JSON (a publish
    /// stored by mistake answers 202 with an empty body).
    fn json_or_text(&self) -> Value;
}

impl ReplyBody for Reply {
    fn json_or_text(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|_| Value::String(self.body.clone()))
    }
}

/// Cara of tenant B publishes a request into tenant A: the tenant gate denies
/// her, and so does the barrier right. Alice's request on the same partition
/// is stored, and tenant A's worker reads it first, as the partition's
/// sequence 1.
#[tokio::test]
async fn a_publish_into_another_tenant_is_refused_and_its_canary_is_stored() {
    let session = Session::start().await;
    let cara = session.token(Persona::Cara);
    let alice = session.token(Persona::Alice);
    let worker = session.token(Persona::WorkerA);
    let refused_id = uuid!("e8100000-0000-4000-8000-000000000001");
    let canary_id = uuid!("e8100000-0000-4000-8000-000000000007");
    let canary_report = uuid!("f8100000-0000-4000-8000-000000000007");
    let data = json!({ "travel_cents": 12000, "meals_cents": 3500 });

    let refused = session
        .publish(
            &cara,
            &event(
                refused_id,
                REQUESTED,
                uuid!("f8100000-0000-4000-8000-000000000001"),
                CARA,
                &data,
            ),
        )
        .await;
    assert_eq!(
        (refused.status, refused.json_or_text()),
        (
            403,
            json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
                "title": "Permission Denied",
                "status": 403,
                "detail": "You do not have permission to perform this operation",
                "instance": "/event-broker/v1/events",
                "context": {
                    "reason": "access denied by policy",
                    "resource_type": "gts.cf.core.events.request.v1~",
                },
            })
        )
    );

    let canary = session
        .publish(
            &alice,
            &event(canary_id, REQUESTED, canary_report, ALICE, &data),
        )
        .await;
    assert_eq!((canary.status, canary.body.as_str()), (202, ""));

    let mut frames = session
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
                    "source": "expense-broker-test",
                    "subject": canary_report.to_string(),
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
}

/// Alice may publish only a request she owns: a request owned by Bob, and a
/// ready event (a worker's type), are refused. Her own request and the
/// worker's ready event for her, on the same partitions, are stored; the
/// worker reads the request and Alice, asking for only her own events, reads
/// the ready event, each as the partition's sequence 1.
#[tokio::test]
async fn a_publish_for_another_owner_or_of_a_worker_type_is_refused() {
    let session = Session::start().await;
    let alice = session.token(Persona::Alice);
    let worker = session.token(Persona::WorkerA);
    let refused_request_id = uuid!("e8200000-0000-4000-8000-000000000001");
    let canary_request_id = uuid!("e8200000-0000-4000-8000-00000000000e");
    let canary_request_report = uuid!("f8200000-0000-4000-8000-00000000000e");
    let refused_ready_id = uuid!("e8200000-0000-4000-8000-0000000000f1");
    let canary_ready_id = uuid!("e8200000-0000-4000-8000-0000000000f2");
    let canary_ready_report = uuid!("f8200000-0000-4000-8000-0000000000f2");
    let request_data = json!({ "travel_cents": 12000, "meals_cents": 3500 });

    let for_bob = session
        .publish(
            &alice,
            &event(
                refused_request_id,
                REQUESTED,
                uuid!("f8200000-0000-4000-8000-000000000001"),
                BOB,
                &request_data,
            ),
        )
        .await;
    assert_eq!(
        (for_bob.status, for_bob.json_or_text()),
        (
            403,
            json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
                "title": "Permission Denied",
                "status": 403,
                "detail": "You do not have permission to perform this operation",
                "instance": "/event-broker/v1/events",
                "context": {
                    "reason": "access denied by policy",
                    "resource_type": "gts.cf.core.events.request.v1~",
                },
            })
        )
    );

    // Owned by Alice herself: were it stored, she would read it.
    let ready = session
        .publish(
            &alice,
            &event(
                refused_ready_id,
                READY,
                uuid!("f8200000-0000-4000-8000-0000000000f1"),
                ALICE,
                &json!({ "report_id": "f8200000-0000-4000-8000-0000000000f1" }),
            ),
        )
        .await;
    assert_eq!(
        (ready.status, ready.json_or_text()),
        (
            403,
            json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
                "title": "Permission Denied",
                "status": 403,
                "detail": "You do not have permission to perform this operation",
                "instance": "/event-broker/v1/events",
                "context": {
                    "reason": "access denied by policy",
                    "resource_type": "gts.cf.core.events.request.v1~",
                },
            })
        )
    );

    let canary_request = session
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
    assert_eq!(
        (canary_request.status, canary_request.body.as_str()),
        (202, "")
    );
    let canary_ready = session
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
    assert_eq!((canary_ready.status, canary_ready.body.as_str()), (202, ""));

    let mut requests = session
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
                    "source": "expense-broker-test",
                    "subject": canary_request_report.to_string(),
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

    let mut readies = session.read_from_earliest(&alice, READY, "only_mine").await;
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
                    "source": "expense-broker-test",
                    "subject": canary_ready_report.to_string(),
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
}

/// An amount above the contract's 1,000,000 cents is refused by the broker
/// with a 422 before it is stored; a valid request on the same partition is
/// stored, and tenant A's worker reads it first, as the partition's sequence 1.
#[tokio::test]
async fn an_out_of_range_amount_is_refused_before_any_worker_sees_it() {
    let session = Session::start().await;
    let alice = session.token(Persona::Alice);
    let worker = session.token(Persona::WorkerA);
    let refused_id = uuid!("e8300000-0000-4000-8000-000000000001");
    let canary_id = uuid!("e8300000-0000-4000-8000-000000000002");
    let canary_report = uuid!("f8300000-0000-4000-8000-000000000002");

    let refused = session
        .publish(
            &alice,
            &event(
                refused_id,
                REQUESTED,
                uuid!("f8300000-0000-4000-8000-000000000001"),
                ALICE,
                &json!({ "travel_cents": 1_000_001, "meals_cents": 3500 }),
            ),
        )
        .await;
    assert_eq!(
        (refused.status, refused.json_or_text()),
        (
            422,
            json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
                "title": "Invalid Argument",
                "status": 422,
                "detail": "Request validation failed",
                "instance": "/event-broker/v1/events",
                "context": {
                    "field_violations": [{
                        "field": "(payload)",
                        "description": "event data does not satisfy the event type's data schema",
                        "reason": "schema_validation",
                    }],
                    "resource_type": "gts.cf.core.events.topic.v1~",
                    "resource_name": TOPIC,
                },
            })
        )
    );

    let canary = session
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
    assert_eq!((canary.status, canary.body.as_str()), (202, ""));

    let mut frames = session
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
                    "source": "expense-broker-test",
                    "subject": canary_report.to_string(),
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
}
