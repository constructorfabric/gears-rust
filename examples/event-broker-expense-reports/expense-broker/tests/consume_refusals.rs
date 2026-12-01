//! Every consume call the example's policy or the broker forbids an employee,
//! a worker or a caller with a bent identity, refused by the `expense-broker`
//! binary (`tests/common`) with its whole body, and the matching allowed call
//! reading the events the refusal concerns. Ready events keep the default
//! partition key, the event's tenant, so tenant A's land on partition 5 of 8.
//! Requested events are keyed by their id; each test names the partition its
//! ids hash to.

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
/// an event, so a broker that stops answering fails the test instead of
/// hanging it.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

const TOPIC: &str = "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1";
const REQUESTED: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~";
const READY: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.ready.v1~";
const REPORT_SUBJECT_TYPE: &str = "gts.fabrikam.finance.reports.report.v1~";

/// What the broker puts before the uuid of an anonymous consumer group's id.
const GROUP_ID_PREFIX: &str = "gts.cf.core.events.consumer_group.v1~";

/// The example topic's partitions, as `broker.yaml` sets them.
const PARTITIONS: u32 = 8;

const TENANT_A: Uuid = uuid!("a0000000-0000-4000-8000-000000000001");
const TENANT_B: Uuid = uuid!("b0000000-0000-4000-8000-000000000002");
const ALICE: Uuid = uuid!("11000000-0000-4000-8000-000000000001");
const BOB: Uuid = uuid!("11000000-0000-4000-8000-000000000002");
const CARA: Uuid = uuid!("11000000-0000-4000-8000-000000000003");
const WORKER_A: Uuid = uuid!("22000000-0000-4000-8000-000000000001");
const WORKER_B: Uuid = uuid!("22000000-0000-4000-8000-000000000002");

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

    /// `POST /event-broker/v1/events` as `token`: the ready event `id` of
    /// tenant A about the report `report`, owned by `owner`.
    async fn publish_ready(&self, token: &str, id: Uuid, report: Uuid, owner: Uuid) -> Reply {
        Reply::send(
            self.client
                .post(self.broker.url("/event-broker/v1/events"))
                .bearer_auth(token)
                .json(&json!({
                    "id": id,
                    "type": READY,
                    "subject_tenant": TENANT_A,
                    "source": "expense-broker-test",
                    "subject": report.to_string(),
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": owner,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "data": { "report_id": report },
                })),
            REQUEST_BOUND,
        )
        .await
    }

    /// `POST /event-broker/v1/events` as `token`: the requested event `id` of
    /// `tenant` about the report `report`, owned by `owner`.
    async fn publish_requested(
        &self,
        token: &str,
        tenant: Uuid,
        id: Uuid,
        report: Uuid,
        owner: Uuid,
    ) -> Reply {
        Reply::send(
            self.client
                .post(self.broker.url("/event-broker/v1/events"))
                .bearer_auth(token)
                .json(&json!({
                    "id": id,
                    "type": REQUESTED,
                    "subject_tenant": tenant,
                    "source": "expense-broker-test",
                    "subject": report.to_string(),
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": owner,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "data": { "travel_cents": 12000, "meals_cents": 3500 },
                })),
            REQUEST_BOUND,
        )
        .await
    }

    /// `POST /event-broker/v1/consumer-groups` as `token`: a new anonymous
    /// group.
    async fn create_group(&self, token: &str) -> Reply {
        Reply::send(
            self.client
                .post(self.broker.url("/event-broker/v1/consumer-groups"))
                .bearer_auth(token)
                .json(&json!({ "client_agent": "expense-broker-test" })),
            REQUEST_BOUND,
        )
        .await
    }

    /// `POST /event-broker/v1/subscriptions` as `token`: a JOIN of `group_id`
    /// with the one `interest`.
    async fn join(&self, token: &str, group_id: &str, interest: &Value) -> Reply {
        Reply::send(
            self.client
                .post(self.broker.url("/event-broker/v1/subscriptions"))
                .bearer_auth(token)
                .json(&json!({
                    "consumer_group": group_id,
                    "client_agent": "expense-broker-test",
                    "interests": [interest],
                })),
            REQUEST_BOUND,
        )
        .await
    }

    /// Seeks every partition of `subscription_id` to `earliest` as `token`
    /// and opens its event stream, past the topology frame.
    async fn stream_from_earliest(&self, token: &str, subscription_id: &str) -> SseFrames {
        let seek = self.seek_to_earliest(token, subscription_id).await;
        assert_eq!(seek.status, 200, "{}", seek.body);
        self.open_stream(token, subscription_id).await
    }

    /// `POST /event-broker/v1/subscriptions/{id}:seek` as `token`: every
    /// partition of `subscription_id` to `earliest`.
    async fn seek_to_earliest(&self, token: &str, subscription_id: &str) -> Reply {
        let earliest: Vec<_> = (0..PARTITIONS)
            .map(|partition| json!({ "partition": partition, "value": "earliest" }))
            .collect();
        Reply::send(
            self.client
                .post(self.broker.url(&format!(
                    "/event-broker/v1/subscriptions/{subscription_id}:seek"
                )))
                .bearer_auth(token)
                .json(&json!({ "topology_version": 1, "positions": { TOPIC: earliest } })),
            REQUEST_BOUND,
        )
        .await
    }

    /// Opens the event stream of `subscription_id` as `token`, past the
    /// topology frame.
    async fn open_stream(&self, token: &str, subscription_id: &str) -> SseFrames {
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

    /// `GET /event-broker/v1/events:sse` of `subscription_id` as `token` on the
    /// bounded client, its whole body read: a refusal's body ends, and a stream
    /// opened by mistake fails the test at the bound.
    async fn refused_stream(&self, token: &str, subscription_id: &str) -> Reply {
        Reply::send(
            self.client
                .get(self.broker.url(&format!(
                    "/event-broker/v1/events:sse?subscription={subscription_id}"
                )))
                .bearer_auth(token),
            REQUEST_BOUND,
        )
        .await
    }
}

