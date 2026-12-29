//! Router-level tests: the `SecurityContext` the gateway injects in production
//! is injected with an `Extension` layer.

use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::{Extension, Router};
use serde_json::{Value, json};
use toolkit::api::OpenApiRegistryImpl;
use toolkit_security::SecurityContext;
use tower::ServiceExt;
use uuid::Uuid;

use crate::api::rest::routes::register_routes;
use crate::test_support::{
    AllowResolver, DenyResolver, IntakeFixture, chat_record, idle_profile, inmem_db,
    settings_service,
};

const PATH: &str = "/construct/v1/records";

async fn router_with(fixture: &IntakeFixture) -> Router {
    let db = inmem_db().await;
    let intake = Arc::new(fixture.build(&db));
    let ctx = SecurityContext::builder()
        .subject_id(Uuid::new_v4())
        .subject_tenant_id(Uuid::new_v4())
        .build()
        .unwrap();
    let settings = Arc::new(settings_service(&db, Arc::new(AllowResolver), true));
    let profile = idle_profile(&db, Arc::new(AllowResolver));
    register_routes(
        Router::new(),
        &OpenApiRegistryImpl::new(),
        intake,
        settings,
        profile,
    )
    .layer(Extension(ctx))
}

struct Answer {
    status: StatusCode,
    content_type: Option<String>,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or(Value::Null)
    }

    fn is_problem(&self) -> bool {
        self.content_type
            .as_deref()
            .is_some_and(|v| v.starts_with("application/problem+json"))
    }
}

