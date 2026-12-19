//! `:stream`/`:sse` coverage: frame shapes and the stream-lease lifecycle.
//!
//! These tests bypass `RequestCase::send()` (which eagerly collects the
//! *entire* response body via `axum::body::to_bytes` - fine for ordinary
//! JSON responses, but `:stream`/`:sse` bodies are intentionally long-lived
//! and never naturally end, so collecting them in full would hang forever).
//! Instead they drive `harness.router()` directly with `tower::ServiceExt`,
//! matching `api/rest/routes/routes_tests.rs`'s existing streaming-test
//! pattern (`idle_timeout_closes_connection_after_silence_but_not_between_heartbeats`).

use axum::body::Body;
use axum::http::{HeaderValue, Method, Request, StatusCode};
use serde_json::json;
use tokio_stream::StreamExt;
use tower::ServiceExt;
use uuid::Uuid;

use std::sync::Arc;
use std::time::Duration;

use event_broker_sdk::Sequence;
use event_broker_sdk::api::Position;
use event_broker_sdk::backend::{
    AppendRequest, Appended, Backend, BackendError, Dedup, LogClaim, Provisioning, TopicPartition,
    TopicSpec, Wait, Watch,
};
use event_broker_sdk::models::{Event as SdkEvent, PartitionRange, TopicSegment};
use memory_event_broker_plugin::MemoryBackend;
use toolkit_gts::gts_id;

use toolkit_gts::GtsInstanceId;

use crate::domain::streaming::source::PartitionKey;
use crate::test_support::{EventBrokerHarness, Json, RequestCase, StaticTypesRegistry};

#[tokio::test]
async fn stream_events_returns_409_positions_not_set_when_unseeded() {
    let harness = EventBrokerHarness::builder()
        .with_type_registry(StaticTypesRegistry::of(json!([
            { "id": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1", "partitions": 1 },
        ])))
        .build()
        .await;
    let group = harness.api_v1().post_consumer_groups().send().await.json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = harness
        .api_v1()
        .post_subscriptions()
        .with_body(Json(&json!({
            "consumer_group": group,
            "client_agent": "a",
            "interests": [{
                "topic": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1",
                "subject_tenant": Uuid::new_v4(), "ownership_filter": "entire_tenant",
                "types": ["gts.cf.core.events.event.v1~x.eb.t1.foo.v1~"],
            }],
        })))
        .send()
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    let resp = harness.api_v1().get_events_stream(&id).send().await;

    resp.assert_status(409);
    let seek_hint = format!("call POST /v1/subscriptions/{id}:seek before re-opening the stream");
    assert_eq!(
        resp.json(),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.failed_precondition.v1~",
            "title": "Failed Precondition",
            "status": 409,
            "detail": "Operation precondition not met",
            "instance": "/event-broker/v1/events:stream",
            "context": {
                "violations": [{
                    "type": "positions_not_set",
                    "subject": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1:0",
                    "description": seek_hint,
                }],
                "resource_type": "gts.cf.core.events.subscription.v1~",
            },
        })
    );
}

#[tokio::test]
async fn stream_events_returns_404_for_unknown_subscription() {
    let harness = EventBrokerHarness::builder().build().await;
    let missing_id = Uuid::new_v4();

    let resp = harness
        .api_v1()
        .get_events_stream(&missing_id.to_string())
        .send()
        .await;

    resp.assert_status(404);
    assert_eq!(
        resp.json(),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~",
            "title": "Not Found",
            "status": 404,
            "detail": format!("subscription '{missing_id}' does not exist"),
            "instance": "/event-broker/v1/events:stream",
            "context": {
                "resource_name": missing_id.to_string(),
                "resource_type": "gts.cf.core.events.subscription.v1~",
            },
        })
    );
}

