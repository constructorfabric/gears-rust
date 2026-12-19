//! Status-to-outcome mapping and the `Prefer` header of the single and batch publish
//! calls, and the refusals a publish makes before it sends anything, against a loopback
//! server. Also the mapping of a subscription interest to and from its wire body, of a
//! JOIN request's `session_timeout` to its wire value, and of a JOIN answer's
//! `unmatched_types` into the assignment.

use super::*;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use serde_json::json;
use toolkit_auth::{
    ClientCredentials, OAuthClientConfig, SecretString, TokenEndpoint, TokenProvider,
};
use toolkit_http::HttpClientConfig;

use crate::api::{Ack, WireFrame};
use crate::gts::EventV1;

/// Serves `router` on an ephemeral loopback port; the client's base URL.
async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback");
    let addr = listener.local_addr().expect("resolve the bound address");
    tokio::spawn(async move {
        axum::serve(listener, router).await.expect("serve");
    });
    format!("http://{addr}")
}

/// The `Prefer` header of each publish request a [`publish_server`] received, in order.
type SeenPrefer = Arc<Mutex<Vec<Option<String>>>>;

/// Serves the single and batch publish routes. The n-th request is answered with
/// `statuses[n]`, the last status once they run out; each request's `Prefer` header is
/// recorded.
async fn publish_server(statuses: Vec<StatusCode>) -> (String, SeenPrefer) {
    let seen: SeenPrefer = Arc::default();
    let recorder = Arc::clone(&seen);
    let handler = move |headers: HeaderMap| {
        let recorder = Arc::clone(&recorder);
        let statuses = statuses.clone();
        async move {
            let mut seen = recorder.lock().expect("the recorder lock");
            let status = statuses[seen.len().min(statuses.len() - 1)];
            seen.push(
                headers
                    .get("prefer")
                    .map(|value| value.to_str().expect("an ASCII header").to_owned()),
            );
            status
        }
    };
    let base_url = serve(
        Router::new()
            .route("/event-broker/v1/events", post(handler.clone()))
            .route("/event-broker/v1/events:batch", post(handler)),
    )
    .await;
    (base_url, seen)
}

/// Serves the single and batch publish routes, answers `202` and records each request's JSON
/// body, in order.
async fn body_server() -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
    let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
    let recorder = Arc::clone(&seen);
    let handler = move |axum::Json(body): axum::Json<serde_json::Value>| {
        let recorder = Arc::clone(&recorder);
        async move {
            recorder.lock().expect("the recorder lock").push(body);
            StatusCode::ACCEPTED
        }
    };
    let base_url = serve(
        Router::new()
            .route("/event-broker/v1/events", post(handler.clone()))
            .route("/event-broker/v1/events:batch", post(handler)),
    )
    .await;
    (base_url, seen)
}

fn seen(prefer: &SeenPrefer) -> Vec<Option<String>> {
    prefer.lock().expect("the recorder lock").clone()
}

/// A publishable event read from its JSON body: no stamped member, no `meta`.
fn published_body() -> serde_json::Value {
    json!({
        "id": "0190f1a2-0000-7000-8000-000000000c01",
        "type": "gts.cf.core.events.event.v1~x.eb.sdk.placed.v1~",
        "subject_tenant": "0190f1a2-0000-7000-a000-000000000c01",
        "source": "sdk-test",
        "subject": "order-1",
        "subject_type": "gts.x.eb.sdk.order.v1~",
        "occurred_at": "2026-10-01T12:00:00Z",
        "data": null,
    })
}

fn event_from(body: serde_json::Value) -> EventV1 {
    serde_json::from_value(body).expect("a well-formed event body")
}

fn publishable() -> EventV1 {
    event_from(published_body())
}

#[tokio::test]
async fn a_publish_body_carries_every_member_of_the_event() {
    let (base_url, bodies) = body_server().await;
    let broker = RestBroker::new(base_url).expect("build the client");
    let full_body = json!({
        "id": "0190f1a2-0000-7000-8000-000000000c11",
        "type": "gts.cf.core.events.event.v1~x.eb.sdk.placed.v1~",
        "subject_tenant": "0190f1a2-0000-7000-a000-000000000c01",
        "source": "sdk-test",
        "subject": "order-1",
        "subject_type": "gts.x.eb.sdk.order.v1~",
        "occurred_at": "2026-10-01T12:00:00Z",
        "trace_parent": "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01",
        "data": { "order_id": "o-1", "total_cents": 4299 },
        "meta": {
            "version": 1,
            "producer": "0190f1a2-0000-7000-8000-0000000000aa",
            "previous": 4,
            "sequence": 5
        }
    });
    let full = event_from(full_body.clone());
    let bare = publishable();

    broker
        .publish(&SecurityContext::anonymous(), &full, Ack::Accepted)
        .await
        .expect("a 202 is a success");
    broker
        .publish_batch(&SecurityContext::anonymous(), &[full, bare], Ack::Accepted)
        .await
        .expect("a 202 is a success");

    // `data`, `trace_parent` and `meta` are left out of the body when the event has none.
    let bare_body = json!({
        "id": "0190f1a2-0000-7000-8000-000000000c01",
        "type": "gts.cf.core.events.event.v1~x.eb.sdk.placed.v1~",
        "subject_tenant": "0190f1a2-0000-7000-a000-000000000c01",
        "source": "sdk-test",
        "subject": "order-1",
        "subject_type": "gts.x.eb.sdk.order.v1~",
        "occurred_at": "2026-10-01T12:00:00Z",
    });
    let seen = bodies.lock().expect("the recorder lock").clone();
    assert_eq!(
        seen,
        vec![
            full_body.clone(),
            json!({ "events": [full_body, bare_body] }),
        ]
    );
}

#[tokio::test]
async fn an_all_duplicate_batch_is_reported_as_duplicate() {
    let base_url = serve(Router::new().route(
        "/event-broker/v1/events:batch",
        post(|| async { StatusCode::OK }),
    ))
    .await;
    let broker = RestBroker::new(base_url).expect("build the client");

    let outcome = broker
        .publish_batch(
            &SecurityContext::anonymous(),
            &[publishable()],
            Ack::Accepted,
        )
        .await
        .expect("a 200 is a success");

    assert_eq!(outcome, IngestOutcome::Duplicate);
}

#[tokio::test]
async fn a_single_publish_answered_200_is_reported_as_duplicate() {
    let base_url =
        serve(Router::new().route("/event-broker/v1/events", post(|| async { StatusCode::OK })))
            .await;
    let broker = RestBroker::new(base_url).expect("build the client");
    let event = publishable();

    let accepted = broker
        .publish(&SecurityContext::anonymous(), &event, Ack::Accepted)
        .await
        .expect("a 200 is a success");
    let persisted = broker
        .publish(
            &SecurityContext::anonymous(),
            &event,
            Ack::Persisted {
                within: Duration::from_secs(5),
            },
        )
        .await
        .expect("a 200 is a success");

    assert_eq!(
        (accepted, persisted),
        (IngestOutcome::Duplicate, IngestOutcome::Duplicate)
    );
}

#[tokio::test]
async fn a_persisted_publish_asks_for_whole_seconds_between_1_and_the_client_sync_wait() {
    let (base_url, prefer) = publish_server(vec![StatusCode::CREATED]).await;
    let broker = RestBroker::new(base_url).expect("build the client");

    let mut outcomes = Vec::new();
    for within in [
        Duration::from_millis(1_200),
        Duration::ZERO,
        Duration::from_secs(60),
        Duration::MAX,
    ] {
        outcomes.push(
            broker
                .publish(
                    &SecurityContext::anonymous(),
                    &publishable(),
                    Ack::Persisted { within },
                )
                .await
                .expect("a 201 is a success"),
        );
    }

    assert_eq!(
        seen(&prefer),
        vec![
            Some("wait=2".to_owned()),
            Some("wait=1".to_owned()),
            Some("wait=30".to_owned()),
            Some("wait=30".to_owned()),
        ]
    );
    assert_eq!(outcomes, vec![IngestOutcome::Persisted; 4]);
}

#[tokio::test]
async fn a_persisted_batch_asks_the_broker_to_wait_and_reports_its_status() {
    let (base_url, prefer) = publish_server(vec![
        StatusCode::CREATED,
        StatusCode::ACCEPTED,
        StatusCode::OK,
    ])
    .await;
    let broker = RestBroker::new(base_url).expect("build the client");

    let mut outcomes = Vec::new();
    for _ in 0..3 {
        outcomes.push(
            broker
                .publish_batch(
                    &SecurityContext::anonymous(),
                    &[publishable()],
                    Ack::Persisted {
                        within: Duration::from_secs(60),
                    },
                )
                .await
                .expect("a 2xx is a success"),
        );
    }

    assert_eq!(seen(&prefer), vec![Some("wait=30".to_owned()); 3]);
    assert_eq!(
        outcomes,
        vec![
            IngestOutcome::Persisted,
            IngestOutcome::Accepted,
            IngestOutcome::Duplicate,
        ]
    );
}

#[tokio::test]
async fn an_accepted_publish_sends_no_prefer_header() {
    let (base_url, prefer) = publish_server(vec![StatusCode::ACCEPTED]).await;
    let broker = RestBroker::new(base_url).expect("build the client");
    let ctx = SecurityContext::anonymous();

    let single = broker
        .publish(&ctx, &publishable(), Ack::Accepted)
        .await
        .expect("a 202 is a success");
    let batch = broker
        .publish_batch(&ctx, &[publishable()], Ack::Accepted)
        .await
        .expect("a 202 is a success");

    assert_eq!(seen(&prefer), vec![None, None]);
    assert_eq!(
        (single, batch),
        (IngestOutcome::Accepted, IngestOutcome::Accepted)
    );
}