async fn send(router: Router, uri: &str, body: &str, content_type: Option<&str>) -> Answer {
    let mut builder = Request::builder().method(Method::POST).uri(uri);
    if let Some(content_type) = content_type {
        builder = builder.header(header::CONTENT_TYPE, content_type);
    }
    let response = router
        .oneshot(builder.body(Body::from(body.to_owned())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Answer {
        status,
        content_type,
        body: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

async fn post(router: Router, tenant: Uuid, record: &Value) -> Answer {
    send(
        router,
        &format!("{PATH}?tenant={tenant}"),
        &record.to_string(),
        Some("application/json"),
    )
    .await
}

#[tokio::test]
async fn a_received_record_gets_202() {
    let router = router_with(&IntakeFixture::default()).await;

    let answer = post(
        router,
        Uuid::new_v4(),
        &chat_record(Uuid::new_v4(), "p", "v"),
    )
    .await;

    assert_eq!(answer.status, StatusCode::ACCEPTED, "body: {}", answer.body);
    assert_eq!(answer.json(), json!({ "outcome": "received" }));
}

#[tokio::test]
async fn a_repeat_gets_200() {
    let router = router_with(&IntakeFixture::default()).await;
    let (tenant, record) = (Uuid::new_v4(), chat_record(Uuid::new_v4(), "p", "v"));
    let first = post(router.clone(), tenant, &record).await;
    assert_eq!(first.status, StatusCode::ACCEPTED, "body: {}", first.body);

    let again = post(router, tenant, &record).await;

    assert_eq!(again.status, StatusCode::OK, "body: {}", again.body);
    assert_eq!(again.json(), json!({ "outcome": "repeat" }));
}

#[tokio::test]
async fn a_refused_record_gets_422_naming_type_place_and_rule() {
    let router = router_with(&IntakeFixture::default()).await;
    let mut record = chat_record(Uuid::new_v4(), "p", "v");
    record["payload"]["role"] = json!("system");

    let answer = post(router, Uuid::new_v4(), &record).await;

    assert_eq!(
        answer.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "body: {}",
        answer.body
    );
    assert!(
        answer.is_problem(),
        "content type: {:?}",
        answer.content_type
    );
    let body = answer.json();
    let violation = &body["context"]["field_violations"][0];
    assert_eq!(violation["field"], "/payload/role", "body: {body}");
    assert_eq!(violation["description"], "enum");
    assert_eq!(violation["reason"], "SCHEMA_VIOLATION");
    assert!(
        answer.body.contains(construct_sdk::gts::CHAT_MESSAGE_TYPE),
        "the type is named: {body}"
    );
}

#[tokio::test]
async fn a_record_with_an_id_gets_422() {
    let router = router_with(&IntakeFixture::default()).await;
    let mut record = chat_record(Uuid::new_v4(), "p", "v");
    record["id"] =
        json!("gts.cf.connectors.core.record.v1~cf.construct.chat.message.v1~a.b.c.d.v1");

    let answer = post(router, Uuid::new_v4(), &record).await;

    assert_eq!(
        answer.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "body: {}",
        answer.body
    );
    assert_eq!(
        answer.json()["context"]["field_violations"][0]["reason"],
        "ID_IN_PUSH"
    );
}

/// Exercise the tenant REST client before mapping the failure at record intake.
/// A silent gateway must hit the SDK timeout before Construct's 5 s lookup limit.
async fn intake_through_gateway(reply: Option<(StatusCode, &'static str)>) -> Answer {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use toolkit::ClientHub;
    use toolkit::contract_support::runtime::config::{ClientConfig, RetryConfig};
    use types_registry_sdk::{TENANT_BASE_PATH, TypesRegistryApi, TypesRegistryApiRestClient};

    use crate::infra::record_types::RegistryRecordTypes;

    let called = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&called);
    let registry = Router::new().route(
        &format!("{TENANT_BASE_PATH}/entities:batchGet"),
        axum::routing::post(move || async move {
            seen.store(true, Ordering::Relaxed);
            match reply {
                Some(response) => response,
                None => std::future::pending().await,
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = ClientConfig::new(format!("http://{}", listener.local_addr().unwrap()))
        .with_require_tls(false)
        .with_retry(RetryConfig::off())
        .with_timeout(if reply.is_none() {
            Duration::from_millis(250)
        } else {
            Duration::from_secs(2)
        });
    let server = tokio::spawn(async move { axum::serve(listener, registry).await.unwrap() });

    let hub = Arc::new(ClientHub::new());
    let client = TypesRegistryApiRestClient::new(config).unwrap();
    hub.register::<dyn TypesRegistryApi>(Arc::new(client));
    let fixture = IntakeFixture {
        types: Arc::new(RegistryRecordTypes::new(hub).unwrap()),
        ..IntakeFixture::default()
    };
    let router = router_with(&fixture).await;
    let record = chat_record(Uuid::new_v4(), "p", "v");
    let answer = tokio::time::timeout(
        Duration::from_secs(3),
        post(router, Uuid::new_v4(), &record),
    )
    .await
    .expect("the REST client must finish before the outer lookup timeout");
    server.abort();
    assert!(
        called.load(Ordering::Relaxed),
        "expected a tenant batch read"
    );
    assert!(fixture.received().is_empty());
    assert!(answer.is_problem(), "{}", answer.body);
    assert!(!answer.body.contains("private gateway detail"));
    answer
}

#[tokio::test]
async fn remote_registry_gateway_failures_reach_record_intake() {
    let unavailable = StatusCode::SERVICE_UNAVAILABLE;
    let internal = StatusCode::INTERNAL_SERVER_ERROR;
    let detail = "private gateway detail";
    for (status, body, expected) in [
        (StatusCode::TOO_MANY_REQUESTS, "", unavailable),
        (StatusCode::TOO_MANY_REQUESTS, detail, unavailable),
        (StatusCode::SERVICE_UNAVAILABLE, detail, unavailable),
        (StatusCode::GATEWAY_TIMEOUT, "", unavailable),
        (StatusCode::GATEWAY_TIMEOUT, detail, unavailable),
        (StatusCode::BAD_GATEWAY, detail, internal),
    ] {
        let answer = intake_through_gateway(Some((status, body))).await;
        assert_eq!(answer.status, expected, "gateway {status}: {}", answer.body);
    }
}

#[tokio::test]
async fn remote_registry_client_timeout_returns_503_at_record_intake() {
    let answer = intake_through_gateway(None).await;
    assert_eq!(
        answer.status,
        StatusCode::SERVICE_UNAVAILABLE,
        "{}",
        answer.body
    );
}

#[tokio::test]
async fn a_connector_without_permission_gets_403() {
    let fixture = IntakeFixture {
        resolver: Arc::new(DenyResolver),
        ..IntakeFixture::default()
    };
    let router = router_with(&fixture).await;

    let answer = post(
        router,
        Uuid::new_v4(),
        &chat_record(Uuid::new_v4(), "p", "v"),
    )
    .await;

    assert_eq!(
        answer.status,
        StatusCode::FORBIDDEN,
        "body: {}",
        answer.body
    );
    assert!(answer.is_problem());
}

#[tokio::test]
async fn a_request_without_a_tenant_gets_a_problem_and_takes_nothing() {
    let fixture = IntakeFixture::default();
    let router = router_with(&fixture).await;
    let record = chat_record(Uuid::new_v4(), "p", "v").to_string();

    let missing = send(router.clone(), PATH, &record, Some("application/json")).await;
    let malformed = send(
        router,
        &format!("{PATH}?tenant=not-a-uuid"),
        &record,
        Some("application/json"),
    )
    .await;

    for answer in [missing, malformed] {
        assert_eq!(
            answer.status,
            StatusCode::BAD_REQUEST,
            "body: {}",
            answer.body
        );
        assert!(
            answer.is_problem(),
            "content type: {:?}",
            answer.content_type
        );
    }
    assert!(fixture.received().is_empty());
}

#[tokio::test]
async fn a_body_that_is_not_json_gets_a_problem() {
    let router = router_with(&IntakeFixture::default()).await;
    let uri = format!("{PATH}?tenant={}", Uuid::new_v4());

    let malformed = send(router.clone(), &uri, "{not json", Some("application/json")).await;
    let untyped = send(router, &uri, "{}", None).await;

    assert_eq!(
        malformed.status,
        StatusCode::BAD_REQUEST,
        "body: {}",
        malformed.body
    );
    assert!(malformed.is_problem());
    assert_eq!(
        untyped.status,
        StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "body: {}",
        untyped.body
    );
    assert!(untyped.is_problem());
}

#[tokio::test]
async fn until_the_planner_exists_a_record_gets_202_and_a_resend_200() {
    let fixture = IntakeFixture {
        dropping: true,
        ..IntakeFixture::default()
    };
    let router = router_with(&fixture).await;
    let (tenant, record) = (Uuid::new_v4(), chat_record(Uuid::new_v4(), "p", "v"));

    let first = post(router.clone(), tenant, &record).await;
    let again = post(router, tenant, &record).await;

    assert_eq!(first.status, StatusCode::ACCEPTED, "body: {}", first.body);
    assert_eq!(again.status, StatusCode::OK, "body: {}", again.body);
    assert_eq!(fixture.events.dropped.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn every_record_answer_carries_the_security_headers() {
    let router = router_with(&IntakeFixture::default()).await;
    let received = chat_record(Uuid::new_v4(), "p", "v");
    let mut refused = chat_record(Uuid::new_v4(), "p", "w");
    refused["payload"]["role"] = json!("system");

    for (record, status) in [
        (received, StatusCode::ACCEPTED),
        (refused, StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let request = Request::builder()
            .method(Method::POST)
            .uri(format!("{PATH}?tenant={}", Uuid::new_v4()))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(record.to_string()))
            .unwrap();
        let response = router.clone().oneshot(request).await.unwrap();

        assert_eq!(response.status(), status);
        for (name, value) in crate::test_support::SECURITY_HEADERS {
            assert_eq!(
                response.headers().get(name).and_then(|v| v.to_str().ok()),
                Some(value),
                "{name} on {status}"
            );
        }
    }
}