#[tokio::test]
async fn stream_events_happy_path_emits_topology_frame_first() {
    let harness = EventBrokerHarness::builder()
        .with_type_registry(StaticTypesRegistry::of(json!([
            { "id": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1", "partitions": 1 },
        ])))
        .build()
        .await;
    let group = harness.api_v1().post_consumer_groups().send().await.json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = harness
        .api_v1()
        .post_subscriptions()
        .with_body(Json(&json!({
            "consumer_group": group,
            "client_agent": "a",
            "interests": [{
                "topic": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1",
                "subject_tenant": Uuid::new_v4(), "ownership_filter": "entire_tenant",
                "types": ["gts.cf.core.events.event.v1~x.eb.t1.foo.v1~"],
            }],
        })))
        .send()
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    harness
        .api_v1()
        .post_subscription_seek(&id)
        .with_body(Json(&json!({
            "topology_version": 1, "positions": { ("gts.cf.core.events.topic.v1~x.eb.t1.topic.v1"): [{ "partition": 0, "value": "earliest" }] }
        })))
        .send()
        .await
        .assert_status(200);

    let request = Request::builder()
        .method("GET")
        .uri(format!("/event-broker/v1/events:stream?subscription={id}"))
        .body(Body::empty())
        .expect("request must build");
    let response = harness
        .router()
        .clone()
        .oneshot(request)
        .await
        .expect("the service itself must not error");
    assert_eq!(response.status(), StatusCode::OK);

    // Extract the per-connection boundary from the Content-Type header so the
    // assertion is not coupled to the exact UUID value.
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let boundary = content_type
        .split("boundary=")
        .nth(1)
        .expect("Content-Type must carry a boundary parameter")
        .trim()
        .to_owned();

    let mut stream = response.into_body().into_data_stream();
    let first_chunk = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("must receive the first frame within 2s")
        .expect("stream must not end before the first frame")
        .expect("first chunk must not be an error");
    let text = String::from_utf8_lossy(&first_chunk).into_owned();
    assert_eq!(
        text,
        format!(
            "--{boundary}\r\nContent-Type: application/json\r\n\r\n\
             {{\"kind\":\"topology\",\"topology_version\":1,\"assigned\":\
             [{{\"topic\":\"gts.cf.core.events.topic.v1~x.eb.t1.topic.v1\",\"partition\":0,\"offset\":0,\
             \"last_examined\":0}}]}}\r\n"
        )
    );
}

#[tokio::test]
async fn stream_events_second_stream_on_same_subscription_returns_409_streaming_in_progress() {
    let harness = EventBrokerHarness::builder()
        .with_type_registry(StaticTypesRegistry::of(json!([
            { "id": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1", "partitions": 1 },
        ])))
        .build()
        .await;
    let group = harness.api_v1().post_consumer_groups().send().await.json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = harness
        .api_v1()
        .post_subscriptions()
        .with_body(Json(&json!({
            "consumer_group": group,
            "client_agent": "a",
            "interests": [{
                "topic": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1",
                "subject_tenant": Uuid::new_v4(), "ownership_filter": "entire_tenant",
                "types": ["gts.cf.core.events.event.v1~x.eb.t1.foo.v1~"],
            }],
        })))
        .send()
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    harness
        .api_v1()
        .post_subscription_seek(&id)
        .with_body(Json(&json!({
            "topology_version": 1, "positions": { ("gts.cf.core.events.topic.v1~x.eb.t1.topic.v1"): [{ "partition": 0, "value": "earliest" }] }
        })))
        .send()
        .await
        .assert_status(200);

    let request1 = Request::builder()
        .method("GET")
        .uri(format!("/event-broker/v1/events:stream?subscription={id}"))
        .body(Body::empty())
        .expect("request must build");
    // Held alive (not dropped) for the rest of the test - dropping the
    // response body would release the subscription's stream lease immediately.
    let first_response = harness
        .router()
        .clone()
        .oneshot(request1)
        .await
        .expect("the service itself must not error");
    assert_eq!(first_response.status(), StatusCode::OK);

    let resp = harness.api_v1().get_events_stream(&id).send().await;

    resp.assert_status(409);
    assert_eq!(
        resp.json(),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.failed_precondition.v1~",
            "title": "Failed Precondition",
            "status": 409,
            "detail": "Operation precondition not met",
            "instance": "/event-broker/v1/events:stream",
            "context": {
                "violations": [{
                    "type": "streaming_in_progress",
                    "subject": id,
                    "description": "one stream per subscription; a second stream or a SEEK is refused while it is open",
                }],
                "resource_type": "gts.cf.core.events.subscription.v1~",
            },
        })
    );

    drop(first_response);
}

#[tokio::test]
async fn seek_while_streaming_returns_409_streaming_in_progress() {
    let harness = EventBrokerHarness::builder()
        .with_type_registry(StaticTypesRegistry::of(json!([
            { "id": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1", "partitions": 1 },
        ])))
        .build()
        .await;
    let group = harness.api_v1().post_consumer_groups().send().await.json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = harness
        .api_v1()
        .post_subscriptions()
        .with_body(Json(&json!({
            "consumer_group": group,
            "client_agent": "a",
            "interests": [{
                "topic": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1",
                "subject_tenant": Uuid::new_v4(), "ownership_filter": "entire_tenant",
                "types": ["gts.cf.core.events.event.v1~x.eb.t1.foo.v1~"],
            }],
        })))
        .send()
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    harness
        .api_v1()
        .post_subscription_seek(&id)
        .with_body(Json(&json!({
            "topology_version": 1, "positions": { ("gts.cf.core.events.topic.v1~x.eb.t1.topic.v1"): [{ "partition": 0, "value": "earliest" }] }
        })))
        .send()
        .await
        .assert_status(200);

    let request = Request::builder()
        .method("GET")
        .uri(format!("/event-broker/v1/events:stream?subscription={id}"))
        .body(Body::empty())
        .expect("request must build");
    let stream_response = harness
        .router()
        .clone()
        .oneshot(request)
        .await
        .expect("the service itself must not error");
    assert_eq!(stream_response.status(), StatusCode::OK);

    let resp = harness
        .api_v1()
        .post_subscription_seek(&id)
        .with_body(Json(&json!({
            "topology_version": 1, "positions": { ("gts.cf.core.events.topic.v1~x.eb.t1.topic.v1"): [{ "partition": 0, "value": "latest" }] }
        })))
        .send()
        .await;

    resp.assert_status(409);
    assert_eq!(
        resp.json(),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.failed_precondition.v1~",
            "title": "Failed Precondition",
            "status": 409,
            "detail": "Operation precondition not met",
            "instance": format!("/event-broker/v1/subscriptions/{id}:seek"),
            "context": {
                "violations": [{
                    "type": "streaming_in_progress",
                    "subject": id,
                    "description": "one stream per subscription; a second stream or a SEEK is refused while it is open",
                }],
                "resource_type": "gts.cf.core.events.subscription.v1~",
            },
        })
    );

    drop(stream_response);
}