/// Bob may read only his own ready reports and his tenant's completions, so
/// his JOIN for ready and requested events is refused on the requested type.
/// Alice's ready report and then Bob's are published; Bob's JOIN of the same
/// group for ready events alone is accepted, and his first event is his own,
/// the partition's sequence 2: a delivered event of Alice's would come first.
#[tokio::test]
async fn an_employee_cannot_join_requests_and_reads_only_his_own_ready_reports() {
    let session = Session::start().await;
    let worker = session.token(Persona::WorkerA);
    let bob = session.token(Persona::Bob);
    let alice_ready_id = uuid!("e2610000-0000-4000-8000-0000000000a1");
    let alice_report = uuid!("f2610000-0000-4000-8000-0000000000a1");
    let bob_ready_id = uuid!("e2610000-0000-4000-8000-0000000000b1");
    let bob_report = uuid!("f2610000-0000-4000-8000-0000000000b1");

    let alice_ready = session
        .publish_ready(&worker, alice_ready_id, alice_report, ALICE)
        .await;
    assert_eq!((alice_ready.status, alice_ready.body.as_str()), (202, ""));
    let bob_ready = session
        .publish_ready(&worker, bob_ready_id, bob_report, BOB)
        .await;
    assert_eq!((bob_ready.status, bob_ready.body.as_str()), (202, ""));

    let group = session.create_group(&bob).await;
    let group_body = group.json();
    let group_id = group_body["id"].as_str().expect("the group names its id");
    assert!(group_id.starts_with(GROUP_ID_PREFIX), "{group_id}");
    // The group's `id` and `created_at` are the broker's, read back.
    assert_eq!(
        (group.status, &group_body),
        (
            201,
            &json!({
                "id": group_id,
                "kind": "anonymous",
                "tenant": TENANT_A,
                "owner_principal": BOB,
                "description": null,
                "created_at": group_body["created_at"],
            })
        )
    );

    let refused = session
        .join(
            &bob,
            group_id,
            &json!({
                "topic": TOPIC,
                "subject_tenant": TENANT_A,
                "ownership_filter": "entire_tenant",
                "types": [READY, REQUESTED],
            }),
        )
        .await;
    assert_eq!(
        (refused.status, refused.json()),
        (
            403,
            json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
                "title": "Permission Denied",
                "status": 403,
                "detail": "You do not have permission to perform this operation",
                "instance": "/event-broker/v1/subscriptions",
                "context": {
                    "reason": format!(
                        "calling principal lacks consume on event type '{REQUESTED}'"
                    ),
                    "resource_type": "gts.cf.core.events.event_type.v1~",
                },
            })
        )
    );

    let joined = session
        .join(
            &bob,
            group_id,
            &json!({
                "topic": TOPIC,
                "subject_tenant": TENANT_A,
                "ownership_filter": "entire_tenant",
                "types": [READY],
            }),
        )
        .await;
    let join_body = joined.json();
    // The subscription's `id` and `created_at` are the broker's, read back.
    // Every partition is assigned to it: the refused JOIN left no member.
    assert_eq!(
        (joined.status, &join_body),
        (
            201,
            &json!({
                "id": join_body["id"],
                "consumer_group": group_id,
                "client_agent": "expense-broker-test",
                "interests": [{
                    "topic": TOPIC,
                    "subject_tenant": TENANT_A,
                    "ownership_filter": "entire_tenant",
                    "barrier_mode": "respect",
                    "types": [READY],
                    "filter": null,
                    "unmatched_types": [],
                }],
                "assigned": [
                    { "topic": TOPIC, "partition": 0 },
                    { "topic": TOPIC, "partition": 1 },
                    { "topic": TOPIC, "partition": 2 },
                    { "topic": TOPIC, "partition": 3 },
                    { "topic": TOPIC, "partition": 4 },
                    { "topic": TOPIC, "partition": 5 },
                    { "topic": TOPIC, "partition": 6 },
                    { "topic": TOPIC, "partition": 7 },
                ],
                "topology_version": 1,
                "created_at": join_body["created_at"],
            })
        )
    );
    let subscription_id = join_body["id"]
        .as_str()
        .expect("the subscription names its id");

    let mut frames = session.stream_from_earliest(&bob, subscription_id).await;
    let (kind, delivered) = frames.next_after_heartbeats(REQUEST_BOUND).await;
    // `sequence_time` is the broker's clock; it is read back, not predicted.
    let sequence_time = delivered["payload"]["sequence_time"].clone();
    assert_eq!(
        (kind.as_str(), delivered),
        (
            "event",
            json!({
                "kind": "event",
                "payload": {
                    "id": bob_ready_id,
                    "type": READY,
                    "subject_tenant": TENANT_A,
                    "source": "expense-broker-test",
                    "subject": bob_report.to_string(),
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": BOB,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "trace_parent": null,
                    "data": { "report_id": bob_report },
                    "partition": 5,
                    "sequence": 2,
                    "sequence_time": sequence_time,
                },
            }),
        )
    );
}