#[tokio::test]
async fn a_stamped_or_sourceless_event_is_refused_before_any_request() {
    let (base_url, prefer) = publish_server(vec![StatusCode::ACCEPTED]).await;
    let broker = RestBroker::new(base_url).expect("build the client");
    let ctx = SecurityContext::anonymous();
    let with = |member: &str, value: serde_json::Value| {
        let mut body = published_body();
        body[member] = value;
        event_from(body)
    };
    let mut sourceless = published_body();
    sourceless
        .as_object_mut()
        .expect("an object body")
        .remove("source");
    let cases = [
        (
            with("partition", json!(3)),
            "partition",
            "broker-stamped and read-only on publish",
        ),
        (
            with("sequence", json!(42)),
            "sequence",
            "broker-stamped and read-only on publish",
        ),
        (
            with("sequence_time", json!("2026-10-01T12:00:01Z")),
            "sequence_time",
            "broker-stamped and read-only on publish",
        ),
        (event_from(sourceless), "source", "required"),
    ];

    for (event, expected_field, expected_detail) in cases {
        let single = broker.publish(&ctx, &event, Ack::Accepted).await;
        let Err(EventBrokerError::InvalidEventField { field, detail }) = single else {
            panic!("expected an `InvalidEventField` refusal, got {single:?}");
        };
        assert_eq!((field, detail.as_str()), (expected_field, expected_detail));

        let batch = broker
            .publish_batch(&ctx, &[publishable(), event], Ack::Accepted)
            .await;
        let Err(EventBrokerError::InvalidEventField { field, detail }) = batch else {
            panic!("expected an `InvalidEventField` refusal, got {batch:?}");
        };
        assert_eq!((field, detail.as_str()), (expected_field, expected_detail));
    }

    assert_eq!(
        seen(&prefer),
        Vec::<Option<String>>::new(),
        "no request was sent"
    );
}

#[tokio::test]
async fn a_meta_version_past_the_wire_range_is_refused_before_any_request() {
    let (base_url, prefer) = publish_server(vec![StatusCode::ACCEPTED]).await;
    let broker = RestBroker::new(base_url).expect("build the client");
    let ctx = SecurityContext::anonymous();
    let mut body = published_body();
    body["meta"] = json!({
        "version": 3_000_000_000_u32,
        "producer": "0190f1a2-0000-7000-b000-000000000c01",
        "previous": 4,
        "sequence": 5,
    });
    let event = event_from(body);

    let single = broker.publish(&ctx, &event, Ack::Accepted).await;
    let Err(EventBrokerError::InvalidEventField { field, detail }) = single else {
        panic!("expected an `InvalidEventField` refusal, got {single:?}");
    };
    assert_eq!((field, detail.as_str()), ("meta", "version out of range"));

    let batch = broker.publish_batch(&ctx, &[event], Ack::Accepted).await;
    let Err(EventBrokerError::InvalidEventField { field, detail }) = batch else {
        panic!("expected an `InvalidEventField` refusal, got {batch:?}");
    };
    assert_eq!((field, detail.as_str()), ("meta", "version out of range"));

    assert_eq!(
        seen(&prefer),
        Vec::<Option<String>>::new(),
        "no request was sent"
    );
}

/// The broker refuses a nil tenant with 400 `InvalidTenant`, so the client refuses the
/// event before it sends anything, for the single and the batch call alike.
#[tokio::test]
async fn a_nil_tenant_event_is_refused_before_any_request() {
    let (base_url, prefer) = publish_server(vec![StatusCode::ACCEPTED]).await;
    let broker = RestBroker::new(base_url).expect("build the client");
    let ctx = SecurityContext::anonymous();
    let mut body = published_body();
    body["subject_tenant"] = json!(uuid::Uuid::nil());
    let event = event_from(body);

    let single = broker.publish(&ctx, &event, Ack::Accepted).await;
    let Err(EventBrokerError::InvalidEventField { field, detail }) = single else {
        panic!("expected an `InvalidEventField` refusal, got {single:?}");
    };
    assert_eq!(
        (field, detail.as_str()),
        ("subject_tenant", "must not be the nil UUID")
    );

    let batch = broker
        .publish_batch(&ctx, &[publishable(), event], Ack::Accepted)
        .await;
    let Err(EventBrokerError::InvalidEventField { field, detail }) = batch else {
        panic!("expected an `InvalidEventField` refusal, got {batch:?}");
    };
    assert_eq!(
        (field, detail.as_str()),
        ("subject_tenant", "must not be the nil UUID")
    );

    assert_eq!(
        seen(&prefer),
        Vec::<Option<String>>::new(),
        "no request was sent"
    );
}

/// The broker refuses a non-printable `source` with 400 `ascii_only`, so the client
/// refuses the event before it sends anything, for the single and the batch call alike.
#[tokio::test]
async fn a_non_printable_source_is_refused_before_any_request() {
    let (base_url, prefer) = publish_server(vec![StatusCode::ACCEPTED]).await;
    let broker = RestBroker::new(base_url).expect("build the client");
    let ctx = SecurityContext::anonymous();
    let mut body = published_body();
    body["source"] = json!("order-service\u{7}");
    let event = event_from(body);

    let single = broker.publish(&ctx, &event, Ack::Accepted).await;
    let Err(EventBrokerError::InvalidTextField {
        field,
        detail,
        reason,
    }) = single
    else {
        panic!("expected an `InvalidTextField` refusal, got {single:?}");
    };
    assert_eq!(
        (field, detail.as_str(), reason),
        (
            "source",
            "must contain only printable ASCII (0x20-0x7E)",
            "ascii_only"
        )
    );

    let batch = broker
        .publish_batch(&ctx, &[publishable(), event], Ack::Accepted)
        .await;
    let Err(EventBrokerError::InvalidTextField {
        field,
        detail,
        reason,
    }) = batch
    else {
        panic!("expected an `InvalidTextField` refusal, got {batch:?}");
    };
    assert_eq!(
        (field, detail.as_str(), reason),
        (
            "source",
            "must contain only printable ASCII (0x20-0x7E)",
            "ascii_only"
        )
    );

    assert_eq!(
        seen(&prefer),
        Vec::<Option<String>>::new(),
        "no request was sent"
    );
}

/// The broker refuses a `subject` over its 1024-byte bound with 400
/// `field_too_long`, so the client refuses the event before it sends anything.
#[tokio::test]
async fn an_over_length_subject_is_refused_before_any_request() {
    let (base_url, prefer) = publish_server(vec![StatusCode::ACCEPTED]).await;
    let broker = RestBroker::new(base_url).expect("build the client");
    let ctx = SecurityContext::anonymous();
    let mut body = published_body();
    body["subject"] = json!("x".repeat(1025));
    let event = event_from(body);

    let single = broker.publish(&ctx, &event, Ack::Accepted).await;
    let Err(EventBrokerError::InvalidTextField {
        field,
        detail,
        reason,
    }) = single
    else {
        panic!("expected an `InvalidTextField` refusal, got {single:?}");
    };
    assert_eq!(
        (field, detail.as_str(), reason),
        (
            "subject",
            "must be 1-1024 bytes, got 1025",
            "field_too_long"
        )
    );

    let batch = broker
        .publish_batch(&ctx, &[publishable(), event], Ack::Accepted)
        .await;
    let Err(EventBrokerError::InvalidTextField {
        field,
        detail,
        reason,
    }) = batch
    else {
        panic!("expected an `InvalidTextField` refusal, got {batch:?}");
    };
    assert_eq!(
        (field, detail.as_str(), reason),
        (
            "subject",
            "must be 1-1024 bytes, got 1025",
            "field_too_long"
        )
    );

    assert_eq!(
        seen(&prefer),
        Vec::<Option<String>>::new(),
        "no request was sent"
    );
}

/// The broker refuses a `trace_parent` that is not a W3C traceparent with 400
/// `invalid_event_field`, so the client refuses the event before it sends anything.
#[tokio::test]
async fn a_malformed_trace_parent_is_refused_before_any_request() {
    let (base_url, prefer) = publish_server(vec![StatusCode::ACCEPTED]).await;
    let broker = RestBroker::new(base_url).expect("build the client");
    let ctx = SecurityContext::anonymous();
    let mut body = published_body();
    body["trace_parent"] = json!("00-abc-def-01");
    let event = event_from(body);

    let single = broker.publish(&ctx, &event, Ack::Accepted).await;
    let Err(EventBrokerError::InvalidEventField { field, detail }) = single else {
        panic!("expected an `InvalidEventField` refusal, got {single:?}");
    };
    assert_eq!(
        (field, detail.as_str()),
        (
            "trace_parent",
            "must be a W3C traceparent: four lowercase hex groups of 2, 32, 16 and 2 digits \
             joined by '-'"
        )
    );

    let batch = broker
        .publish_batch(&ctx, &[publishable(), event], Ack::Accepted)
        .await;
    let Err(EventBrokerError::InvalidEventField { field, detail }) = batch else {
        panic!("expected an `InvalidEventField` refusal, got {batch:?}");
    };
    assert_eq!(
        (field, detail.as_str()),
        (
            "trace_parent",
            "must be a W3C traceparent: four lowercase hex groups of 2, 32, 16 and 2 digits \
             joined by '-'"
        )
    );

    assert_eq!(
        seen(&prefer),
        Vec::<Option<String>>::new(),
        "no request was sent"
    );
}