/// A GET of the subscription is answered while a stream is open, with the same
/// body as before the stream opened.
#[tokio::test]
async fn a_get_during_an_open_stream_answers_the_subscription() {
    let harness = EventBrokerHarness::builder()
        .with_type_registry(StaticTypesRegistry::of(json!([
            { "id": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1", "partitions": 1 },
        ])))
        .build()
        .await;
    let group = harness.api_v1().post_consumer_groups().send().await.json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = harness
        .api_v1()
        .post_subscriptions()
        .with_body(Json(&json!({
            "consumer_group": group,
            "client_agent": "a",
            "interests": [{
                "topic": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1",
                "subject_tenant": Uuid::new_v4(), "ownership_filter": "entire_tenant",
                "types": ["gts.cf.core.events.event.v1~x.eb.t1.foo.v1~"],
            }],
        })))
        .send()
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    harness
        .api_v1()
        .post_subscription_seek(&id)
        .with_body(Json(&json!({
            "topology_version": 1, "positions": { ("gts.cf.core.events.topic.v1~x.eb.t1.topic.v1"): [{ "partition": 0, "value": "earliest" }] }
        })))
        .send()
        .await
        .assert_status(200);
    let before = harness.api_v1().get_subscription(&id).send().await;
    before.assert_status(200);

    let request = Request::builder()
        .method("GET")
        .uri(format!("/event-broker/v1/events:stream?subscription={id}"))
        .body(Body::empty())
        .expect("request must build");
    let stream_response = harness
        .router()
        .clone()
        .oneshot(request)
        .await
        .expect("the service itself must not error");
    assert_eq!(stream_response.status(), StatusCode::OK);

    let during = harness.api_v1().get_subscription(&id).send().await;

    during.assert_status(200);
    assert_eq!(during.json(), before.json());

    drop(stream_response);
}

/// A memory backend that declares it cannot push heads, so the loader polls
/// `resolve(Latest)` for them (feature 0007 §2.5); everything else is the
/// memory backend's.
struct PolledMemory(MemoryBackend);

#[async_trait::async_trait]
impl Backend for PolledMemory {
    async fn provision(
        &self,
        topic: &TopicSpec,
        claim: &LogClaim,
    ) -> Result<Provisioning, BackendError> {
        self.0.provision(topic, claim).await
    }
    async fn append(&self, request: &AppendRequest<'_>) -> Result<Appended, BackendError> {
        self.0.append(request).await
    }
    fn dedup(&self) -> Dedup {
        self.0.dedup()
    }
    fn max_events_per_append(&self) -> usize {
        self.0.max_events_per_append()
    }
    async fn read(
        &self,
        at: &TopicPartition,
        offset: Sequence,
        max_events: usize,
        wait: Wait,
    ) -> Result<Vec<SdkEvent>, BackendError> {
        self.0.read(at, offset, max_events, wait).await
    }
    async fn resolve(
        &self,
        at: &TopicPartition,
        position: Position,
    ) -> Result<Sequence, BackendError> {
        self.0.resolve(at, position).await
    }
    fn watch(&self) -> Watch<'_> {
        Watch::Poll(Duration::from_millis(20))
    }
    async fn query(
        &self,
        at: &TopicPartition,
        range: PartitionRange,
    ) -> Result<Vec<TopicSegment>, BackendError> {
        self.0.query(at, range).await
    }
}

#[tokio::test]
async fn stream_events_delivers_a_published_event_on_a_pushed_head() {
    delivers_a_published_event_on_its_head_change(Arc::new(MemoryBackend::new())).await;
}

#[tokio::test]
async fn stream_events_delivers_a_published_event_on_a_polled_head() {
    delivers_a_published_event_on_its_head_change(Arc::new(PolledMemory(MemoryBackend::new())))
        .await;
}