/// Cara of tenant B may not read tenant A: her JOIN of her own group for
/// tenant A's ready events is refused on the tenant. Alice's JOIN of a group
/// of her own with the same interest is accepted, and she reads her ready
/// report, the partition's sequence 1.
#[tokio::test]
async fn an_employee_cannot_join_another_tenants_reports() {
    let session = Session::start().await;
    let worker = session.token(Persona::WorkerA);
    let cara = session.token(Persona::Cara);
    let alice = session.token(Persona::Alice);
    let ready_id = uuid!("e2620000-0000-4000-8000-0000000000a1");
    let report = uuid!("f2620000-0000-4000-8000-0000000000a1");
    let interest = json!({
        "topic": TOPIC,
        "subject_tenant": TENANT_A,
        "ownership_filter": "entire_tenant",
        "types": [READY],
    });

    let ready = session
        .publish_ready(&worker, ready_id, report, ALICE)
        .await;
    assert_eq!((ready.status, ready.body.as_str()), (202, ""));

    let cara_group = session.create_group(&cara).await;
    let cara_group_body = cara_group.json();
    let cara_group_id = cara_group_body["id"]
        .as_str()
        .expect("the group names its id");
    assert!(
        cara_group_id.starts_with(GROUP_ID_PREFIX),
        "{cara_group_id}"
    );
    // The group's `id` and `created_at` are the broker's, read back.
    assert_eq!(
        (cara_group.status, &cara_group_body),
        (
            201,
            &json!({
                "id": cara_group_id,
                "kind": "anonymous",
                "tenant": TENANT_B,
                "owner_principal": CARA,
                "description": null,
                "created_at": cara_group_body["created_at"],
            })
        )
    );

    let refused = session.join(&cara, cara_group_id, &interest).await;
    assert_eq!(
        (refused.status, refused.json()),
        (
            403,
            json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
                "title": "Permission Denied",
                "status": 403,
                "detail": "You do not have permission to perform this operation",
                "instance": "/event-broker/v1/subscriptions",
                "context": {
                    "reason": "access denied by policy",
                    "resource_type": "gts.cf.core.events.request.v1~",
                },
            })
        )
    );

    let alice_group = session.create_group(&alice).await;
    let alice_group_body = alice_group.json();
    let alice_group_id = alice_group_body["id"]
        .as_str()
        .expect("the group names its id");
    assert!(
        alice_group_id.starts_with(GROUP_ID_PREFIX),
        "{alice_group_id}"
    );
    assert_eq!(
        (alice_group.status, &alice_group_body),
        (
            201,
            &json!({
                "id": alice_group_id,
                "kind": "anonymous",
                "tenant": TENANT_A,
                "owner_principal": ALICE,
                "description": null,
                "created_at": alice_group_body["created_at"],
            })
        )
    );

    let joined = session.join(&alice, alice_group_id, &interest).await;
    let join_body = joined.json();
    // The subscription's `id` and `created_at` are the broker's, read back.
    assert_eq!(
        (joined.status, &join_body),
        (
            201,
            &json!({
                "id": join_body["id"],
                "consumer_group": alice_group_id,
                "client_agent": "expense-broker-test",
                "interests": [{
                    "topic": TOPIC,
                    "subject_tenant": TENANT_A,
                    "ownership_filter": "entire_tenant",
                    "barrier_mode": "respect",
                    "types": [READY],
                    "filter": null,
                    "unmatched_types": [],
                }],
                "assigned": [
                    { "topic": TOPIC, "partition": 0 },
                    { "topic": TOPIC, "partition": 1 },
                    { "topic": TOPIC, "partition": 2 },
                    { "topic": TOPIC, "partition": 3 },
                    { "topic": TOPIC, "partition": 4 },
                    { "topic": TOPIC, "partition": 5 },
                    { "topic": TOPIC, "partition": 6 },
                    { "topic": TOPIC, "partition": 7 },
                ],
                "topology_version": 1,
                "created_at": join_body["created_at"],
            })
        )
    );
    let subscription_id = join_body["id"]
        .as_str()
        .expect("the subscription names its id");

    let mut frames = session.stream_from_earliest(&alice, subscription_id).await;
    let (kind, delivered) = frames.next_after_heartbeats(REQUEST_BOUND).await;
    // `sequence_time` is the broker's clock; it is read back, not predicted.
    let sequence_time = delivered["payload"]["sequence_time"].clone();
    assert_eq!(
        (kind.as_str(), delivered),
        (
            "event",
            json!({
                "kind": "event",
                "payload": {
                    "id": ready_id,
                    "type": READY,
                    "subject_tenant": TENANT_A,
                    "source": "expense-broker-test",
                    "subject": report.to_string(),
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "trace_parent": null,
                    "data": { "report_id": report },
                    "partition": 5,
                    "sequence": 1,
                    "sequence_time": sequence_time,
                },
            }),
        )
    );
}