/// The broker refuses a nil `subject_owner` with 400 `invalid_event_field`, so the
/// client refuses the event before it sends anything.
#[tokio::test]
async fn a_nil_subject_owner_is_refused_before_any_request() {
    let (base_url, prefer) = publish_server(vec![StatusCode::ACCEPTED]).await;
    let broker = RestBroker::new(base_url).expect("build the client");
    let ctx = SecurityContext::anonymous();
    let mut body = published_body();
    body["subject_owner"] = json!(uuid::Uuid::nil());
    let event = event_from(body);

    let single = broker.publish(&ctx, &event, Ack::Accepted).await;
    let Err(EventBrokerError::InvalidEventField { field, detail }) = single else {
        panic!("expected an `InvalidEventField` refusal, got {single:?}");
    };
    assert_eq!(
        (field, detail.as_str()),
        ("subject_owner", "must not be the nil UUID")
    );

    let batch = broker
        .publish_batch(&ctx, &[publishable(), event], Ack::Accepted)
        .await;
    let Err(EventBrokerError::InvalidEventField { field, detail }) = batch else {
        panic!("expected an `InvalidEventField` refusal, got {batch:?}");
    };
    assert_eq!(
        (field, detail.as_str()),
        ("subject_owner", "must not be the nil UUID")
    );

    assert_eq!(
        seen(&prefer),
        Vec::<Option<String>>::new(),
        "no request was sent"
    );
}

/// Serves the single and batch publish routes, answering each with `status` and the
/// broker's problem `body`, and records each request's JSON body, in order.
async fn publish_problem_server(
    status: StatusCode,
    body: serde_json::Value,
) -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
    let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
    let single_recorder = Arc::clone(&seen);
    let batch_recorder = Arc::clone(&seen);
    let single_body = body.clone();
    let base_url = serve(
        Router::new()
            .route(
                "/event-broker/v1/events",
                post(move |axum::Json(received): axum::Json<serde_json::Value>| {
                    let recorder = Arc::clone(&single_recorder);
                    let answered = single_body.clone();
                    async move {
                        recorder.lock().expect("the recorder lock").push(received);
                        (status, axum::Json(answered))
                    }
                }),
            )
            .route(
                "/event-broker/v1/events:batch",
                post(move |axum::Json(received): axum::Json<serde_json::Value>| {
                    let recorder = Arc::clone(&batch_recorder);
                    let answered = body.clone();
                    async move {
                        recorder.lock().expect("the recorder lock").push(received);
                        (status, axum::Json(answered))
                    }
                }),
            ),
    )
    .await;
    (base_url, seen)
}

/// A 413 the broker answers for an event that encodes past the per-event limit
/// (`event-broker` handler tier, the single-publish `event_too_large` shape).
fn event_too_large_body() -> serde_json::Value {
    json!({
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
        "title": "Invalid Argument",
        "status": 413,
        "detail": "Request validation failed",
        "instance": "/event-broker/v1/events",
        "context": {
            "field_violations": [{
                "field": "events[0]",
                "description": "61441 bytes encoded, over the limit of 61440",
                "reason": "event_too_large",
            }],
            "resource_type": "gts.cf.core.events.request.v1~",
        },
    })
}

/// The sizes ride in the violation's description as its last two numbers, and the
/// recovered error carries both, so a caller learns how far over the limit it sent.
#[tokio::test]
async fn an_event_too_large_refusal_recovers_its_sizes() {
    let (base_url, _) =
        publish_problem_server(StatusCode::PAYLOAD_TOO_LARGE, event_too_large_body()).await;
    let broker = RestBroker::new(base_url).expect("build the client");

    let published = broker
        .publish(&SecurityContext::anonymous(), &publishable(), Ack::Accepted)
        .await;

    let Err(EventBrokerError::EventTooLarge { bytes, max }) = published else {
        panic!("expected an `EventTooLarge` refusal, got {published:?}");
    };
    assert_eq!((bytes, max), (61_441, 61_440));
}

/// The broker's stamped subject-type refusal (handler tier, the
/// `SubjectTypeNotAllowed` shape) recovers to the same typed error the local
/// envelope check produces: the event type rides the violation description.
#[tokio::test]
async fn a_subject_type_not_allowed_refusal_from_the_broker_reads_back_as_the_local_error() {
    let (base_url, _) = publish_problem_server(
        StatusCode::BAD_REQUEST,
        json!({
            "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
            "title": "Invalid Argument",
            "status": 400,
            "detail": "SubjectTypeNotAllowed: subject_type is not in event type \
                       'gts.cf.core.events.event.v1~x.eb.sdk.placed.v1~'s allowed_subject_types",
            "instance": "/event-broker/v1/events",
            "context": {
                "field_violations": [{
                    "field": "subject_type",
                    "description": "subject_type is not in event type \
                                    'gts.cf.core.events.event.v1~x.eb.sdk.placed.v1~'s \
                                    allowed_subject_types",
                    "reason": "subject_type_not_allowed",
                }],
                "resource_type": "gts.cf.core.events.request.v1~",
            },
        }),
    )
    .await;
    let broker = RestBroker::new(base_url).expect("build the client");

    let remote = broker
        .publish(&SecurityContext::anonymous(), &publishable(), Ack::Accepted)
        .await
        .expect_err("the uncovered subject type is refused");
    let local = EventBrokerError::from(
        crate::validate::Envelope {
            subject_tenant: uuid::Uuid::from_u128(0x01),
            source: None,
            subject: "order-1",
            subject_type: "gts.x.eb.sdk.order.v1~",
            subject_owner: None,
            trace_parent: None,
        }
        .check_subject_type_allowed(
            &gts::GtsTypeId::try_new("gts.cf.core.events.event.v1~x.eb.sdk.placed.v1~")
                .expect("a valid event type id"),
            &[
                gts::GtsIdPattern::try_new(toolkit_gts::gts_id!("gts.x.eb.sdk.other.v1~"))
                    .expect("a valid pattern"),
            ],
        )
        .expect_err("the uncovered subject type is refused"),
    );

    let (remote_type, local_type) = match (remote, local) {
        (
            EventBrokerError::SubjectTypeNotAllowed {
                event_type: remote_type,
            },
            EventBrokerError::SubjectTypeNotAllowed {
                event_type: local_type,
            },
        ) => (remote_type, local_type),
        (remote, local) => {
            panic!("expected SubjectTypeNotAllowed both ways, got {remote:?} / {local:?}");
        }
    };
    assert_eq!(
        remote_type,
        "gts.cf.core.events.event.v1~x.eb.sdk.placed.v1~"
    );
    assert_eq!(remote_type, local_type);
}

/// A 422 the broker answers when an event's data misses its type's `data_schema`
/// (`event-broker` handler tier, the schema-validation shape on the topic resource).
fn schema_validation_body() -> serde_json::Value {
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
            "resource_name": "gts.cf.core.events.topic.v1~x.eb.t1.topic.v1",
        },
    })
}

/// A refusal the recovery mapping does not recover comes back whole as `Other`, and
/// re-renders the body the broker served. The client is first proven to send the
/// event's wire body. `instance` is the one member the round-trip leaves out: it is a
/// transport field of the wire body, which the canonical form does not carry.
async fn an_unrecovered_refusal_recovers_whole_as_other(
    event: &EventV1,
    sent_body: serde_json::Value,
    problem_body: serde_json::Value,
) {
    use toolkit_canonical_errors::Problem;

    let mut expected = problem_body.clone();
    expected
        .as_object_mut()
        .expect("an object body")
        .remove("instance");
    let status = StatusCode::from_u16(
        problem_body["status"]
            .as_u64()
            .expect("a status")
            .try_into()
            .expect("a u16 status"),
    )
    .expect("a valid status");
    let (base_url, requests) = publish_problem_server(status, problem_body).await;
    let broker = RestBroker::new(base_url).expect("build the client");

    let published = broker
        .publish(&SecurityContext::anonymous(), event, Ack::Accepted)
        .await;

    assert_eq!(
        requests.lock().expect("the recorder lock").clone(),
        vec![sent_body],
        "the event's wire body is what was sent"
    );
    let Err(EventBrokerError::Other { canonical }) = published else {
        panic!("expected an `Other` error, got {published:?}");
    };
    let round_tripped = serde_json::to_value(Problem::from(canonical)).expect("re-renders");
    assert_eq!(round_tripped, expected);
}

#[tokio::test]
async fn a_schema_validation_refusal_recovers_whole_as_other() {
    // The event's wire body: `data` is null on the source body, so it is left out.
    an_unrecovered_refusal_recovers_whole_as_other(
        &publishable(),
        json!({
            "id": "0190f1a2-0000-7000-8000-000000000c01",
            "type": "gts.cf.core.events.event.v1~x.eb.sdk.placed.v1~",
            "subject_tenant": "0190f1a2-0000-7000-a000-000000000c01",
            "source": "sdk-test",
            "subject": "order-1",
            "subject_type": "gts.x.eb.sdk.order.v1~",
            "occurred_at": "2026-10-01T12:00:00Z",
        }),
        schema_validation_body(),
    )
    .await;
}

/// A 400 the broker answers for a `meta.version` newer than it supports
/// (`event-broker` handler tier, the `UnknownMetaVersion` format shape). The client's
/// own range check only refuses a `meta.version` past `i32`, so version 2 is sent and
/// the broker's refusal is what the caller sees.
fn unknown_meta_version_body() -> serde_json::Value {
    json!({
        "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~",
        "title": "Invalid Argument",
        "status": 400,
        "detail": "UnknownMetaVersion: meta.version is newer than the broker supports (1)",
        "instance": "/event-broker/v1/events",
        "context": {
            "format": "UnknownMetaVersion: meta.version is newer than the broker supports (1)",
            "resource_type": "gts.cf.core.events.request.v1~",
        },
    })
}