/// Verifies the wake-up itself - the backend's head watch moving the
/// partition's head in the loader (`infra::loader::heads`) - delivers a live
/// event promptly, not just that a pre-seeded position can be replayed. A
/// regression here would only show up as a stream that never wakes until its
/// next heartbeat.
async fn delivers_a_published_event_on_its_head_change(backend: Arc<dyn Backend>) {
    let harness = EventBrokerHarness::builder()
        .with_backend(backend)
        .with_type_registry(StaticTypesRegistry::of(json!([
            { "id": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1", "partitions": 1 },
            {
                "id": "gts.cf.core.events.event.v1~x.eb.t1.foo.v1~",
                "topic": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1",
                "allowed_subject_types": ["gts.x.eb.t1.subject.v1~"],
            },
        ])))
        .build()
        .await;
    let group = harness.api_v1().post_consumer_groups().send().await.json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let tenant_id = Uuid::new_v4();
    let id = harness
        .api_v1()
        .post_subscriptions()
        .with_body(Json(&json!({
            "consumer_group": group,
            "client_agent": "a",
            "interests": [{
                "topic": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1",
                "subject_tenant": tenant_id, "ownership_filter": "entire_tenant",
                "types": ["gts.cf.core.events.event.v1~x.eb.t1.foo.v1~"],
            }],
        })))
        .send()
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    harness
        .api_v1()
        .post_subscription_seek(&id)
        .with_body(Json(&json!({
            "topology_version": 1, "positions": { ("gts.cf.core.events.topic.v1~x.eb.t1.topic.v1"): [{ "partition": 0, "value": "earliest" }] }
        })))
        .send()
        .await
        .assert_status(200);

    let request = Request::builder()
        .method("GET")
        .uri(format!("/event-broker/v1/events:stream?subscription={id}"))
        .body(Body::empty())
        .expect("request must build");
    let response = harness
        .router()
        .clone()
        .oneshot(request)
        .await
        .expect("the service itself must not error");
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();
    tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("must receive the topology frame within 2s")
        .expect("stream must not end before the topology frame")
        .expect("topology chunk must not be an error");

    let event_id = Uuid::new_v4();
    harness
        .api_v1()
        .post_events()
        .with_body(Json(&json!({
            "id": event_id,
            "type": "gts.cf.core.events.event.v1~x.eb.t1.foo.v1~",
            "subject_tenant": tenant_id,
            "source": "test-delivers_a_published_event_on_its_head_change",
            "subject": "s1",
            "subject_type": "gts.x.eb.t1.subject.v1~",
            "occurred_at": chrono::Utc::now().to_rfc3339(),
        })))
        .send()
        .await
        .assert_status(202);

    let event_chunk = tokio::time::timeout(std::time::Duration::from_secs(3), stream.next())
        .await
        .expect("the head change must deliver the event within 3s, not wait for a heartbeat")
        .expect("stream must not end before the event frame")
        .expect("event chunk must not be an error");
    let text = String::from_utf8_lossy(&event_chunk).into_owned();
    let json_start = text
        .find("\r\n\r\n")
        .expect("frame must have a header/body separator")
        + 4;
    let json_body = text[json_start..].trim_end_matches("\r\n");
    let frame: serde_json::Value =
        serde_json::from_str(json_body).expect("frame body must be valid JSON");
    assert_eq!(frame["kind"], "event");
    assert_eq!(frame["payload"]["id"], event_id.to_string());
    assert_eq!(
        frame["payload"]["type"],
        "gts.cf.core.events.event.v1~x.eb.t1.foo.v1~"
    );
    assert_eq!(
        frame["payload"].get("topic"),
        None,
        "the payload names no topic: a consumer knows it from the event's type"
    );
    assert_eq!(frame["payload"]["subject_tenant"], tenant_id.to_string());
    assert_eq!(frame["payload"]["subject"], "s1");

    // The head reached the loader through the backend's watch, not only a
    // blind tail read.
    let partition = harness
        .topics()
        .get(&PartitionKey::new(
            GtsInstanceId::try_new("gts.cf.core.events.topic.v1~x.eb.t1.topic.v1").unwrap(),
            0,
        ))
        .expect("the streamed partition is live");
    tokio::time::timeout(Duration::from_secs(2), async {
        while partition.known_head() != Some(Sequence::assigned(1)) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the watch reports head 1 within 2s");
}

#[tokio::test]
async fn sse_events_returns_404_for_unknown_subscription() {
    let harness = EventBrokerHarness::builder().build().await;
    let missing_id = Uuid::new_v4();

    let resp = harness
        .api_v1()
        .get_events_sse(&missing_id.to_string())
        .send()
        .await;

    resp.assert_status(404);
    assert_eq!(
        resp.json(),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.not_found.v1~",
            "title": "Not Found",
            "status": 404,
            "detail": format!("subscription '{missing_id}' does not exist"),
            "instance": "/event-broker/v1/events:sse",
            "context": {
                "resource_name": missing_id.to_string(),
                "resource_type": "gts.cf.core.events.subscription.v1~",
            },
        })
    );
}

/// Bounds a refused open: an open that is not refused never ends, and the
/// request helper collects the whole body.
const REFUSAL_BOUND: Duration = Duration::from_secs(10);

/// A harness whose REST caller is a subject of `0x3522`, and a subscription
/// another subject of that tenant joined and seeded in process, so only the
/// caller decides whether its stream opens. Returns the harness and the
/// subscription id.
async fn harness_with_a_seeded_subscription_joined_by_another_principal()
-> (EventBrokerHarness, Uuid) {
    let tenant = Uuid::from_u128(0x3522);
    let topic = GtsInstanceId::try_new("gts.cf.core.events.topic.v1~x.eb.t1.topic.v1").unwrap();
    let harness = EventBrokerHarness::builder()
        .with_type_registry(StaticTypesRegistry::of(json!([
            { "id": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1", "partitions": 1 },
        ])))
        .with_security_context(
            toolkit_security::SecurityContext::builder()
                .subject_id(Uuid::from_u128(0x3523))
                .subject_tenant_id(tenant)
                .build()
                .unwrap(),
        )
        .build()
        .await;
    let joiner = toolkit_security::SecurityContext::builder()
        .subject_id(Uuid::from_u128(0x3521))
        .subject_tenant_id(tenant)
        .build()
        .unwrap();
    let group = harness
        .delivery()
        .create_consumer_group(
            &joiner,
            crate::domain::model::ConsumerGroupCreateInput {
                client_agent: Some("joiner".to_owned()),
                description: None,
            },
        )
        .await
        .expect("the group is created")
        .id;
    let id = harness
        .delivery()
        .join(
            &joiner,
            crate::domain::delivery::JoinRequest {
                consumer_group: group,
                client_agent: "joiner".to_owned(),
                interests: vec![crate::domain::model::Interest {
                    topic: topic.clone(),
                    subject_tenant: tenant,
                    ownership: crate::domain::model::OwnershipFilter::EntireTenant,
                    barrier_mode: crate::domain::model::BarrierMode::Respect,
                    types: vec![
                        gts::GtsIdPattern::try_new("gts.cf.core.events.event.v1~x.eb.t1.foo.v1~")
                            .unwrap(),
                    ],
                    subject_types: Vec::new(),
                    filter: None,
                }],
                session_timeout: Duration::from_secs(30),
            },
        )
        .await
        .expect("the JOIN is allowed")
        .subscription
        .id;
    harness
        .delivery()
        .seek(
            &joiner,
            id,
            1,
            vec![crate::domain::delivery::SeekTarget {
                topic,
                partition: 0,
                value: crate::domain::delivery::Position::Earliest,
            }],
        )
        .await
        .expect("the joiner's seek is allowed");
    (harness, id)
}

#[tokio::test]
async fn stream_events_by_another_principal_of_the_tenant_returns_403_subscription_not_owned() {
    let (harness, id) = harness_with_a_seeded_subscription_joined_by_another_principal().await;

    let resp = tokio::time::timeout(
        REFUSAL_BOUND,
        harness.api_v1().get_events_stream(&id.to_string()).send(),
    )
    .await
    .expect("the open is refused within the bound");

    resp.assert_status(403);
    assert_eq!(
        resp.json(),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
            "title": "Permission Denied",
            "status": 403,
            "detail": "You do not have permission to perform this operation",
            "instance": "/event-broker/v1/events:stream",
            "context": {
                "reason": format!("subscription '{id}' was joined by another principal"),
                "resource_type": "gts.cf.core.events.subscription.v1~",
            },
        })
    );
    assert_eq!(harness.leases().held_count(), 0);
}