/// An anonymous group is bound to the principal that created it: Bob's JOIN
/// of Alice's group is refused, though both are in tenant A. Alice's JOIN of
/// the same group with the same interest is then accepted, and she reads her
/// ready report, the partition's sequence 1.
#[tokio::test]
async fn only_its_creator_joins_an_anonymous_group() {
    let session = Session::start().await;
    let worker = session.token(Persona::WorkerA);
    let alice = session.token(Persona::Alice);
    let bob = session.token(Persona::Bob);
    let ready_id = uuid!("e2630000-0000-4000-8000-0000000000a1");
    let report = uuid!("f2630000-0000-4000-8000-0000000000a1");
    let interest = json!({
        "topic": TOPIC,
        "subject_tenant": TENANT_A,
        "ownership_filter": "entire_tenant",
        "types": [READY],
    });

    let ready = session
        .publish_ready(&worker, ready_id, report, ALICE)
        .await;
    assert_eq!((ready.status, ready.body.as_str()), (202, ""));

    let group = session.create_group(&alice).await;
    let group_body = group.json();
    let group_id = group_body["id"].as_str().expect("the group names its id");
    assert!(group_id.starts_with(GROUP_ID_PREFIX), "{group_id}");
    // The group's `id` and `created_at` are the broker's, read back.
    assert_eq!(
        (group.status, &group_body),
        (
            201,
            &json!({
                "id": group_id,
                "kind": "anonymous",
                "tenant": TENANT_A,
                "owner_principal": ALICE,
                "description": null,
                "created_at": group_body["created_at"],
            })
        )
    );

    let refused = session.join(&bob, group_id, &interest).await;
    assert_eq!(
        (refused.status, refused.json()),
        (
            403,
            json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
                "title": "Permission Denied",
                "status": 403,
                "detail": "You do not have permission to perform this operation",
                "instance": "/event-broker/v1/subscriptions",
                "context": {
                    "reason": format!(
                        "consumer group '{group_id}' was created by another principal"
                    ),
                    "resource_type": "gts.cf.core.events.consumer_group.v1~",
                },
            })
        )
    );

    let joined = session.join(&alice, group_id, &interest).await;
    let join_body = joined.json();
    // The subscription's `id` and `created_at` are the broker's, read back.
    // Every partition is assigned to it: the refused JOIN left no member.
    assert_eq!(
        (joined.status, &join_body),
        (
            201,
            &json!({
                "id": join_body["id"],
                "consumer_group": group_id,
                "client_agent": "expense-broker-test",
                "interests": [{
                    "topic": TOPIC,
                    "subject_tenant": TENANT_A,
                    "ownership_filter": "entire_tenant",
                    "barrier_mode": "respect",
                    "types": [READY],
                    "filter": null,
                    "unmatched_types": [],
                }],
                "assigned": [
                    { "topic": TOPIC, "partition": 0 },
                    { "topic": TOPIC, "partition": 1 },
                    { "topic": TOPIC, "partition": 2 },
                    { "topic": TOPIC, "partition": 3 },
                    { "topic": TOPIC, "partition": 4 },
                    { "topic": TOPIC, "partition": 5 },
                    { "topic": TOPIC, "partition": 6 },
                    { "topic": TOPIC, "partition": 7 },
                ],
                "topology_version": 1,
                "created_at": join_body["created_at"],
            })
        )
    );
    let subscription_id = join_body["id"]
        .as_str()
        .expect("the subscription names its id");

    let mut frames = session.stream_from_earliest(&alice, subscription_id).await;
    let (kind, delivered) = frames.next_after_heartbeats(REQUEST_BOUND).await;
    // `sequence_time` is the broker's clock; it is read back, not predicted.
    let sequence_time = delivered["payload"]["sequence_time"].clone();
    assert_eq!(
        (kind.as_str(), delivered),
        (
            "event",
            json!({
                "kind": "event",
                "payload": {
                    "id": ready_id,
                    "type": READY,
                    "subject_tenant": TENANT_A,
                    "source": "expense-broker-test",
                    "subject": report.to_string(),
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "trace_parent": null,
                    "data": { "report_id": report },
                    "partition": 5,
                    "sequence": 1,
                    "sequence_time": sequence_time,
                },
            }),
        )
    );
}