#[tokio::test]
async fn an_unknown_meta_version_refusal_recovers_whole_as_other() {
    let mut body = published_body();
    body["meta"] = json!({
        "version": 2,
        "producer": "0190f1a2-0000-7000-b000-000000000c01",
        "previous": 4,
        "sequence": 5,
    });
    let event = event_from(body);

    // The event's wire body, `meta.version` 2 inside.
    an_unrecovered_refusal_recovers_whole_as_other(
        &event,
        json!({
            "id": "0190f1a2-0000-7000-8000-000000000c01",
            "type": "gts.cf.core.events.event.v1~x.eb.sdk.placed.v1~",
            "subject_tenant": "0190f1a2-0000-7000-a000-000000000c01",
            "source": "sdk-test",
            "subject": "order-1",
            "subject_type": "gts.x.eb.sdk.order.v1~",
            "occurred_at": "2026-10-01T12:00:00Z",
            "meta": {
                "version": 2,
                "producer": "0190f1a2-0000-7000-b000-000000000c01",
                "previous": 4,
                "sequence": 5,
            },
        }),
        unknown_meta_version_body(),
    )
    .await;
}

/// The typed consumer-group query renders the documented filterable fields
/// (`id` eq/in, `kind` eq) as one `$filter`, joined by `and`; an empty query
/// sends none. The query strings are compared decoded: the percent-encoding
/// is the form encoder's.
#[tokio::test]
async fn a_typed_consumer_group_query_renders_its_odata_filter() {
    use axum::extract::RawQuery;
    use axum::routing::get;
    use std::sync::{Arc, Mutex};

    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let recorder = Arc::clone(&seen);
    let base_url = serve(Router::new().route(
        "/event-broker/v1/consumer-groups",
        get(move |RawQuery(query): RawQuery| async move {
            recorder.lock().expect("the recorder lock").push(query);
            axum::Json(serde_json::json!({
                "items": [],
                "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 25 },
            }))
        }),
    ))
    .await;
    let broker = RestBroker::new(base_url).expect("build the client");
    let ctx = SecurityContext::anonymous();
    let a = ConsumerGroupId::new(uuid::Uuid::from_u128(0x0a));
    let b = ConsumerGroupId::new(uuid::Uuid::from_u128(0x0b));

    for query in [
        ConsumerGroupQuery::new().id(a),
        ConsumerGroupQuery::new()
            .id(a)
            .id(b)
            .kind(crate::models::ConsumerGroupKind::Anonymous),
        ConsumerGroupQuery::new().kind(crate::models::ConsumerGroupKind::Named),
        ConsumerGroupQuery::new(),
    ] {
        broker
            .list_consumer_groups(&ctx, query)
            .await
            .expect("the listing succeeds");
    }

    let seen = seen.lock().expect("the recorder lock").clone();
    type Pairs = Vec<(String, String)>;
    let decoded: Vec<Option<Pairs>> = seen
        .iter()
        .map(|query| {
            query
                .as_deref()
                .map(|q| serde_html_form::from_str(q).expect("the query string decodes as a form"))
        })
        .collect();
    let pair = |key: &str, value: &str| vec![(key.to_owned(), value.to_owned())];
    assert_eq!(
        decoded,
        vec![
            Some(pair(
                "$filter",
                "id eq 'gts.cf.core.events.consumer_group.v1~00000000-0000-0000-0000-00000000000a'",
            )),
            Some(pair(
                "$filter",
                "id in ('gts.cf.core.events.consumer_group.v1~00000000-0000-0000-0000-00000000000a',\
                 'gts.cf.core.events.consumer_group.v1~00000000-0000-0000-0000-00000000000b') \
                 and kind eq 'anonymous'",
            )),
            Some(pair("$filter", "kind eq 'named'")),
            None,
        ]
    );
}

/// The typed topic query renders the documented filterable field (`id`, `eq`
/// for one id, `in` for several) as `$filter`; an empty query sends no query
/// string at all. The served page decodes into the SDK's `Topic` model with
/// its page fields. The query strings are compared decoded: the
/// percent-encoding is the form encoder's.
#[tokio::test]
async fn list_topics_sends_the_id_filter() {
    use axum::extract::RawQuery;
    use axum::routing::get;
    use toolkit_utils::iso8601_duration::Iso8601Duration;

    use ::gts::GtsInstanceId;

    use crate::models::TopicQuery;

    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let recorder = Arc::clone(&seen);
    let orders = GtsInstanceId::try_new("gts.cf.core.events.topic.v1~example.eb.sdk.orders.v1")
        .expect("a valid topic instance id");
    let audit = GtsInstanceId::try_new("gts.cf.core.events.topic.v1~example.eb.sdk.audit.v1")
        .expect("a valid topic instance id");
    let orders_wire = orders.clone();
    let audit_wire = audit.clone();
    let base_url = serve(Router::new().route(
        "/event-broker/v1/topics",
        get(move |RawQuery(query): RawQuery| async move {
            recorder.lock().expect("the recorder lock").push(query);
            axum::Json(json!({
                "items": [
                    {
                        "id": orders_wire.as_ref(),
                        "description": "orders topic",
                        "retention": "PT168H",
                    },
                    {
                        "id": audit_wire.as_ref(),
                        "description": "audit topic",
                        "retention": null,
                    },
                ],
                "page_info": {"next_cursor": "page-2", "prev_cursor": "page-0", "limit": 25},
            }))
        }),
    ))
    .await;
    let broker = RestBroker::new(base_url).expect("build the client");
    let ctx = SecurityContext::anonymous();

    let page = broker
        .list_topics(&ctx, TopicQuery::new().id(orders.clone()).id(audit.clone()))
        .await
        .expect("the listing succeeds");

    let recorded: Vec<Option<String>> = seen.lock().expect("the recorder lock").clone();
    type Pairs = Vec<(String, String)>;
    let decoded: Vec<Option<Pairs>> = recorded
        .iter()
        .map(|query| {
            query
                .as_deref()
                .map(|q| serde_html_form::from_str(q).expect("the query string decodes as a form"))
        })
        .collect();
    assert_eq!(
        decoded,
        vec![Some(vec![(
            "$filter".to_owned(),
            format!("id in ('{orders}','{audit}')"),
        )])],
    );

    let [orders_topic, audit_topic] = page.items.as_slice() else {
        panic!("the served page holds two topics: {:?}", page.items);
    };
    assert_eq!(orders_topic.id, orders);
    assert_eq!(orders_topic.description, "orders topic");
    assert_eq!(
        orders_topic.retention,
        Some(Iso8601Duration::from(Duration::from_secs(168 * 60 * 60))),
    );
    assert_eq!(audit_topic.id, audit);
    assert_eq!(audit_topic.description, "audit topic");
    assert_eq!(audit_topic.retention, None);
    assert_eq!(page.next_cursor.as_deref(), Some("page-2"));
    assert_eq!(page.prev_cursor.as_deref(), Some("page-0"));
    assert_eq!(page.limit, 25);

    broker
        .list_topics(&ctx, TopicQuery::default())
        .await
        .expect("the default listing succeeds");
    let recorded: Vec<Option<String>> = seen.lock().expect("the recorder lock").clone();
    assert_eq!(recorded[1], None, "an empty query sends no query string");
}

/// The typed event-type query renders the documented filterable fields (`id`,
/// `topic`) as one `$filter`; an empty query sends no query string at all. The
/// served page decodes into the SDK's `EventType` model with its page fields.
#[tokio::test]
async fn list_event_types_sends_the_filter_and_reads_one_page() {
    use axum::extract::RawQuery;
    use axum::routing::get;

    use ::gts::{GtsInstanceId, GtsTypeId};

    use crate::models::EventTypeQuery;

    let seen: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
    let recorder = Arc::clone(&seen);
    let placed = GtsTypeId::try_new("gts.cf.core.events.event.v1~example.eb.sdk.placed.v1~")
        .expect("a valid event type id");
    let orders = GtsInstanceId::try_new("gts.cf.core.events.topic.v1~example.eb.sdk.orders.v1")
        .expect("a valid topic instance id");
    let placed_wire = placed.clone();
    let orders_wire = orders.clone();
    let base_url = serve(Router::new().route(
        "/event-broker/v1/event-types",
        get(move |RawQuery(query): RawQuery| async move {
            recorder.lock().expect("the recorder lock").push(query);
            axum::Json(json!({
                "items": [{
                    "id": placed_wire.as_ref(),
                    "topic": orders_wire.as_ref(),
                    "description": "the placed order type",
                    "allowed_subject_types": ["gts.x.eb.sdk.subject.v1~"],
                    "partition_key": "/subject_tenant",
                    "data_schema": {"type": ["object", "null"]},
                }],
                "page_info": {"next_cursor": null, "prev_cursor": null, "limit": 25},
            }))
        }),
    ))
    .await;
    let broker = RestBroker::new(base_url).expect("build the client");
    let ctx = SecurityContext::anonymous();

    let page = broker
        .list_event_types(
            &ctx,
            EventTypeQuery::new()
                .id(placed.clone())
                .topic(orders.clone()),
        )
        .await
        .expect("the listing succeeds");

    let recorded: Vec<Option<String>> = seen.lock().expect("the recorder lock").clone();
    type Pairs = Vec<(String, String)>;
    let decoded: Vec<Option<Pairs>> = recorded
        .iter()
        .map(|query| {
            query
                .as_deref()
                .map(|q| serde_html_form::from_str(q).expect("the query string decodes as a form"))
        })
        .collect();
    assert_eq!(
        decoded,
        vec![Some(vec![(
            "$filter".to_owned(),
            format!("id eq '{placed}' and topic eq '{orders}'"),
        )])],
    );

    let [event_type] = page.items.as_slice() else {
        panic!("the served page holds one event type: {:?}", page.items);
    };
    assert_eq!(event_type.id, placed);
    assert_eq!(event_type.topic, orders);
    assert_eq!(
        event_type.description.as_deref(),
        Some("the placed order type")
    );
    assert_eq!(
        event_type
            .allowed_subject_types
            .iter()
            .map(|pattern| pattern.pattern().to_owned())
            .collect::<Vec<_>>(),
        vec!["gts.x.eb.sdk.subject.v1~".to_owned()],
    );
    assert_eq!(event_type.partition_key, "/subject_tenant");
    assert_eq!(event_type.data_schema, json!({"type": ["object", "null"]}));
    assert_eq!(page.next_cursor, None);
    assert_eq!(page.prev_cursor, None);
    assert_eq!(page.limit, 25);

    broker
        .list_event_types(&ctx, EventTypeQuery::default())
        .await
        .expect("the default listing succeeds");
    let recorded: Vec<Option<String>> = seen.lock().expect("the recorder lock").clone();
    assert_eq!(recorded[1], None, "an empty query sends no query string");
}