#[tokio::test]
async fn sse_events_by_another_principal_of_the_tenant_returns_403_subscription_not_owned() {
    let (harness, id) = harness_with_a_seeded_subscription_joined_by_another_principal().await;

    let resp = tokio::time::timeout(
        REFUSAL_BOUND,
        harness.api_v1().get_events_sse(&id.to_string()).send(),
    )
    .await
    .expect("the open is refused within the bound");

    resp.assert_status(403);
    assert_eq!(
        resp.json(),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.permission_denied.v1~",
            "title": "Permission Denied",
            "status": 403,
            "detail": "You do not have permission to perform this operation",
            "instance": "/event-broker/v1/events:sse",
            "context": {
                "reason": format!("subscription '{id}' was joined by another principal"),
                "resource_type": "gts.cf.core.events.subscription.v1~",
            },
        })
    );
    assert_eq!(harness.leases().held_count(), 0);
}

#[tokio::test]
async fn sse_events_happy_path_opens_a_text_event_stream() {
    let harness = EventBrokerHarness::builder()
        .with_type_registry(StaticTypesRegistry::of(json!([
            { "id": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1", "partitions": 1 },
        ])))
        .build()
        .await;
    let group = harness.api_v1().post_consumer_groups().send().await.json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = harness
        .api_v1()
        .post_subscriptions()
        .with_body(Json(&json!({
            "consumer_group": group,
            "client_agent": "a",
            "interests": [{
                "topic": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1",
                "subject_tenant": Uuid::new_v4(), "ownership_filter": "entire_tenant",
                "types": ["gts.cf.core.events.event.v1~x.eb.t1.foo.v1~"],
            }],
        })))
        .send()
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    harness
        .api_v1()
        .post_subscription_seek(&id)
        .with_body(Json(&json!({
            "topology_version": 1, "positions": { ("gts.cf.core.events.topic.v1~x.eb.t1.topic.v1"): [{ "partition": 0, "value": "earliest" }] }
        })))
        .send()
        .await
        .assert_status(200);

    let request = Request::builder()
        .method("GET")
        .uri(format!("/event-broker/v1/events:sse?subscription={id}"))
        .body(Body::empty())
        .expect("request must build");
    let response = harness
        .router()
        .clone()
        .oneshot(request)
        .await
        .expect("the service itself must not error");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .map(|v| v.to_str().unwrap()),
        Some("text/event-stream")
    );

    let mut stream = response.into_body().into_data_stream();
    let first_chunk = tokio::time::timeout(std::time::Duration::from_secs(2), stream.next())
        .await
        .expect("must receive the first event within 2s")
        .expect("stream must not end before the first event")
        .expect("first chunk must not be an error");
    let text = String::from_utf8_lossy(&first_chunk).into_owned();
    assert_eq!(
        text,
        "event: topology\ndata: {\"kind\":\"topology\",\"topology_version\":1,\"assigned\":\
         [{\"topic\":\"gts.cf.core.events.topic.v1~x.eb.t1.topic.v1\",\"partition\":0,\"offset\":0,\
         \"last_examined\":0}]}\n\n"
    );
}

/// Joins a fresh group to the one-partition topic and seeks it to earliest, so
/// the returned subscription id opens a stream.
async fn seeded_subscription(harness: &EventBrokerHarness) -> String {
    let group = harness.api_v1().post_consumer_groups().send().await.json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let id = harness
        .api_v1()
        .post_subscriptions()
        .with_body(Json(&json!({
            "consumer_group": group,
            "client_agent": "a",
            "interests": [{
                "topic": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1",
                "subject_tenant": Uuid::new_v4(), "ownership_filter": "entire_tenant",
                "types": ["gts.cf.core.events.event.v1~x.eb.t1.foo.v1~"],
            }],
        })))
        .send()
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    harness
        .api_v1()
        .post_subscription_seek(&id)
        .with_body(Json(&json!({
            "topology_version": 1, "positions": { ("gts.cf.core.events.topic.v1~x.eb.t1.topic.v1"): [{ "partition": 0, "value": "earliest" }] }
        })))
        .send()
        .await
        .assert_status(200);
    id
}