/// A worker cannot join ready reports: worker-a's JOIN of its own group for
/// ready events is refused on the type. Alice's request of tenant A hashes to
/// partition 7, its sequence 1. Worker-a's JOIN of the same group for tenant
/// A's requests is accepted, and it reads Alice's.
#[tokio::test]
async fn a_worker_cannot_join_ready_reports() {
    let session = Session::start().await;
    let alice = session.token(Persona::Alice);
    let worker = session.token(Persona::WorkerA);
    let alice_requested_id = uuid!("e2740000-0000-4000-8000-0000000000a1");
    let alice_report = uuid!("f2740000-0000-4000-8000-0000000000a1");

    let alice_requested = session
        .publish_requested(&alice, TENANT_A, alice_requested_id, alice_report, ALICE)
        .await;
    assert_eq!(
        (alice_requested.status, alice_requested.body.as_str()),
        (202, "")
    );

    let group = session.create_group(&worker).await;
    let group_body = group.json();
    let group_id = group_body["id"].as_str().expect("the group names its id");
    assert!(group_id.starts_with(GROUP_ID_PREFIX), "{group_id}");
    // The group's `id` and `created_at` are the broker's, read back.
    assert_eq!(
        (group.status, &group_body),
        (
            201,
            &json!({
                "id": group_id,
                "kind": "anonymous",
                "tenant": TENANT_A,
                "owner_principal": WORKER_A,
                "description": null,
                "created_at": group_body["created_at"],
            })
        )
    );

    let ready_refused = session
        .join(
            &worker,
            group_id,
            &json!({
                "topic": TOPIC,
                "subject_tenant": TENANT_A,
                "ownership_filter": "entire_tenant",
                "types": [READY],
            }),
        )
        .await;
    assert_eq!(
        (ready_refused.status, ready_refused.json()),
        (
            403,
            json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
                "title": "Permission Denied",
                "status": 403,
                "detail": "You do not have permission to perform this operation",
                "instance": "/event-broker/v1/subscriptions",
                "context": {
                    "reason": format!("calling principal lacks consume on event type '{READY}'"),
                    "resource_type": "gts.cf.core.events.event_type.v1~",
                },
            })
        )
    );

    let joined = session
        .join(
            &worker,
            group_id,
            &json!({
                "topic": TOPIC,
                "subject_tenant": TENANT_A,
                "ownership_filter": "entire_tenant",
                "types": [REQUESTED],
            }),
        )
        .await;
    let join_body = joined.json();
    // The subscription's `id` and `created_at` are the broker's, read back.
    // Every partition is assigned to it: the refused JOIN left no member.
    assert_eq!(
        (joined.status, &join_body),
        (
            201,
            &json!({
                "id": join_body["id"],
                "consumer_group": group_id,
                "client_agent": "expense-broker-test",
                "interests": [{
                    "topic": TOPIC,
                    "subject_tenant": TENANT_A,
                    "ownership_filter": "entire_tenant",
                    "barrier_mode": "respect",
                    "types": [REQUESTED],
                    "filter": null,
                    "unmatched_types": [],
                }],
                                "assigned": [
                    { "topic": TOPIC, "partition": 0 },
                    { "topic": TOPIC, "partition": 1 },
                    { "topic": TOPIC, "partition": 2 },
                    { "topic": TOPIC, "partition": 3 },
                    { "topic": TOPIC, "partition": 4 },
                    { "topic": TOPIC, "partition": 5 },
                    { "topic": TOPIC, "partition": 6 },
                    { "topic": TOPIC, "partition": 7 },
                ],
                "topology_version": 1,
                "created_at": join_body["created_at"],
            })
        )
    );
    let subscription_id = join_body["id"]
        .as_str()
        .expect("the subscription names its id");

    let mut frames = session.stream_from_earliest(&worker, subscription_id).await;
    let (kind, delivered) = frames.next_after_heartbeats(REQUEST_BOUND).await;
    // `sequence_time` is the broker's clock; it is read back, not predicted.
    let sequence_time = delivered["payload"]["sequence_time"].clone();
    assert_eq!(
        (kind.as_str(), delivered),
        (
            "event",
            json!({
                "kind": "event",
                "payload": {
                    "id": alice_requested_id,
                    "type": REQUESTED,
                    "subject_tenant": TENANT_A,
                    "source": "expense-broker-test",
                    "subject": alice_report.to_string(),
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "trace_parent": null,
                    "data": { "travel_cents": 12000, "meals_cents": 3500 },
                    "partition": 7,
                    "sequence": 1,
                    "sequence_time": sequence_time,
                },
            }),
        )
    );
}