/// `with_sync_wait` caps the wait a persisted publish asks for, so the client's request
/// timeout ([`request_timeout`]) always outlasts the broker's hold.
#[tokio::test]
async fn a_persisted_publish_never_asks_for_more_than_the_client_sync_wait() {
    let (base_url, prefer) = publish_server(vec![StatusCode::CREATED]).await;
    let broker = RestBroker::new(base_url)
        .expect("build the client")
        .with_sync_wait(Duration::from_secs(7))
        .expect("rebuild the client");
    let ctx = SecurityContext::anonymous();

    let mut outcomes = Vec::new();
    for within in [Duration::from_secs(60), Duration::from_secs(3)] {
        outcomes.push(
            broker
                .publish(&ctx, &publishable(), Ack::Persisted { within })
                .await
                .expect("a 201 is a success"),
        );
    }
    outcomes.push(
        broker
            .publish_batch(
                &ctx,
                &[publishable()],
                Ack::Persisted {
                    within: Duration::from_secs(60),
                },
            )
            .await
            .expect("a 201 is a success"),
    );

    assert_eq!(
        seen(&prefer),
        vec![
            Some("wait=7".to_owned()),
            Some("wait=3".to_owned()),
            Some("wait=7".to_owned()),
        ]
    );
    assert_eq!(outcomes, vec![IngestOutcome::Persisted; 3]);
}

/// A `202` to a persisted publish means the wait ended first: the event stays admitted.
#[tokio::test]
async fn a_persisted_publish_answered_202_is_reported_as_accepted() {
    let (base_url, prefer) = publish_server(vec![StatusCode::ACCEPTED]).await;
    let broker = RestBroker::new(base_url).expect("build the client");

    let outcome = broker
        .publish(
            &SecurityContext::anonymous(),
            &publishable(),
            Ack::Persisted {
                within: Duration::from_secs(5),
            },
        )
        .await
        .expect("a 202 is a success");

    assert_eq!(seen(&prefer), vec![Some("wait=5".to_owned())]);
    assert_eq!(outcome, IngestOutcome::Accepted);
}

// The client timeout is the caller's wait budget plus the processing margin, so
// the final `201`/`202` always outlasts the broker's hold. There is no ceiling:
// the timeout tracks sync_wait, so it adapts to whatever hold the server (and
// the per-route gateway deadline on the publish routes) allows.
#[test]
fn request_timeout_is_the_wait_plus_a_margin() {
    assert_eq!(
        request_timeout(Duration::from_secs(30)),
        Duration::from_secs(35)
    );
    // Zero wait still keeps the margin (the response head still has to arrive).
    assert_eq!(request_timeout(Duration::ZERO), Duration::from_secs(5));
    // A large wait is tracked, not clamped.
    assert_eq!(
        request_timeout(Duration::from_secs(600)),
        Duration::from_secs(605)
    );
    // A wait near the limit saturates instead of overflowing.
    assert_eq!(request_timeout(Duration::MAX), Duration::MAX);
}

#[test]
fn an_interest_sends_its_subject_type_selector() {
    let interest = crate::api::SubscriptionInterest::builder()
        .topic(
            gts::GtsInstanceId::try_new("gts.cf.core.events.topic.v1~acme.orders.x.x.v1").unwrap(),
        )
        .subject_tenant(uuid::Uuid::from_u128(0x1920))
        .types([gts::GtsIdPattern::try_new("gts.cf.core.events.event.v1~acme.orders.x.*").unwrap()])
        .subject_types([gts::GtsIdPattern::try_new("gts.acme.orders.x.customer.v1~").unwrap()])
        .build()
        .unwrap();

    assert_eq!(
        serde_json::to_value(interest_to_wire(&interest)).unwrap(),
        json!({
            "topic": "gts.cf.core.events.topic.v1~acme.orders.x.x.v1",
            "subject_tenant": "00000000-0000-0000-0000-000000001920",
            "ownership_filter": "only_mine",
            "barrier_mode": "respect",
            "types": ["gts.cf.core.events.event.v1~acme.orders.x.*"],
            "subject_types": ["gts.acme.orders.x.customer.v1~"],
        })
    );
}

#[test]
fn an_interest_echo_keeps_its_subject_type_selector() {
    let echo: wire::InterestResponseWire = serde_json::from_value(json!({
        "topic": "gts.cf.core.events.topic.v1~acme.orders.x.x.v1",
        "subject_tenant": "00000000-0000-0000-0000-000000001920",
        "ownership_filter": "only_mine",
        "barrier_mode": "respect",
        "types": ["gts.cf.core.events.event.v1~acme.orders.x.*"],
        "subject_types": ["gts.acme.orders.x.customer.v1~"],
        "filter": null,
    }))
    .unwrap();

    let interest = interest_from_wire(echo).unwrap();

    assert_eq!(
        interest.subject_types(),
        [gts::GtsIdPattern::try_new("gts.acme.orders.x.customer.v1~").unwrap()]
    );
}

/// An interest on the orders topic, built by `configure`.
fn orders_interest(
    configure: impl FnOnce(
        crate::api::SubscriptionInterestBuilder,
    ) -> crate::api::SubscriptionInterestBuilder,
) -> crate::api::SubscriptionInterest {
    configure(
        crate::api::SubscriptionInterest::builder()
            .topic(
                gts::GtsInstanceId::try_new("gts.cf.core.events.topic.v1~acme.orders.x.x.v1")
                    .unwrap(),
            )
            .types([
                gts::GtsIdPattern::try_new("gts.cf.core.events.event.v1~acme.orders.x.*").unwrap(),
            ]),
    )
    .build()
    .unwrap()
}

/// The broker resolves the caller's tenant, so an interest that names none
/// sends no `subject_tenant`; a named one is sent.
#[test]
fn an_interest_sends_its_tenant_only_when_it_names_one() {
    assert_eq!(
        serde_json::to_value(interest_to_wire(&orders_interest(|interest| interest))).unwrap(),
        json!({
            "topic": "gts.cf.core.events.topic.v1~acme.orders.x.x.v1",
            "ownership_filter": "only_mine",
            "barrier_mode": "respect",
            "types": ["gts.cf.core.events.event.v1~acme.orders.x.*"],
        })
    );
    assert_eq!(
        serde_json::to_value(interest_to_wire(&orders_interest(|interest| {
            interest
                .subject_tenant(uuid::Uuid::from_u128(0x1920))
                .ownership_filter(crate::api::OwnershipFilter::EntireTenant)
        })))
        .unwrap(),
        json!({
            "topic": "gts.cf.core.events.topic.v1~acme.orders.x.x.v1",
            "subject_tenant": "00000000-0000-0000-0000-000000001920",
            "ownership_filter": "entire_tenant",
            "barrier_mode": "respect",
            "types": ["gts.cf.core.events.event.v1~acme.orders.x.*"],
        })
    );
}

/// Every ownership filter goes out and comes back through the echo as itself.
#[test]
fn every_ownership_filter_round_trips_through_the_wire() {
    for (filter, wire) in [
        (crate::api::OwnershipFilter::OnlyMine, "only_mine"),
        (crate::api::OwnershipFilter::EntireTenant, "entire_tenant"),
        (
            crate::api::OwnershipFilter::TenantSubtreeIncluded,
            "tenant_subtree_included",
        ),
    ] {
        let sent = serde_json::to_value(interest_to_wire(&orders_interest(|interest| {
            interest.ownership_filter(filter)
        })))
        .unwrap();
        assert_eq!(sent["ownership_filter"], json!(wire), "{filter:?} sent");

        let echo: wire::InterestResponseWire = serde_json::from_value(json!({
            "topic": "gts.cf.core.events.topic.v1~acme.orders.x.x.v1",
            "subject_tenant": "00000000-0000-0000-0000-000000001920",
            "ownership_filter": wire,
            "barrier_mode": "respect",
            "types": ["gts.cf.core.events.event.v1~acme.orders.x.*"],
            "filter": null,
        }))
        .unwrap();
        let read = interest_from_wire(echo).unwrap();
        assert_eq!(
            (read.subject_tenant(), read.ownership_filter()),
            (
                crate::api::InterestTenant::Tenant(uuid::Uuid::from_u128(0x1920)),
                filter
            ),
            "{filter:?} echoed"
        );
    }
}

/// Serves the JOIN route, answering `201` with `body`.
async fn join_server(body: serde_json::Value) -> String {
    serve(Router::new().route(
        "/event-broker/v1/subscriptions",
        post(move || async move { (StatusCode::CREATED, axum::Json(body)) }),
    ))
    .await
}