/// The stream query parameter is `subscription`: an openable subscription named
/// under `subscription_id` is refused with `400` (not ignored, not opened) and
/// takes no lease; the same id under `subscription` opens.
#[tokio::test]
async fn stream_events_refuses_the_subscription_id_query_and_opens_under_subscription() {
    let harness = EventBrokerHarness::builder()
        .with_type_registry(StaticTypesRegistry::of(json!([
            { "id": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1", "partitions": 1 },
        ])))
        .build()
        .await;
    let id = seeded_subscription(&harness).await;

    let refused = RequestCase::new(&harness, Method::GET, "/event-broker/v1/events:stream")
        .with_query("subscription_id", id.as_str())
        .send()
        .await;

    refused.assert_status(400);
    assert_eq!(
        refused.json(),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
            "title": "Invalid Argument",
            "status": 400,
            "detail": "InvalidQuery: unknown field `subscription_id`, expected `subscription`",
            "instance": "/event-broker/v1/events:stream",
            "context": {
                "format": "InvalidQuery: unknown field `subscription_id`, expected `subscription`",
                "resource_type": "gts.cf.core.events.request.v1~",
            },
        })
    );
    assert_eq!(harness.leases().held_count(), 0);

    let request = Request::builder()
        .method("GET")
        .uri(format!("/event-broker/v1/events:stream?subscription={id}"))
        .body(Body::empty())
        .expect("request must build");
    let response = harness
        .router()
        .clone()
        .oneshot(request)
        .await
        .expect("the service itself must not error");
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        content_type.starts_with("multipart/mixed; boundary="),
        "expected a multipart stream, got content type '{content_type}'"
    );
}

/// As `stream_events_refuses_the_subscription_id_query_and_opens_under_subscription`,
/// for `:sse`.
#[tokio::test]
async fn sse_events_refuses_the_subscription_id_query_and_opens_under_subscription() {
    let harness = EventBrokerHarness::builder()
        .with_type_registry(StaticTypesRegistry::of(json!([
            { "id": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1", "partitions": 1 },
        ])))
        .build()
        .await;
    let id = seeded_subscription(&harness).await;

    let refused = RequestCase::new(&harness, Method::GET, "/event-broker/v1/events:sse")
        .with_query("subscription_id", id.as_str())
        .send()
        .await;

    refused.assert_status(400);
    assert_eq!(
        refused.json(),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
            "title": "Invalid Argument",
            "status": 400,
            "detail": "InvalidQuery: unknown field `subscription_id`, expected `subscription`",
            "instance": "/event-broker/v1/events:sse",
            "context": {
                "format": "InvalidQuery: unknown field `subscription_id`, expected `subscription`",
                "resource_type": "gts.cf.core.events.request.v1~",
            },
        })
    );
    assert_eq!(harness.leases().held_count(), 0);

    let request = Request::builder()
        .method("GET")
        .uri(format!("/event-broker/v1/events:sse?subscription={id}"))
        .body(Body::empty())
        .expect("request must build");
    let response = harness
        .router()
        .clone()
        .oneshot(request)
        .await
        .expect("the service itself must not error");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("content-type")
            .map(|v| v.to_str().unwrap()),
        Some("text/event-stream")
    );
}

// scenario: consumer/stream/1.07-guardrail-stream-accept-json-rejected.md
#[tokio::test]
async fn stream_events_returns_406_when_accept_is_application_json() {
    let harness = EventBrokerHarness::builder().build().await;

    let resp = harness
        .api_v1()
        .get_events_stream("00000000-0000-0000-0000-000000000000")
        .with_header(
            axum::http::header::ACCEPT,
            HeaderValue::from_static("application/json"),
        )
        .send()
        .await;

    resp.assert_status(406);
    assert_eq!(
        resp.json(),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
            "title": "Invalid Argument",
            "status": 406,
            "detail": "this endpoint serves multipart/mixed only",
            "instance": "/event-broker/v1/events:stream",
            "context": {
                "format": "this endpoint serves multipart/mixed only",
                "resource_type": "gts.cf.core.events.request.v1~",
            },
        })
    );
}

// scenario: consumer/stream/1.08-guardrail-sse-from-stream-endpoint.md
#[tokio::test]
async fn stream_events_returns_406_when_accept_is_text_event_stream() {
    let harness = EventBrokerHarness::builder().build().await;

    let resp = harness
        .api_v1()
        .get_events_stream("00000000-0000-0000-0000-000000000000")
        .with_header(
            axum::http::header::ACCEPT,
            HeaderValue::from_static("text/event-stream"),
        )
        .send()
        .await;

    resp.assert_status(406);
    assert_eq!(
        resp.json(),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
            "title": "Invalid Argument",
            "status": 406,
            "detail": "SSE is served only at /v1/events:sse; this endpoint serves multipart/mixed",
            "instance": "/event-broker/v1/events:stream",
            "context": {
                "format": "SSE is served only at /v1/events:sse; this endpoint serves multipart/mixed",
                "resource_type": "gts.cf.core.events.request.v1~",
            },
        })
    );
}