/// A worker cannot join another tenant's requests: worker-a's JOIN of its
/// own group for tenant B's requests is refused on the tenant. Cara's request
/// of tenant B hashes to partition 2, its sequence 1. Worker-b's JOIN of a
/// group of its own for tenant B's requests is accepted, and it reads Cara's.
#[tokio::test]
async fn a_worker_cannot_join_another_tenants_requests() {
    let session = Session::start().await;
    let cara = session.token(Persona::Cara);
    let worker = session.token(Persona::WorkerA);
    let tenant_b_worker = session.token(Persona::WorkerB);
    let cara_requested_id = uuid!("e2740000-0000-4000-8000-0000000000c1");
    let cara_report = uuid!("f2740000-0000-4000-8000-0000000000c1");

    let cara_requested = session
        .publish_requested(&cara, TENANT_B, cara_requested_id, cara_report, CARA)
        .await;
    assert_eq!(
        (cara_requested.status, cara_requested.body.as_str()),
        (202, "")
    );

    let group = session.create_group(&worker).await;
    let group_body = group.json();
    let group_id = group_body["id"].as_str().expect("the group names its id");
    assert!(group_id.starts_with(GROUP_ID_PREFIX), "{group_id}");
    // The group's `id` and `created_at` are the broker's, read back.
    assert_eq!(
        (group.status, &group_body),
        (
            201,
            &json!({
                "id": group_id,
                "kind": "anonymous",
                "tenant": TENANT_A,
                "owner_principal": WORKER_A,
                "description": null,
                "created_at": group_body["created_at"],
            })
        )
    );

    let tenant_refused = session
        .join(
            &worker,
            group_id,
            &json!({
                "topic": TOPIC,
                "subject_tenant": TENANT_B,
                "ownership_filter": "entire_tenant",
                "types": [REQUESTED],
            }),
        )
        .await;
    assert_eq!(
        (tenant_refused.status, tenant_refused.json()),
        (
            403,
            json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
                "title": "Permission Denied",
                "status": 403,
                "detail": "You do not have permission to perform this operation",
                "instance": "/event-broker/v1/subscriptions",
                "context": {
                    "reason": "access denied by policy",
                    "resource_type": "gts.cf.core.events.request.v1~",
                },
            })
        )
    );

    let tenant_b_group = session.create_group(&tenant_b_worker).await;
    let tenant_b_group_body = tenant_b_group.json();
    let tenant_b_group_id = tenant_b_group_body["id"]
        .as_str()
        .expect("the group names its id");
    assert!(
        tenant_b_group_id.starts_with(GROUP_ID_PREFIX),
        "{tenant_b_group_id}"
    );
    assert_eq!(
        (tenant_b_group.status, &tenant_b_group_body),
        (
            201,
            &json!({
                "id": tenant_b_group_id,
                "kind": "anonymous",
                "tenant": TENANT_B,
                "owner_principal": WORKER_B,
                "description": null,
                "created_at": tenant_b_group_body["created_at"],
            })
        )
    );

    let tenant_b_joined = session
        .join(
            &tenant_b_worker,
            tenant_b_group_id,
            &json!({
                "topic": TOPIC,
                "subject_tenant": TENANT_B,
                "ownership_filter": "entire_tenant",
                "types": [REQUESTED],
            }),
        )
        .await;
    let tenant_b_join_body = tenant_b_joined.json();
    assert_eq!(
        (tenant_b_joined.status, &tenant_b_join_body),
        (
            201,
            &json!({
                "id": tenant_b_join_body["id"],
                "consumer_group": tenant_b_group_id,
                "client_agent": "expense-broker-test",
                "interests": [{
                    "topic": TOPIC,
                    "subject_tenant": TENANT_B,
                    "ownership_filter": "entire_tenant",
                    "barrier_mode": "respect",
                    "types": [REQUESTED],
                    "filter": null,
                    "unmatched_types": [],
                }],
                                "assigned": [
                    { "topic": TOPIC, "partition": 0 },
                    { "topic": TOPIC, "partition": 1 },
                    { "topic": TOPIC, "partition": 2 },
                    { "topic": TOPIC, "partition": 3 },
                    { "topic": TOPIC, "partition": 4 },
                    { "topic": TOPIC, "partition": 5 },
                    { "topic": TOPIC, "partition": 6 },
                    { "topic": TOPIC, "partition": 7 },
                ],
                "topology_version": 1,
                "created_at": tenant_b_join_body["created_at"],
            })
        )
    );
    let tenant_b_subscription_id = tenant_b_join_body["id"]
        .as_str()
        .expect("the subscription names its id");

    let mut tenant_b_frames = session
        .stream_from_earliest(&tenant_b_worker, tenant_b_subscription_id)
        .await;
    let (kind, delivered) = tenant_b_frames.next_after_heartbeats(REQUEST_BOUND).await;
    let sequence_time = delivered["payload"]["sequence_time"].clone();
    assert_eq!(
        (kind.as_str(), delivered),
        (
            "event",
            json!({
                "kind": "event",
                "payload": {
                    "id": cara_requested_id,
                    "type": REQUESTED,
                    "subject_tenant": TENANT_B,
                    "source": "expense-broker-test",
                    "subject": cara_report.to_string(),
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": CARA,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "trace_parent": null,
                    "data": { "travel_cents": 12000, "meals_cents": 3500 },
                    "partition": 2,
                    "sequence": 1,
                    "sequence_time": sequence_time,
                },
            }),
        )
    );
}