/// A JOIN `201` body whose interests carry `unmatched` in order.
fn join_body(unmatched: [serde_json::Value; 3]) -> serde_json::Value {
    let interests: Vec<serde_json::Value> = unmatched
        .into_iter()
        .map(|unmatched_types| {
            json!({
                "topic": "gts.cf.core.events.topic.v1~acme.orders.x.x.v1",
                "subject_tenant": "00000000-0000-0000-0000-000000001920",
                "ownership_filter": "only_mine",
                "barrier_mode": "respect",
                "types": [
                    "gts.cf.core.events.event.v1~acme.orders.x.placed.v1~",
                    "gts.cf.core.events.event.v1~acme.orders.y.*",
                ],
                "filter": null,
                "unmatched_types": unmatched_types,
            })
        })
        .collect();
    json!({
        "id": "00000000-0000-0000-0000-000000001921",
        "consumer_group": "gts.cf.core.events.consumer_group.v1~00000000-0000-0000-0000-000000001922",
        "client_agent": "orders/1.0",
        "interests": interests,
        "assigned": [{ "topic": "gts.cf.core.events.topic.v1~acme.orders.x.x.v1", "partition": 0 }],
        "topology_version": 3,
        "created_at": "2026-01-02T03:04:05Z",
    })
}

fn join_request() -> JoinRequest {
    JoinRequest {
        consumer_group: ConsumerGroupId::new(uuid::Uuid::from_u128(0x1922)),
        client_agent: "orders/1.0".to_owned(),
        interests: Vec::new(),
        session_timeout: None,
    }
}

/// Serves the JOIN route, answers `201` with a JOIN body and records each request's JSON
/// body, in order.
async fn join_body_server() -> (String, Arc<Mutex<Vec<serde_json::Value>>>) {
    let seen: Arc<Mutex<Vec<serde_json::Value>>> = Arc::default();
    let recorder = Arc::clone(&seen);
    let handler = move |axum::Json(body): axum::Json<serde_json::Value>| {
        let recorder = Arc::clone(&recorder);
        async move {
            recorder.lock().expect("the recorder lock").push(body);
            (
                StatusCode::CREATED,
                axum::Json(join_body([json!([]), json!([]), json!([])])),
            )
        }
    };
    let base_url =
        serve(Router::new().route("/event-broker/v1/subscriptions", post(handler))).await;
    (base_url, seen)
}

/// The broker reads `session_timeout` as an ISO 8601 duration with fractional
/// seconds, so a value under one second keeps its fraction on the wire.
#[tokio::test]
async fn a_join_sends_a_sub_second_session_timeout_as_fractional_seconds() {
    let (base_url, bodies) = join_body_server().await;
    let broker = RestBroker::new(base_url).expect("build the client");

    broker
        .join(
            &SecurityContext::anonymous(),
            JoinRequest {
                session_timeout: Some(Duration::from_millis(500)),
                ..join_request()
            },
        )
        .await
        .expect("the join succeeds");

    let bodies = bodies.lock().expect("the recorder lock").clone();
    let [body] = bodies.as_slice() else {
        panic!("expected one JOIN request, got {bodies:?}");
    };
    assert_eq!(
        body,
        &json!({
            "consumer_group": "gts.cf.core.events.consumer_group.v1~00000000-0000-0000-0000-000000001922",
            "client_agent": "orders/1.0",
            "interests": [],
            "session_timeout": "PT0.5S",
        })
    );
}

/// Whole minutes go out in the canonical `PT#H#M#S` form the broker parses back to
/// the same duration, and an unset `session_timeout` leaves the member out, so the
/// broker applies its default.
#[tokio::test]
async fn a_join_sends_whole_minutes_and_no_session_timeout_as_the_broker_reads_them() {
    let (base_url, bodies) = join_body_server().await;
    let broker = RestBroker::new(base_url).expect("build the client");

    for session_timeout in [
        Some(Duration::from_secs(60)),
        Some(Duration::from_millis(90_500)),
        None,
    ] {
        broker
            .join(
                &SecurityContext::anonymous(),
                JoinRequest {
                    session_timeout,
                    ..join_request()
                },
            )
            .await
            .expect("the join succeeds");
    }

    let bodies = bodies.lock().expect("the recorder lock").clone();
    let [minute, minute_and_a_half, unset] = bodies.as_slice() else {
        panic!("expected three JOIN requests, got {bodies:?}");
    };
    assert_eq!(
        (
            minute
                .get("session_timeout")
                .and_then(serde_json::Value::as_str),
            minute_and_a_half
                .get("session_timeout")
                .and_then(serde_json::Value::as_str),
            unset
                .get("session_timeout")
                .and_then(serde_json::Value::as_str),
        ),
        (Some("PT1M"), Some("PT1M30.5S"), None)
    );
}

/// Only the interests that report entries are listed, by their position.
#[tokio::test]
async fn a_join_keeps_each_interests_unmatched_types_by_its_position() {
    let base_url = join_server(join_body([
        json!([]),
        json!([
            "gts.cf.core.events.event.v1~acme.orders.x.placed.v1~",
            "gts.cf.core.events.event.v1~acme.orders.y.*",
        ]),
        json!([]),
    ]))
    .await;
    let broker = RestBroker::new(base_url).expect("build the client");

    let assignment = broker
        .join(&SecurityContext::anonymous(), join_request())
        .await
        .expect("the join succeeds");

    let SubscriptionAssignment {
        id,
        topology_version,
        assigned,
        unmatched_types,
    } = assignment;
    let [crate::api::AssignedPartition { topic, partition }] = assigned.as_slice() else {
        panic!("expected one assigned partition, got {assigned:?}");
    };
    assert_eq!(
        (
            id,
            topology_version,
            topic.as_ref(),
            *partition,
            unmatched_types
        ),
        (
            SubscriptionId(uuid::Uuid::from_u128(0x1921)),
            3,
            "gts.cf.core.events.topic.v1~acme.orders.x.x.v1",
            0,
            vec![crate::api::UnmatchedTypes {
                interest: 1,
                types: vec![
                    gts::GtsIdPattern::try_new(
                        "gts.cf.core.events.event.v1~acme.orders.x.placed.v1~"
                    )
                    .unwrap(),
                    gts::GtsIdPattern::try_new("gts.cf.core.events.event.v1~acme.orders.y.*")
                        .unwrap(),
                ],
            }],
        )
    );
}

/// An entry that is not a GTS pattern is a broken answer, refused like an
/// echoed type that does not parse.
#[tokio::test]
async fn a_join_answer_with_an_unparsable_unmatched_type_is_a_transport_error() {
    let base_url = join_server(join_body([json!([]), json!([]), json!(["not a pattern"])])).await;
    let broker = RestBroker::new(base_url).expect("build the client");

    let result = broker
        .join(&SecurityContext::anonymous(), join_request())
        .await;

    let Err(EventBrokerError::Transport(detail)) = result else {
        panic!("expected a transport error, got {result:?}");
    };
    assert_eq!(
        detail,
        format!(
            "subscription interest carried an invalid unmatched type: {}",
            gts::GtsIdPattern::try_new("not a pattern").unwrap_err()
        )
    );
}