/// Open a stream for `sub_a`, then JOIN `sub_b` into the same group.
/// The coordinator must push a `Frame::Topology` into `sub_a`'s open stream.
#[tokio::test]
async fn second_join_pushes_topology_frame_to_existing_stream() {
    let harness = EventBrokerHarness::builder()
        .with_type_registry(StaticTypesRegistry::of(json!([
            { "id": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1", "partitions": 4 },
        ])))
        .build()
        .await;
    let group = harness.api_v1().post_consumer_groups().send().await.json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let tenant_id = Uuid::new_v4();

    // sub_a JOINs and gets all 4 partitions.
    let id_a = harness
        .api_v1()
        .post_subscriptions()
        .with_body(Json(&json!({
            "consumer_group": group,
            "client_agent": "a",
            "interests": [{
                "topic": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1",
                "subject_tenant": tenant_id, "ownership_filter": "entire_tenant",
                "types": ["gts.cf.core.events.event.v1~x.eb.t1.foo.v1~"],
            }],
        })))
        .send()
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    harness
        .api_v1()
        .post_subscription_seek(&id_a)
        .with_body(Json(&json!({
            "topology_version": 1, "positions": {
                "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1": [
                    { "partition": 0, "value": "earliest" },
                    { "partition": 1, "value": "earliest" },
                    { "partition": 2, "value": "earliest" },
                    { "partition": 3, "value": "earliest" },
                ]
            }
        })))
        .send()
        .await
        .assert_status(200);

    // Open sub_a's stream; consume the initial topology frame.
    let req_a = Request::builder()
        .method("GET")
        .uri(format!(
            "/event-broker/v1/events:stream?subscription={id_a}"
        ))
        .body(Body::empty())
        .unwrap();
    let resp_a = harness.router().clone().oneshot(req_a).await.unwrap();
    assert_eq!(resp_a.status(), StatusCode::OK);
    let mut stream_a = resp_a.into_body().into_data_stream();
    tokio::time::timeout(std::time::Duration::from_secs(2), stream_a.next())
        .await
        .expect("initial topology must arrive within 2s")
        .expect("stream must not end")
        .expect("chunk must be ok");

    // sub_b JOINs the same group — coordinator must push a topology frame to sub_a.
    harness
        .api_v1()
        .post_subscriptions()
        .with_body(Json(&json!({
            "consumer_group": group,
            "client_agent": "b",
            "interests": [{
                "topic": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1",
                "subject_tenant": tenant_id, "ownership_filter": "entire_tenant",
                "types": ["gts.cf.core.events.event.v1~x.eb.t1.foo.v1~"],
            }],
        })))
        .send()
        .await
        .assert_status(201);

    let rebalance_chunk = tokio::time::timeout(std::time::Duration::from_secs(2), stream_a.next())
        .await
        .expect("rebalance topology must arrive within 2s")
        .expect("stream must not end")
        .expect("chunk must be ok");
    let text = String::from_utf8_lossy(&rebalance_chunk);
    assert!(
        text.contains("\"kind\":\"topology\""),
        "expected topology frame, got: {text}"
    );
    assert!(
        text.contains("\"topology_version\":2"),
        "expected version 2, got: {text}"
    );
}

/// `sub_a` streams, `sub_b` JOINs and streams, `sub_a` LEAVEs.
/// The coordinator must push a Terminal control frame into `sub_b`'s open stream.
#[tokio::test]
async fn leave_pushes_terminal_frame_to_surviving_stream() {
    let harness = EventBrokerHarness::builder()
        .with_type_registry(StaticTypesRegistry::of(json!([
            { "id": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1", "partitions": 4 },
        ])))
        .build()
        .await;
    let group = harness.api_v1().post_consumer_groups().send().await.json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let tenant_id = Uuid::new_v4();

    let join_sub = |client_agent: &'static str| {
        let harness = &harness;
        let group = group.clone();
        async move {
            harness
                .api_v1()
                .post_subscriptions()
                .with_body(Json(&json!({
                    "consumer_group": group,
                    "client_agent": client_agent,
                    "interests": [{
                        "topic": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1",
                        "subject_tenant": tenant_id, "ownership_filter": "entire_tenant",
                        "types": ["gts.cf.core.events.event.v1~x.eb.t1.foo.v1~"],
                    }],
                })))
                .send()
                .await
                .json()["id"]
                .as_str()
                .unwrap()
                .to_owned()
        }
    };

    let id_a = join_sub("a").await;
    let id_b = join_sub("b").await;

    // Seek both - each seeds only the partitions in its CURRENT assignment
    // (A's shrank from all four to two when B joined and rebalanced), echoing
    // the current topology_version (2 after both joins) so the seek fence
    // passes. Seeking a partition it no longer owns would be `partition_not_
    // assigned`; an out-of-date version would be `topology_version_mismatch`.
    for id in [&id_a, &id_b] {
        let sub = harness.api_v1().get_subscription(id).send().await.json();
        let parts: Vec<u32> = sub["assigned"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| u32::try_from(a["partition"].as_u64().unwrap()).unwrap())
            .collect();
        harness
            .api_v1()
            .post_subscription_seek(id)
            .with_body(Json(&json!({
                "topology_version": 2, "positions": {
                    "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1": parts.iter().map(|&p| json!({
                        "partition": p,
                        "value": "earliest",
                    })).collect::<Vec<_>>()
                }
            })))
            .send()
            .await
            .assert_status(200);
    }

    // Open sub_b's stream; drain the initial topology frame.
    let req_b = Request::builder()
        .method("GET")
        .uri(format!(
            "/event-broker/v1/events:stream?subscription={id_b}"
        ))
        .body(Body::empty())
        .unwrap();
    let resp_b = harness.router().clone().oneshot(req_b).await.unwrap();
    assert_eq!(resp_b.status(), StatusCode::OK);
    let mut stream_b = resp_b.into_body().into_data_stream();
    tokio::time::timeout(std::time::Duration::from_secs(2), stream_b.next())
        .await
        .expect("initial topology must arrive within 2s")
        .expect("stream must not end")
        .expect("chunk must be ok");

    // sub_a LEAVEs — coordinator must push Terminal to sub_b.
    harness
        .api_v1()
        .delete_subscription(&id_a)
        .send()
        .await
        .assert_status(204);

    let terminal_chunk = tokio::time::timeout(std::time::Duration::from_secs(2), stream_b.next())
        .await
        .expect("terminal frame must arrive within 2s")
        .expect("stream must not end")
        .expect("chunk must be ok");
    let text = String::from_utf8_lossy(&terminal_chunk);
    assert!(
        text.contains("\"kind\":\"control\""),
        "expected control frame, got: {text}"
    );
    assert!(
        text.contains("\"code\":\"terminal\""),
        "expected terminal code, got: {text}"
    );
}

// Symmetric to 1.08: multipart/mixed on :sse is rejected in favour of :stream.
#[tokio::test]
async fn sse_events_returns_406_when_accept_is_multipart_mixed() {
    let harness = EventBrokerHarness::builder().build().await;

    let resp = harness
        .api_v1()
        .get_events_sse("00000000-0000-0000-0000-000000000000")
        .with_header(
            axum::http::header::ACCEPT,
            HeaderValue::from_static("multipart/mixed"),
        )
        .send()
        .await;

    resp.assert_status(406);
    assert_eq!(
        resp.json(),
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
            "title": "Invalid Argument",
            "status": 406,
            "detail": "multipart/mixed is served only at /v1/events:stream; this endpoint serves text/event-stream",
            "instance": "/event-broker/v1/events:sse",
            "context": {
                "format": "multipart/mixed is served only at /v1/events:stream; this endpoint serves text/event-stream",
                "resource_type": "gts.cf.core.events.request.v1~",
            },
        })
    );
}