/// The broker never acts for a caller whose tenant or subject is the nil UUID.
/// Worker-a's tokens with a nil tenant and with a nil subject are refused the
/// seek and the stream of worker-a's subscription by the broker's identity
/// check, before any read; the reason names that check. Worker-a's own token
/// then seeks and streams the same subscription and reads Alice's request,
/// which hashes to partition 3, the partition's sequence 1.
#[tokio::test]
async fn a_nil_tenant_or_subject_cannot_seek_or_stream_a_subscription() {
    let session = Session::start().await;
    let alice = session.token(Persona::Alice);
    let worker = session.token(Persona::WorkerA);
    let requested_id = uuid!("e2750000-0000-4000-8000-0000000000a1");
    let report = uuid!("f2750000-0000-4000-8000-0000000000a1");

    let requested = session
        .publish_requested(&alice, TENANT_A, requested_id, report, ALICE)
        .await;
    assert_eq!((requested.status, requested.body.as_str()), (202, ""));

    let group = session.create_group(&worker).await;
    let group_body = group.json();
    let group_id = group_body["id"].as_str().expect("the group names its id");
    assert!(group_id.starts_with(GROUP_ID_PREFIX), "{group_id}");
    // The group's `id` and `created_at` are the broker's, read back.
    assert_eq!(
        (group.status, &group_body),
        (
            201,
            &json!({
                "id": group_id,
                "kind": "anonymous",
                "tenant": TENANT_A,
                "owner_principal": WORKER_A,
                "description": null,
                "created_at": group_body["created_at"],
            })
        )
    );

    let joined = session
        .join(
            &worker,
            group_id,
            &json!({
                "topic": TOPIC,
                "subject_tenant": TENANT_A,
                "ownership_filter": "entire_tenant",
                "types": [REQUESTED],
            }),
        )
        .await;
    let join_body = joined.json();
    // The subscription's `id` and `created_at` are the broker's, read back.
    assert_eq!(
        (joined.status, &join_body),
        (
            201,
            &json!({
                "id": join_body["id"],
                "consumer_group": group_id,
                "client_agent": "expense-broker-test",
                "interests": [{
                    "topic": TOPIC,
                    "subject_tenant": TENANT_A,
                    "ownership_filter": "entire_tenant",
                    "barrier_mode": "respect",
                    "types": [REQUESTED],
                    "filter": null,
                    "unmatched_types": [],
                }],
                "assigned": [
                    { "topic": TOPIC, "partition": 0 },
                    { "topic": TOPIC, "partition": 1 },
                    { "topic": TOPIC, "partition": 2 },
                    { "topic": TOPIC, "partition": 3 },
                    { "topic": TOPIC, "partition": 4 },
                    { "topic": TOPIC, "partition": 5 },
                    { "topic": TOPIC, "partition": 6 },
                    { "topic": TOPIC, "partition": 7 },
                ],
                "topology_version": 1,
                "created_at": join_body["created_at"],
            })
        )
    );
    let subscription_id = join_body["id"]
        .as_str()
        .expect("the subscription names its id");

    // Before any seek or stream of worker-a's own, so no cursor or stream
    // lease of its own answers them.
    let nil_callers = [
        (
            "nil tenant",
            session
                .idp
                .token(TestClaims::of(Persona::WorkerA).tenant(Uuid::nil())),
        ),
        (
            "nil subject",
            session
                .idp
                .token(TestClaims::of(Persona::WorkerA).subject_text(&Uuid::nil().to_string())),
        ),
    ];
    let no_identity = "the caller has no identity: its subject or tenant is the nil UUID";
    for (caller, token) in nil_callers {
        let seek = session.seek_to_earliest(&token, subscription_id).await;
        assert_eq!(
            (caller, "seek", seek.status, seek.json()),
            (
                caller,
                "seek",
                403,
                json!({
                    "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
                    "title": "Permission Denied",
                    "status": 403,
                    "detail": "You do not have permission to perform this operation",
                    "instance": format!("/event-broker/v1/subscriptions/{subscription_id}:seek"),
                    "context": {
                        "reason": no_identity,
                        "resource_type": "gts.cf.core.events.request.v1~",
                    },
                })
            )
        );

        let stream = session.refused_stream(&token, subscription_id).await;
        assert_eq!(
            (caller, "stream", stream.status, stream.json()),
            (
                caller,
                "stream",
                403,
                json!({
                    "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
                    "title": "Permission Denied",
                    "status": 403,
                    "detail": "You do not have permission to perform this operation",
                    "instance": "/event-broker/v1/events:sse",
                    "context": {
                        "reason": no_identity,
                        "resource_type": "gts.cf.core.events.request.v1~",
                    },
                })
            )
        );
    }

    let seek = session.seek_to_earliest(&worker, subscription_id).await;
    // Every partition resolves `earliest` to its floor, 0 on a partition
    // nothing was trimmed from.
    assert_eq!(
        (seek.status, seek.json()),
        (
            200,
            json!({
                "positions": {
                    TOPIC: [
                        { "partition": 0, "value": 0 },
                        { "partition": 1, "value": 0 },
                        { "partition": 2, "value": 0 },
                        { "partition": 3, "value": 0 },
                        { "partition": 4, "value": 0 },
                        { "partition": 5, "value": 0 },
                        { "partition": 6, "value": 0 },
                        { "partition": 7, "value": 0 },
                    ],
                },
            })
        )
    );

    let mut frames = session.open_stream(&worker, subscription_id).await;
    let (kind, delivered) = frames.next_after_heartbeats(REQUEST_BOUND).await;
    // `sequence_time` is the broker's clock; it is read back, not predicted.
    let sequence_time = delivered["payload"]["sequence_time"].clone();
    assert_eq!(
        (kind.as_str(), delivered),
        (
            "event",
            json!({
                "kind": "event",
                "payload": {
                    "id": requested_id,
                    "type": REQUESTED,
                    "subject_tenant": TENANT_A,
                    "source": "expense-broker-test",
                    "subject": report.to_string(),
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "trace_parent": null,
                    "data": { "travel_cents": 12000, "meals_cents": 3500 },
                    "partition": 3,
                    "sequence": 1,
                    "sequence_time": sequence_time,
                },
            }),
        )
    );
}

