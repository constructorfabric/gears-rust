//! The `expense-broker` binary, run as a process against the committed
//! `examples/event-broker-expense-reports/config/broker.yaml` (`tests/common`): users and
//! workers authenticate through the OIDC plugin against a local HTTPS `IdP`,
//! and the example's policy authorizes every call.

mod common;

use std::time::Duration;

use common::{Broker, Finished, Reply, SseFrames};
use event_broker_expense_reports_test_idp::{Persona, TestClaims, TestIdp};
use serde_json::json;
use uuid::{Uuid, uuid};

/// The bound on each request with its body, each SSE frame and each wait for
/// the event, so a broker that stops answering fails the test instead of
/// hanging it.
const REQUEST_BOUND: Duration = Duration::from_secs(10);

const TOPIC: &str = "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1";
const REQUESTED: &str = "gts.cf.core.events.event.v1~fabrikam.finance.reports.requested.v1~";
const REPORT_SUBJECT_TYPE: &str = "gts.fabrikam.finance.reports.report.v1~";

/// The example topic's partitions, as `broker.yaml` sets them.
const PARTITIONS: u32 = 8;

/// What the broker puts before the uuid of an anonymous consumer group's id.
const GROUP_ID_PREFIX: &str = "gts.cf.core.events.consumer_group.v1~";

const TENANT_A: Uuid = uuid!("a0000000-0000-4000-8000-000000000001");
const ALICE: Uuid = uuid!("11000000-0000-4000-8000-000000000001");
const WORKER_A: Uuid = uuid!("22000000-0000-4000-8000-000000000001");

/// `broker.yaml` sets `gears.grpc-hub.config.listen_addr: none`: the hub,
/// linked through cluster and api-gateway, binds no listener, since every
/// caller of the broker comes over REST. Its start log says so, holds no
/// listening line, and readiness still answers 200.
#[tokio::test]
async fn the_broker_binds_no_grpc_listener() {
    let idp = TestIdp::spawn("expense-reports").await;
    let broker = Broker::start(&idp).await;
    let client = reqwest::Client::builder()
        .timeout(REQUEST_BOUND)
        .build()
        .expect("build the HTTP client");

    let ready = Reply::send(client.get(broker.url("/readyz")), REQUEST_BOUND).await;
    assert_eq!(
        (ready.status, ready.www_authenticate, ready.body.as_str()),
        (200, Vec::<String>::new(), "")
    );

    let logs = broker.logs();
    let disabled = logs
        .iter()
        .filter(|line| line.contains("gRPC hub listener disabled (listen_addr: none)"))
        .count();
    let listening: Vec<&String> = logs
        .iter()
        .filter(|line| line.contains("gRPC hub listening"))
        .collect();
    assert_eq!(
        (disabled, listening),
        (1, Vec::<&String>::new()),
        "{}",
        logs.join("\n")
    );
}

#[tokio::test]
async fn the_check_command_accepts_the_committed_configuration() {
    let finished = Finished::check_committed().await;

    assert_eq!(finished.status.code(), Some(0), "{}", finished.output);
}