/// The stream request names its subscription in the `subscription` query
/// parameter, on both transports. The loopback answers `404`, so each stream
/// ends with an error after its first request.
#[tokio::test]
async fn a_stream_request_names_its_subscription_in_the_subscription_query_parameter() {
    use axum::extract::RawQuery;
    use axum::routing::get;
    use futures_util::StreamExt;

    /// The route each request reached, with its raw query.
    type Seen = Arc<Mutex<Vec<(&'static str, Option<String>)>>>;
    let seen: Seen = Arc::default();
    let on_stream = Arc::clone(&seen);
    let on_sse = Arc::clone(&seen);
    let base_url = serve(
        Router::new()
            .route(
                "/event-broker/v1/events:stream",
                get(move |RawQuery(query): RawQuery| async move {
                    on_stream
                        .lock()
                        .expect("the recorder lock")
                        .push((":stream", query));
                    StatusCode::NOT_FOUND
                }),
            )
            .route(
                "/event-broker/v1/events:sse",
                get(move |RawQuery(query): RawQuery| async move {
                    on_sse
                        .lock()
                        .expect("the recorder lock")
                        .push((":sse", query));
                    StatusCode::NOT_FOUND
                }),
            ),
    )
    .await;
    let id = SubscriptionId(uuid::Uuid::from_u128(0x1923));

    for transport in [StreamTransport::Multipart, StreamTransport::Sse] {
        let broker = RestBroker::new(base_url.clone())
            .expect("build the client")
            .with_stream_transport(transport);
        let mut frames = broker
            .stream(&SecurityContext::anonymous(), id)
            .await
            .expect("the stream is built before any request");
        let first = frames.next().await;
        assert!(
            matches!(first, Some(Err(_))),
            "a 404 open ends the stream with an error, got {first:?}"
        );
    }

    assert_eq!(
        seen.lock().expect("the recorder lock").clone(),
        vec![
            (
                ":stream",
                Some("subscription=00000000-0000-0000-0000-000000001923".to_owned())
            ),
            (
                ":sse",
                Some("subscription=00000000-0000-0000-0000-000000001923".to_owned())
            ),
        ]
    );
}

/// A consumer-group answer reports its tenant and creator as `tenant` and
/// `owner_principal`, and every field reaches the decoded group.
#[tokio::test]
async fn a_consumer_group_answer_decodes_tenant_and_owner_principal() {
    use axum::routing::get;

    let base_url = serve(Router::new().route(
        "/event-broker/v1/consumer-groups/{id}",
        get(|| async {
            axum::Json(json!({
                "id": "gts.cf.core.events.consumer_group.v1~00000000-0000-0000-0000-000000001924",
                "kind": "anonymous",
                "tenant": "00000000-0000-0000-0000-000000001925",
                "owner_principal": "00000000-0000-0000-0000-000000001926",
                "description": "order-fulfilment workers",
                "created_at": "2026-01-02T03:04:05Z",
            }))
        }),
    ))
    .await;
    let broker = RestBroker::new(base_url).expect("build the client");
    let id = ConsumerGroupId::new(uuid::Uuid::from_u128(0x1924));

    let ConsumerGroup {
        id: group_id,
        tenant,
        owner_principal,
        kind,
        description,
        created_at,
    } = broker
        .get_consumer_group(&SecurityContext::anonymous(), &id)
        .await
        .expect("the group decodes");

    assert_eq!(
        (
            group_id,
            tenant,
            owner_principal,
            kind,
            description.as_deref(),
            created_at.to_rfc3339(),
        ),
        (
            id,
            uuid::Uuid::from_u128(0x1925),
            uuid::Uuid::from_u128(0x1926),
            crate::models::ConsumerGroupKind::Anonymous,
            Some("order-fulfilment workers"),
            "2026-01-02T03:04:05+00:00".to_owned(),
        )
    );
}

/// Bounds every await on a loopback server or a delivery stream in the bearer tests.
const BOUND: Duration = Duration::from_secs(10);

/// The `Authorization` header of each request a recording route received, in order.
type SeenAuthorization = Arc<Mutex<Vec<Option<String>>>>;

fn authorization(headers: &HeaderMap) -> Option<String> {
    headers
        .get("authorization")
        .map(|value| value.to_str().expect("an ASCII header").to_owned())
}

/// Serves `GET /event-broker/v1/topics`, answers an empty last page and records each
/// request's `Authorization` header, in order.
async fn topics_server() -> (String, SeenAuthorization) {
    use axum::routing::get;

    let seen: SeenAuthorization = Arc::default();
    let recorder = Arc::clone(&seen);
    let base_url = serve(Router::new().route(
        "/event-broker/v1/topics",
        get(move |headers: HeaderMap| {
            let recorder = Arc::clone(&recorder);
            async move {
                recorder
                    .lock()
                    .expect("the recorder lock")
                    .push(authorization(&headers));
                axum::Json(json!({
                    "items": [],
                    "page_info": { "next_cursor": null, "prev_cursor": null, "limit": 25 },
                }))
            }
        }),
    ))
    .await;
    (base_url, seen)
}

fn recorded(seen: &SeenAuthorization) -> Vec<Option<String>> {
    seen.lock().expect("the recorder lock").clone()
}

/// The subject of every caller context in the bearer tests.
const SUBJECT: uuid::Uuid = uuid::Uuid::from_u128(0x0190_f1a2_0000_7000_8000_0000_0000_00a1);
/// The tenant of every caller context in the bearer tests.
const TENANT: uuid::Uuid = uuid::Uuid::from_u128(0x0190_f1a2_0000_7000_a000_0000_0000_00a1);

/// A caller context with fixed subject and tenant ids that carries `bearer`.
fn context_with_bearer(bearer: &str) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(SUBJECT)
        .subject_tenant_id(TENANT)
        .bearer_token(bearer.to_owned())
        .build()
        .expect("a context with a subject and a tenant")
}

#[tokio::test]
async fn a_rest_broker_without_a_token_provider_sends_the_contexts_bearer() {
    use crate::models::TopicQuery;

    let (base_url, seen) = topics_server().await;
    let broker = RestBroker::new(base_url).expect("build the client");

    let topics = tokio::time::timeout(
        BOUND,
        broker.list_topics(&context_with_bearer("ctx-token"), TopicQuery::default()),
    )
    .await
    .expect("the call ends within the bound")
    .expect("an empty page is a success");

    let [] = topics.items.as_slice() else {
        panic!("an empty page lists no topic, got {topics:?}");
    };
    assert_eq!(recorded(&seen), vec![Some("Bearer ctx-token".to_owned())]);
}

/// A caller context with the same subject and tenant ids and no bearer.
fn context_without_bearer() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(SUBJECT)
        .subject_tenant_id(TENANT)
        .build()
        .expect("a context with a subject and a tenant")
}

/// The client secret a refused token request carries; no error text may quote it.
const PLANTED_SECRET: &str = "PLANTED-SECRET-9c2b";
/// The body the token route refuses with; no error text may quote it.
const PLANTED_BODY: &str = "PLANTED-BODY-5d1e";

/// Serves `POST /token`: the n-th request (counting from 1) gets the access token
/// `tok-<n>`, valid for 300 seconds. Counts the requests.
async fn token_server() -> (String, Arc<AtomicUsize>) {
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&requests);
    let base_url = serve(Router::new().route(
        "/token",
        post(move || {
            let n = counter.fetch_add(1, Ordering::SeqCst) + 1;
            async move {
                axum::Json(json!({
                    "access_token": format!("tok-{n}"),
                    "expires_in": 300,
                    "token_type": "Bearer",
                }))
            }
        }),
    ))
    .await;
    (base_url, requests)
}

/// Serves `POST /token` and refuses every request with `401` and [`PLANTED_BODY`]. Counts
/// the requests.
async fn refusing_token_server() -> (String, Arc<AtomicUsize>) {
    let requests = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&requests);
    let base_url = serve(Router::new().route(
        "/token",
        post(move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async { (StatusCode::UNAUTHORIZED, PLANTED_BODY) }
        }),
    ))
    .await;
    (base_url, requests)
}

/// A token provider for client `eb-sdk-test` against the token route at `token_base`. With
/// no refresh jitter a 300-second token turns stale only after 150 seconds, so within a
/// test only `invalidate` replaces it.
fn provider(token_base: &str, secret: &str) -> TokenProvider {
    TokenProvider::new(OAuthClientConfig {
        http_config: Some(HttpClientConfig::for_testing()),
        jitter_max: Duration::ZERO,
        ..OAuthClientConfig::new(
            TokenEndpoint::Direct(format!("{token_base}/token").parse().expect("a token URL")),
            "eb-sdk-test",
            ClientCredentials::SecretBasic(SecretString::new(secret)),
        )
    })
    .expect("build the token provider")
}