/// An anonymous group is bound to its creator's subject in its creator's
/// tenant: Alice's subject with tenant B is refused the JOIN of Alice's group
/// by the broker, before any policy call. Alice's own token then JOINs the same
/// group with the same interest, and she reads her ready report, the
/// partition's sequence 1.
#[tokio::test]
async fn the_same_subject_in_another_tenant_cannot_join_an_anonymous_group() {
    let session = Session::start().await;
    let worker = session.token(Persona::WorkerA);
    let alice = session.token(Persona::Alice);
    let alice_in_tenant_b = session
        .idp
        .token(TestClaims::of(Persona::Alice).tenant(TENANT_B));
    let ready_id = uuid!("e2760000-0000-4000-8000-0000000000a1");
    let report = uuid!("f2760000-0000-4000-8000-0000000000a1");
    let interest = json!({
        "topic": TOPIC,
        "subject_tenant": TENANT_A,
        "ownership_filter": "entire_tenant",
        "types": [READY],
    });

    let ready = session
        .publish_ready(&worker, ready_id, report, ALICE)
        .await;
    assert_eq!((ready.status, ready.body.as_str()), (202, ""));

    let group = session.create_group(&alice).await;
    let group_body = group.json();
    let group_id = group_body["id"].as_str().expect("the group names its id");
    assert!(group_id.starts_with(GROUP_ID_PREFIX), "{group_id}");
    // The group's `id` and `created_at` are the broker's, read back.
    assert_eq!(
        (group.status, &group_body),
        (
            201,
            &json!({
                "id": group_id,
                "kind": "anonymous",
                "tenant": TENANT_A,
                "owner_principal": ALICE,
                "description": null,
                "created_at": group_body["created_at"],
            })
        )
    );

    let refused = session.join(&alice_in_tenant_b, group_id, &interest).await;
    assert_eq!(
        (refused.status, refused.json()),
        (
            403,
            json!({
                "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
                "title": "Permission Denied",
                "status": 403,
                "detail": "You do not have permission to perform this operation",
                "instance": "/event-broker/v1/subscriptions",
                "context": {
                    "reason": format!(
                        "consumer group '{group_id}' was created by another principal"
                    ),
                    "resource_type": "gts.cf.core.events.consumer_group.v1~",
                },
            })
        )
    );

    let joined = session.join(&alice, group_id, &interest).await;
    let join_body = joined.json();
    // The subscription's `id` and `created_at` are the broker's, read back.
    // Every partition is assigned to it: the refused JOIN left no member.
    assert_eq!(
        (joined.status, &join_body),
        (
            201,
            &json!({
                "id": join_body["id"],
                "consumer_group": group_id,
                "client_agent": "expense-broker-test",
                "interests": [{
                    "topic": TOPIC,
                    "subject_tenant": TENANT_A,
                    "ownership_filter": "entire_tenant",
                    "barrier_mode": "respect",
                    "types": [READY],
                    "filter": null,
                    "unmatched_types": [],
                }],
                "assigned": [
                    { "topic": TOPIC, "partition": 0 },
                    { "topic": TOPIC, "partition": 1 },
                    { "topic": TOPIC, "partition": 2 },
                    { "topic": TOPIC, "partition": 3 },
                    { "topic": TOPIC, "partition": 4 },
                    { "topic": TOPIC, "partition": 5 },
                    { "topic": TOPIC, "partition": 6 },
                    { "topic": TOPIC, "partition": 7 },
                ],
                "topology_version": 1,
                "created_at": join_body["created_at"],
            })
        )
    );
    let subscription_id = join_body["id"]
        .as_str()
        .expect("the subscription names its id");

    let mut frames = session.stream_from_earliest(&alice, subscription_id).await;
    let (kind, delivered) = frames.next_after_heartbeats(REQUEST_BOUND).await;
    // `sequence_time` is the broker's clock; it is read back, not predicted.
    let sequence_time = delivered["payload"]["sequence_time"].clone();
    assert_eq!(
        (kind.as_str(), delivered),
        (
            "event",
            json!({
                "kind": "event",
                "payload": {
                    "id": ready_id,
                    "type": READY,
                    "subject_tenant": TENANT_A,
                    "source": "expense-broker-test",
                    "subject": report.to_string(),
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "trace_parent": null,
                    "data": { "report_id": report },
                    "partition": 5,
                    "sequence": 1,
                    "sequence_time": sequence_time,
                },
            }),
        )
    );
}