/// Alice's token is checked by the OIDC plugin (her role from `sub_type`);
/// both resolvers pick the example's vendor; the policy admits her publish of a
/// request she owns in her tenant; the broker checks `data` against the
/// contract. Alice publishes first, so a refusal of her token or her publish
/// fails there. The stored event is then read back over SSE as tenant A's
/// worker, the role the policy lets read requests: its group seeks `earliest`
/// and the stream delivers what was published before it opened.
#[tokio::test]
async fn a_users_token_publishes_through_the_oidc_plugin_and_the_example_policy() {
    let idp = TestIdp::spawn("expense-reports").await;
    let broker = Broker::start(&idp).await;
    let client = reqwest::Client::builder()
        .timeout(REQUEST_BOUND)
        .build()
        .expect("build the HTTP client");
    let alice = idp.token(TestClaims::of(Persona::Alice));
    let worker = idp.token(TestClaims::of(Persona::WorkerA));
    let event_id = uuid!("e1000000-0000-4000-8000-000000000001");
    let report_id = uuid!("f1000000-0000-4000-8000-000000000001");

    let publish = Reply::send(
        client
            .post(broker.url("/event-broker/v1/events"))
            .bearer_auth(&alice)
            .json(&json!({
                "id": event_id,
                "type": REQUESTED,
                "subject_tenant": TENANT_A,
                "source": "expense-broker-test",
                "subject": report_id.to_string(),
                "subject_type": REPORT_SUBJECT_TYPE,
                "subject_owner": ALICE,
                "occurred_at": "2026-11-20T10:00:00Z",
                "data": { "travel_cents": 12000, "meals_cents": 3500 },
            })),
        REQUEST_BOUND,
    )
    .await;
    assert_eq!((publish.status, publish.body.as_str()), (202, ""));

    let group = Reply::send(
        client
            .post(broker.url("/event-broker/v1/consumer-groups"))
            .bearer_auth(&worker)
            .json(&json!({ "client_agent": "expense-broker-test" })),
        REQUEST_BOUND,
    )
    .await;
    assert_eq!(group.status, 201, "{}", group.body);
    // The group's `id` and `created_at` are the broker's; they are read back,
    // not predicted.
    let group_body = group.json();
    let group_id = group_body["id"].as_str().expect("the group names its id");
    assert!(group_id.starts_with(GROUP_ID_PREFIX), "{group_id}");
    assert_eq!(
        group_body,
        json!({
            "id": group_id,
            "kind": "anonymous",
            "tenant": TENANT_A,
            "owner_principal": WORKER_A,
            "description": null,
            "created_at": group_body["created_at"],
        })
    );

    let join = Reply::send(
        client
            .post(broker.url("/event-broker/v1/subscriptions"))
            .bearer_auth(&worker)
            .json(&json!({
                "consumer_group": group_id,
                "client_agent": "expense-broker-test",
                "interests": [{
                    "topic": TOPIC,
                    "subject_tenant": TENANT_A,
                    "ownership_filter": "entire_tenant",
                    "types": [REQUESTED],
                }],
            })),
        REQUEST_BOUND,
    )
    .await;
    assert_eq!(join.status, 201, "{}", join.body);
    // The subscription's `id` and `created_at` are the broker's, read back.
    let join_body = join.json();
    let subscription_id = join_body["id"]
        .as_str()
        .expect("the subscription names its id");
    let assigned: Vec<_> = (0..PARTITIONS)
        .map(|partition| json!({ "topic": TOPIC, "partition": partition }))
        .collect();
    assert_eq!(
        join_body,
        json!({
            "id": subscription_id,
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
            "assigned": assigned,
            "topology_version": 1,
            "created_at": join_body["created_at"],
        })
    );

    let earliest: Vec<_> = (0..PARTITIONS)
        .map(|partition| json!({ "partition": partition, "value": "earliest" }))
        .collect();
    let seek = Reply::send(
        client
            .post(broker.url(&format!(
                "/event-broker/v1/subscriptions/{subscription_id}:seek"
            )))
            .bearer_auth(&worker)
            .json(&json!({ "topology_version": 1, "positions": { TOPIC: earliest } })),
        REQUEST_BOUND,
    )
    .await;
    assert_eq!(seek.status, 200, "{}", seek.body);
    let rewound: Vec<_> = (0..PARTITIONS)
        .map(|partition| json!({ "partition": partition, "value": 0 }))
        .collect();
    assert_eq!(seek.json(), json!({ "positions": { TOPIC: rewound } }));

    // A stream outlives any total timeout; each read waits at most the bound.
    let stream_client = reqwest::Client::builder()
        .read_timeout(REQUEST_BOUND)
        .build()
        .expect("build the stream client");
    let mut frames = SseFrames::open(
        stream_client
            .get(broker.url(&format!(
                "/event-broker/v1/events:sse?subscription={subscription_id}"
            )))
            .bearer_auth(&worker),
        REQUEST_BOUND,
    )
    .await;
    assert_eq!(frames.status(), 200);
    let assigned: Vec<_> = (0..PARTITIONS)
        .map(|partition| {
            json!({ "topic": TOPIC, "partition": partition, "offset": 0, "last_examined": 0 })
        })
        .collect();
    assert_eq!(
        frames.next(REQUEST_BOUND).await,
        (
            "topology".to_owned(),
            json!({ "kind": "topology", "topology_version": 1, "assigned": assigned }),
        )
    );

    let (kind, event) = frames.next_after_heartbeats(REQUEST_BOUND).await;
    // `sequence_time` is the broker's clock; it is read back, not predicted.
    let sequence_time = event["payload"]["sequence_time"].clone();
    assert_eq!(
        (kind.as_str(), event),
        (
            "event",
            json!({
                "kind": "event",
                "payload": {
                    "id": event_id,
                    "type": REQUESTED,
                    "subject_tenant": TENANT_A,
                    "source": "expense-broker-test",
                    "subject": report_id.to_string(),
                    "subject_type": REPORT_SUBJECT_TYPE,
                    "subject_owner": ALICE,
                    "occurred_at": "2026-11-20T10:00:00Z",
                    "trace_parent": null,
                    "data": { "travel_cents": 12000, "meals_cents": 3500 },
                    // The type's partition key is `/id`: the event id hashes to
                    // partition 3 of 8.
                    "partition": 3,
                    "sequence": 1,
                    "sequence_time": sequence_time,
                },
            }),
        )
    );
}