#[tokio::test]
async fn a_rest_broker_with_a_token_provider_sends_the_providers_current_bearer_on_every_call() {
    use crate::models::TopicQuery;

    let (token_base, token_requests) = token_server().await;
    let (base_url, seen) = topics_server().await;
    let tokens = provider(&token_base, "test-secret");
    let broker = RestBroker::new(base_url)
        .expect("build the client")
        .with_token_provider(tokens.clone())
        .expect("rebuild the client with the provider");
    let ctx = context_with_bearer("ctx-token");

    let (first, invalidated, second) = tokio::time::timeout(BOUND, async {
        let first = broker.list_topics(&ctx, TopicQuery::default()).await;
        let invalidated = tokens.invalidate().await;
        let second = broker.list_topics(&ctx, TopicQuery::default()).await;
        (first, invalidated, second)
    })
    .await
    .expect("the calls end within the bound");

    let first = first.expect("the first call succeeds");
    invalidated.expect("the provider fetches a new token");
    let second = second.expect("the second call succeeds");
    let ([], []) = (first.items.as_slice(), second.items.as_slice()) else {
        panic!("an empty page lists no topic, got {first:?} and {second:?}");
    };
    assert_eq!(
        recorded(&seen),
        vec![
            Some("Bearer tok-1".to_owned()),
            Some("Bearer tok-2".to_owned())
        ]
    );
    assert_eq!(token_requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_provider_bearer_survives_a_later_sync_wait_change() {
    use crate::models::TopicQuery;

    let (token_base, _) = token_server().await;
    let (base_url, seen) = topics_server().await;
    let broker = RestBroker::new(base_url)
        .expect("build the client")
        .with_token_provider(provider(&token_base, "test-secret"))
        .expect("rebuild the client with the provider")
        .with_sync_wait(Duration::from_secs(10))
        .expect("rebuild the client with a new sync wait");

    let topics = tokio::time::timeout(
        BOUND,
        broker.list_topics(&context_with_bearer("ctx-token"), TopicQuery::default()),
    )
    .await
    .expect("the call ends within the bound")
    .expect("an empty page is a success");

    let [] = topics.items.as_slice() else {
        panic!("an empty page lists no topic, got {topics:?}");
    };
    assert_eq!(recorded(&seen), vec![Some("Bearer tok-1".to_owned())]);
}

/// One SSE topology event, as the broker frames it.
const TOPOLOGY_EVENT: &str =
    "event: topology\ndata: {\"kind\":\"topology\",\"topology_version\":2,\"assigned\":[]}\n\n";

/// The first open streams a topology frame and holds the connection until the test
/// releases it, then ends without a terminal frame, so the client reconnects; the
/// reconnect is answered `404`, which ends the stream.
#[tokio::test]
async fn a_stream_reconnect_sends_the_token_providers_current_bearer() {
    use axum::body::Body;
    use axum::response::IntoResponse;
    use axum::routing::get;
    use futures_util::StreamExt;
    use tokio::sync::oneshot;

    let (token_base, token_requests) = token_server().await;
    let (release, released) = oneshot::channel::<()>();
    // The first open takes the receiver; every later open finds none.
    let first_open = Arc::new(Mutex::new(Some(released)));
    let seen: SeenAuthorization = Arc::default();
    let recorder = Arc::clone(&seen);
    let base_url = serve(Router::new().route(
        "/event-broker/v1/events:sse",
        get(move |headers: HeaderMap| {
            let recorder = Arc::clone(&recorder);
            let first_open = Arc::clone(&first_open);
            async move {
                recorder
                    .lock()
                    .expect("the recorder lock")
                    .push(authorization(&headers));
                let Some(released) = first_open.lock().expect("the open lock").take() else {
                    return StatusCode::NOT_FOUND.into_response();
                };
                let body = async_stream::stream! {
                    yield Ok::<_, std::convert::Infallible>(Bytes::from_static(
                        TOPOLOGY_EVENT.as_bytes(),
                    ));
                    released.await.ok();
                };
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    Body::from_stream(body),
                )
                    .into_response()
            }
        }),
    ))
    .await;
    let tokens = provider(&token_base, "test-secret");
    let broker = RestBroker::new(base_url)
        .expect("build the client")
        .with_stream_transport(StreamTransport::Sse)
        .with_token_provider(tokens.clone())
        .expect("rebuild the client with the provider");
    let ctx = context_with_bearer("ctx-token");

    let (first, invalidated, second) = tokio::time::timeout(BOUND, async {
        let mut frames = broker
            .stream(&ctx, SubscriptionId(uuid::Uuid::from_u128(0x1923)))
            .await
            .expect("the stream is built before any request");
        let first = frames.next().await;
        let invalidated = tokens.invalidate().await;
        release
            .send(())
            .expect("the first open still holds its body");
        let second = frames.next().await;
        (first, invalidated, second)
    })
    .await
    .expect("the reads end within the bound");

    let Some(Ok(WireFrame::Topology {
        topology_version,
        assigned,
    })) = first
    else {
        panic!("the first item is the topology frame, got {first:?}");
    };
    assert_eq!((topology_version, assigned.len()), (2, 0));
    invalidated.expect("the provider fetches a new token");
    let Some(Err(EventBrokerError::Transport(text))) = second else {
        panic!("the 404 reconnect ends the stream with a transport error, got {second:?}");
    };
    assert_eq!(text, "broker returned 404 with an unrecognized body");
    assert_eq!(
        recorded(&seen),
        vec![
            Some("Bearer tok-1".to_owned()),
            Some("Bearer tok-2".to_owned())
        ]
    );
    assert_eq!(token_requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_token_the_provider_cannot_get_fails_the_call_before_any_request() {
    let (token_base, token_requests) = refusing_token_server().await;
    let (base_url, prefer) = publish_server(vec![StatusCode::ACCEPTED]).await;

    let probe = provider(&token_base, PLANTED_SECRET);
    let probed = tokio::time::timeout(BOUND, probe.get())
        .await
        .expect("the token request ends within the bound");
    // Stopped, so its backoff retry cannot add a token request.
    tokio::time::timeout(BOUND, probe.shutdown())
        .await
        .expect("the provider stops within the bound");
    let Err(probe_error) = probed else {
        panic!("a refused token request fails the get, got {probed:?}");
    };
    let probe_text = probe_error.to_string();
    assert!(!probe_text.contains(PLANTED_SECRET), "{probe_text}");
    assert!(!probe_text.contains(PLANTED_BODY), "{probe_text}");

    let tokens = provider(&token_base, PLANTED_SECRET);
    let broker = RestBroker::new(base_url)
        .expect("build the client")
        .with_token_provider(tokens.clone())
        .expect("rebuild the client with the provider");
    let published = tokio::time::timeout(
        BOUND,
        broker.publish(
            &context_with_bearer("ctx-token"),
            &publishable(),
            Ack::Accepted,
        ),
    )
    .await
    .expect("the publish ends within the bound");
    tokio::time::timeout(BOUND, tokens.shutdown())
        .await
        .expect("the provider stops within the bound");

    let Err(EventBrokerError::Transport(text)) = published else {
        panic!("a token the provider cannot get is a transport error, got {published:?}");
    };
    assert_eq!(
        text,
        format!("Transport error: OAuth2 token HTTP 401 Unauthorized ({token_base}/token)")
    );
    assert!(!text.contains(PLANTED_SECRET), "{text}");
    assert!(!text.contains(PLANTED_BODY), "{text}");
    assert_eq!(seen(&prefer), Vec::<Option<String>>::new());
    assert_eq!(token_requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn a_provider_client_never_attaches_the_contexts_bearer_by_hand() {
    let (token_base, _) = token_server().await;
    let ctx = context_with_bearer("ctx-token");
    let with_provider = RestBroker::new("http://127.0.0.1:1")
        .expect("build the client")
        .with_token_provider(provider(&token_base, "test-secret"))
        .expect("rebuild the client with the provider");
    let without_provider = RestBroker::new("http://127.0.0.1:1").expect("build the client");

    assert_eq!(
        (
            with_provider
                .context_bearer(&ctx)
                .map(|token| token.expose_secret().to_owned()),
            without_provider
                .context_bearer(&ctx)
                .map(|token| token.expose_secret().to_owned()),
        ),
        (None, Some("ctx-token".to_owned()))
    );
}

#[tokio::test]
async fn the_wire_log_names_a_provider_bearer_as_redacted() {
    let (token_base, _) = token_server().await;
    let with_provider = RestBroker::new("http://127.0.0.1:1")
        .expect("build the client")
        .with_token_provider(provider(&token_base, "test-secret"))
        .expect("rebuild the client with the provider");
    let without_provider = RestBroker::new("http://127.0.0.1:1").expect("build the client");

    assert_eq!(
        (
            with_provider.authorization_label(&context_without_bearer()),
            without_provider.authorization_label(&context_with_bearer("ctx-token")),
            without_provider.authorization_label(&context_without_bearer()),
        ),
        ("Bearer <redacted>", "Bearer <redacted>", "<none>")
    );
}

/// Serves `GET /event-broker/v1/events:sse` and records each open's `Authorization`
/// header, in order. The first open streams a topology frame and ends at once without
/// a terminal frame, so the client reconnects; every later open is answered `404`,
/// which ends the stream.
async fn sse_server_that_drops_once() -> (String, SeenAuthorization) {
    use axum::body::Body;
    use axum::response::IntoResponse;
    use axum::routing::get;

    let opens = Arc::new(AtomicUsize::new(0));
    let seen: SeenAuthorization = Arc::default();
    let recorder = Arc::clone(&seen);
    let base_url = serve(Router::new().route(
        "/event-broker/v1/events:sse",
        get(move |headers: HeaderMap| {
            let recorder = Arc::clone(&recorder);
            let opens = Arc::clone(&opens);
            async move {
                recorder
                    .lock()
                    .expect("the recorder lock")
                    .push(authorization(&headers));
                if opens.fetch_add(1, Ordering::SeqCst) > 0 {
                    return StatusCode::NOT_FOUND.into_response();
                }
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    Body::from(TOPOLOGY_EVENT),
                )
                    .into_response()
            }
        }),
    ))
    .await;
    (base_url, seen)
}

/// A client without a token provider attaches the context's bearer to the first
/// connect and to the reconnect after the connection drops.
#[tokio::test]
async fn a_stream_without_a_token_provider_sends_the_contexts_bearer_on_every_connect() {
    use futures_util::StreamExt;

    let (base_url, seen) = sse_server_that_drops_once().await;
    let broker = RestBroker::new(base_url)
        .expect("build the client")
        .with_stream_transport(StreamTransport::Sse);
    let ctx = context_with_bearer("ctx-token");

    let (first, second) = tokio::time::timeout(BOUND, async {
        let mut frames = broker
            .stream(&ctx, SubscriptionId(uuid::Uuid::from_u128(0x1923)))
            .await
            .expect("the stream is built before any request");
        let first = frames.next().await;
        let second = frames.next().await;
        (first, second)
    })
    .await
    .expect("the reads end within the bound");

    let Some(Ok(WireFrame::Topology {
        topology_version,
        assigned,
    })) = first
    else {
        panic!("the first item is the topology frame, got {first:?}");
    };
    assert_eq!((topology_version, assigned.len()), (2, 0));
    let Some(Err(EventBrokerError::Transport(text))) = second else {
        panic!("the 404 reconnect ends the stream with a transport error, got {second:?}");
    };
    assert_eq!(text, "broker returned 404 with an unrecognized body");
    assert_eq!(
        recorded(&seen),
        vec![
            Some("Bearer ctx-token".to_owned()),
            Some("Bearer ctx-token".to_owned())
        ]
    );
}

/// A client without a token provider, given a context with no bearer, opens the stream
/// with no `Authorization` header, on the first connect and on the reconnect.
#[tokio::test]
async fn a_stream_whose_context_has_no_bearer_sends_no_authorization_header() {
    use futures_util::StreamExt;

    let (base_url, seen) = sse_server_that_drops_once().await;
    let broker = RestBroker::new(base_url)
        .expect("build the client")
        .with_stream_transport(StreamTransport::Sse);
    let ctx = context_without_bearer();

    let (first, second) = tokio::time::timeout(BOUND, async {
        let mut frames = broker
            .stream(&ctx, SubscriptionId(uuid::Uuid::from_u128(0x1923)))
            .await
            .expect("the stream is built before any request");
        let first = frames.next().await;
        let second = frames.next().await;
        (first, second)
    })
    .await
    .expect("the reads end within the bound");

    let Some(Ok(WireFrame::Topology {
        topology_version,
        assigned,
    })) = first
    else {
        panic!("the first item is the topology frame, got {first:?}");
    };
    assert_eq!((topology_version, assigned.len()), (2, 0));
    let Some(Err(EventBrokerError::Transport(text))) = second else {
        panic!("the 404 reconnect ends the stream with a transport error, got {second:?}");
    };
    assert_eq!(text, "broker returned 404 with an unrecognized body");
    assert_eq!(recorded(&seen), vec![None, None]);
}