/// A stream delivers only what its interests match.
///
/// This asserts a *behaviour change*, not a regression guard: the pre-change
/// loop applied no filter at all, so a subscription received every event on its
/// assigned partitions regardless of type - and, since a partition's sequence
/// space is shared, regardless of tenant.
///
/// Both events go to the same partition, so the non-matching one is genuinely
/// read and rejected rather than never seen: the reader's frontier crosses it.
#[tokio::test]
async fn a_stream_delivers_only_events_matching_its_interests() {
    const TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~x.eb.t1.topic.v1");
    const WANTED: &str = gts_id!("gts.cf.core.events.event.v1~x.eb.t1.foo.v1~");
    const UNWANTED: &str = gts_id!("gts.cf.core.events.event.v1~x.eb.t1.bar.v1~");

    let harness = EventBrokerHarness::builder()
        .with_type_registry(StaticTypesRegistry::of(json!([
            { "id": TOPIC, "partitions": 1 },
            {
                "id": WANTED,
                "topic": TOPIC,
                "allowed_subject_types": ["gts.x.eb.t1.subject.v1~"],
            },
            {
                "id": UNWANTED,
                "topic": TOPIC,
                "allowed_subject_types": ["gts.x.eb.t1.subject.v1~"],
            },
        ])))
        .build()
        .await;
    let group = harness.api_v1().post_consumer_groups().send().await.json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let tenant_id = Uuid::new_v4();
    let id = harness
        .api_v1()
        .post_subscriptions()
        .with_body(Json(&json!({
            "consumer_group": group,
            "client_agent": "a",
            "interests": [{
                "topic": TOPIC,
                "subject_tenant": tenant_id, "ownership_filter": "entire_tenant",
                // Only one of the two registered types.
                "types": [WANTED],
            }],
        })))
        .send()
        .await
        .json()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    harness
        .api_v1()
        .post_subscription_seek(&id)
        .with_body(Json(&json!({
            "topology_version": 1, "positions": { (TOPIC): [{ "partition": 0, "value": "earliest" }] }
        })))
        .send()
        .await
        .assert_status(200);

    // Unwanted first, so a filter that leaked would deliver it first and the
    // assertion below would catch the leak rather than the ordering.
    for (kind, subject) in [(UNWANTED, "s-unwanted"), (WANTED, "s-wanted")] {
        harness
            .api_v1()
            .post_events()
            .with_body(Json(&json!({
                "id": Uuid::new_v4(),
                "type": kind,
                "subject_tenant": tenant_id,
                "source": "test-a_stream_delivers_only_events_matching_its_interests",
                "subject": subject,
                "subject_type": "gts.x.eb.t1.subject.v1~",
                "occurred_at": chrono::Utc::now().to_rfc3339(),
            })))
            .send()
            .await
            .assert_status(202);
    }

    let request = Request::builder()
        .method("GET")
        .uri(format!("/event-broker/v1/events:stream?subscription={id}"))
        .body(Body::empty())
        .expect("request must build");
    let response = harness
        .router()
        .clone()
        .oneshot(request)
        .await
        .expect("the service itself must not error");
    assert_eq!(response.status(), StatusCode::OK);
    let mut stream = response.into_body().into_data_stream();

    // Read frames until the wanted event arrives, asserting no `event` frame
    // before it carries the unwanted type.
    let mut delivered_types: Vec<String> = Vec::new();
    for _ in 0..12 {
        let Ok(Some(Ok(chunk))) =
            tokio::time::timeout(std::time::Duration::from_secs(3), stream.next()).await
        else {
            break;
        };
        let text = String::from_utf8_lossy(&chunk).into_owned();
        for part in text.split("\r\n\r\n").skip(1) {
            let body = part.trim_end_matches("\r\n");
            let Ok(frame) = serde_json::from_str::<serde_json::Value>(body) else {
                continue;
            };
            if frame["kind"] == "event" {
                delivered_types.push(frame["payload"]["type"].as_str().unwrap_or("?").to_owned());
            }
        }
        if delivered_types.iter().any(|t| t == WANTED) {
            break;
        }
    }

    assert_eq!(
        delivered_types,
        vec![WANTED.to_owned()],
        "only the matching type may be delivered; the unwanted event shares the \
         partition, so it was read and must have been rejected by the filter"
    );
}
