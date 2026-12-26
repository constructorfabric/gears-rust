#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode},
    middleware::from_fn,
    response::IntoResponse,
    routing::get,
};
use serde_json::json;
use toolkit::{
    Gear, api::OperationBuilder, config::ConfigProvider, context::GearCtx,
    contracts::ApiGatewayCapability,
};
use tower::util::ServiceExt;
use tower_http::request_id::{PropagateRequestIdLayer, SetRequestIdLayer};
use tracing_subscriber::layer::SubscriberExt;
use uuid::Uuid;

use api_gateway::middleware::request_id::{MakeReqId, header};

/// Captured access log event fields.
#[derive(Debug, Default, Clone)]
struct CapturedEvent {
    target: String,
    fields: std::collections::HashMap<String, String>,
}

/// A tracing layer that captures events with target `access_log`.
#[derive(Clone, Default)]
struct CapturingLayer {
    events: Arc<Mutex<Vec<CapturedEvent>>>,
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CapturingLayer {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if event.metadata().target() != "access_log" {
            return;
        }
        let mut captured = CapturedEvent {
            target: event.metadata().target().to_owned(),
            ..Default::default()
        };
        let mut visitor = FieldVisitor(&mut captured.fields);
        event.record(&mut visitor);
        self.events.lock().unwrap().push(captured);
    }
}

struct FieldVisitor<'a>(&'a mut std::collections::HashMap<String, String>);

impl tracing::field::Visit for FieldVisitor<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name().to_owned(), format!("{value:?}"));
    }
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.insert(field.name().to_owned(), value.to_owned());
    }
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.0.insert(field.name().to_owned(), value.to_string());
    }
    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.0.insert(field.name().to_owned(), value.to_string());
    }
}

fn test_app() -> Router {
    let x_request_id = header();

    Router::new()
        .route("/test", get(handler_ok))
        .route("/error", get(handler_err))
        .layer(from_fn(
            api_gateway::middleware::access_log::access_log_middleware,
        ))
        .layer(from_fn(
            api_gateway::middleware::request_id::push_req_id_to_extensions,
        ))
        .layer(PropagateRequestIdLayer::new(x_request_id.clone()))
        .layer(SetRequestIdLayer::new(x_request_id, MakeReqId))
}

async fn handler_ok() -> impl IntoResponse {
    "ok"
}

async fn handler_err() -> impl IntoResponse {
    StatusCode::INTERNAL_SERVER_ERROR
}

/// Run a request against the test app with the capturing layer active.
///
/// The response body is fully consumed so that the counting-body wrapper
/// emits the access log before we return.
async fn run_with_capture(req: Request<Body>) -> (StatusCode, Vec<CapturedEvent>) {
    let layer = CapturingLayer::default();
    let events = layer.events.clone();

    let subscriber = tracing_subscriber::registry().with(layer);
    keep_interest_shared();
    let _guard = tracing::subscriber::set_default(subscriber);

    let app = test_app();
    let response = app.oneshot(req).await.unwrap();
    let status = response.status();

    // Consume the body so the CountingBody emits the access log.
    let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();

    let captured = events.lock().unwrap().clone();
    (status, captured)
}

/// Like `run_with_capture` but also returns the response body bytes and headers.
async fn run_with_capture_full(
    req: Request<Body>,
) -> (
    StatusCode,
    axum::http::HeaderMap,
    bytes::Bytes,
    Vec<CapturedEvent>,
) {
    let layer = CapturingLayer::default();
    let events = layer.events.clone();

    let subscriber = tracing_subscriber::registry().with(layer);
    keep_interest_shared();
    let _guard = tracing::subscriber::set_default(subscriber);

    let app = test_app();
    let response = app.oneshot(req).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();

    let captured = events.lock().unwrap().clone();
    (status, headers, body, captured)
}

#[tokio::test]
async fn emits_access_log_with_expected_fields() {
    let req = Request::builder()
        .uri("/test?q=1")
        .header("x-request-id", "test-rid-42")
        .header("user-agent", "TestAgent/1.0")
        .header("content-length", "128")
        .body(Body::empty())
        .unwrap();

    let (status, events) = run_with_capture(req).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(events.len(), 1, "expected exactly one access_log event");

    let e = &events[0];
    assert_eq!(e.target, "access_log");
    assert_eq!(e.fields.get("method").unwrap(), "GET");
    // Query values are redacted; parameter names are kept.
    assert_eq!(e.fields.get("uri").unwrap(), "/test?q=<redacted>");
    assert_eq!(e.fields.get("request_id").unwrap(), "test-rid-42");
    assert_eq!(e.fields.get("content_length").unwrap(), "128");
    assert_eq!(e.fields.get("user_agent").unwrap(), "TestAgent/1.0");
    assert_eq!(e.fields.get("status").unwrap(), "200");
    assert_eq!(e.fields.get("msg").unwrap(), "response completed");

    // duration fields are present and non-negative
    assert!(e.fields.contains_key("duration_ms"));
    assert!(e.fields.contains_key("duration"));
    assert!(e.fields.contains_key("pid"));
    assert!(e.fields.contains_key("bytes_sent"));
}

#[tokio::test]
async fn captures_error_status() {
    let req = Request::builder()
        .uri("/error")
        .header("x-request-id", "err-1")
        .body(Body::empty())
        .unwrap();

    let (status, events) = run_with_capture(req).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].fields.get("status").unwrap(), "500");
    assert_eq!(events[0].fields.get("request_id").unwrap(), "err-1");
}

#[tokio::test]
async fn generates_request_id_when_missing() {
    let req = Request::builder().uri("/test").body(Body::empty()).unwrap();

    let (_, events) = run_with_capture(req).await;

    assert_eq!(events.len(), 1);
    let rid = events[0].fields.get("request_id").unwrap();
    assert!(!rid.is_empty(), "request_id should be auto-generated");
}

#[tokio::test]
async fn does_not_emit_its_own_trace_id_field() {
    // Even with an incoming `traceparent`, the access log must not emit its
    // own `trace_id` event field: the JSON log-correlation formatter splices
    // the live span's `trace_id` onto the top level of the record, and a
    // second, middleware-supplied field would only duplicate and contradict
    // it (empty when the client sends no `traceparent`).
    let req = Request::builder()
        .uri("/test")
        .header(
            "traceparent",
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
        )
        .body(Body::empty())
        .unwrap();

    let (_, events) = run_with_capture(req).await;

    assert_eq!(events.len(), 1);
    assert!(
        !events[0].fields.contains_key("trace_id"),
        "access log must not carry its own trace_id field"
    );
}

/// Records, per `access_log` event, the trace id of the `OTel` context current
/// at emit time — exactly what the log-correlation formatter reads to splice.
#[derive(Clone, Default)]
struct TraceIdProbe(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for TraceIdProbe {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        use opentelemetry::trace::TraceContextExt as _;
        if event.metadata().target() != "access_log" {
            return;
        }
        let cx = opentelemetry::Context::current();
        let span_context = cx.span().span_context().clone();
        let id = if span_context.is_valid() {
            span_context.trace_id().to_string()
        } else {
            String::new()
        };
        self.0.lock().unwrap().push(id);
    }
}

/// Drive one request through `test_app()` under an `OTel` layer plus a
/// `TraceIdProbe`, returning the trace id of the request span and the ids the
/// probe captured at emit time. `consume_body` selects the normal
/// body-complete path (`true`) vs. the client-disconnect drop path (`false`).
async fn run_with_otel_probe(consume_body: bool) -> (String, Vec<String>) {
    use opentelemetry::trace::{TraceContextExt as _, TracerProvider as _};
    use tracing::Instrument as _;
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;
    use tracing_subscriber::layer::SubscriberExt as _;

    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder().build();
    let tracer = provider.tracer("access-log-probe-test");

    let probe = TraceIdProbe::default();
    let captured = probe.0.clone();
    let subscriber = tracing_subscriber::registry()
        .with(tracing_opentelemetry::layer().with_tracer(tracer))
        .with(probe);
    keep_interest_shared();
    let _guard = tracing::subscriber::set_default(subscriber);

    let req = Request::builder().uri("/test").body(Body::empty()).unwrap();

    let span = tracing::info_span!("otel_probe_test");
    let response = test_app()
        .oneshot(req)
        .instrument(span.clone())
        .await
        .unwrap();

    // The trace the request actually ran in, read off the span's OTel context.
    let expected = span.context().span().span_context().trace_id().to_string();

    if consume_body {
        // Normal completion: fully stream the body so `poll_frame` -> `emit`
        // fires inside the request span.
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
    } else {
        // Client disconnect: drop the response without consuming its body,
        // firing `CountingBody::drop` -> `emit` outside the request span.
        drop(response);
    }

    let ids = captured.lock().unwrap().clone();
    (expected, ids)
}

/// The access log resolves its `trace_id` from the top-level splice the
/// log-correlation formatter adds, which reads the `OTel` context current *when
/// the event is emitted*. On the client-disconnect path the body is dropped
/// outside the request span (`CountingBody::drop`), so the middleware snapshots
/// the `OTel` context at request time and re-attaches it in `emit`. This asserts
/// the id current at emit time is *the request's own trace id* — not merely some
/// valid id — so a regression that started a fresh root span on the drop path
/// would fail here.
#[tokio::test]
async fn splices_trace_id_on_client_disconnect_drop_path() {
    let (expected, ids) = run_with_otel_probe(false).await;

    assert_eq!(
        ids.len(),
        1,
        "exactly one access_log event on the drop path"
    );
    assert_eq!(
        ids[0], expected,
        "the request's trace id must be current when the access log is emitted \
         from the drop path"
    );
}

/// Every real request reaches `emit` through `poll_frame` when the body
/// completes normally, so the trace context must also be correct there — the
/// drop-path test alone does not cover it. Assert the request's own trace id is
/// current at emit time on the normal completion path.
#[tokio::test]
async fn splices_trace_id_on_normal_completion_path() {
    let (expected, ids) = run_with_otel_probe(true).await;

    assert_eq!(
        ids.len(),
        1,
        "exactly one access_log event on the normal path"
    );
    assert_eq!(
        ids[0], expected,
        "the request's trace id must be current when the access log is emitted \
         on the normal completion path"
    );
}

#[tokio::test]
async fn does_not_alter_response() {
    let req = Request::builder()
        .uri("/test")
        .header("x-request-id", "passthrough")
        .body(Body::empty())
        .unwrap();

    let (status, headers, body, _events) = run_with_capture_full(req).await;

    assert_eq!(status, StatusCode::OK);
    // x-request-id is propagated by PropagateRequestIdLayer, not altered by access_log
    assert_eq!(
        headers.get("x-request-id").unwrap().to_str().unwrap(),
        "passthrough"
    );
    assert_eq!(&body[..], b"ok");
}

#[tokio::test]
async fn logs_uri_with_query_string_values_redacted() {
    // Secrets passed as query parameters must not be persisted in the access
    // log: parameter names are kept for debuggability, values are redacted.
    let req = Request::builder()
        .uri("/test?user=mike&token=s3cret&page=1")
        .header("x-request-id", "qs-test")
        .body(Body::empty())
        .unwrap();

    let (_, events) = run_with_capture(req).await;

    assert_eq!(events.len(), 1);
    let uri = events[0].fields.get("uri").unwrap();
    assert_eq!(
        uri,
        "/test?user=<redacted>&token=<redacted>&page=<redacted>"
    );
    assert!(
        !uri.contains("s3cret"),
        "query values must not appear verbatim in the access log: {uri}"
    );
}

#[tokio::test]
async fn logs_uri_redacts_bare_query_segments() {
    // A bare segment (no `=`) has no parameter name, so it must be redacted
    // whole — otherwise a secret appended without a key would leak verbatim.
    let req = Request::builder()
        .uri("/test?s3cretflag&page=1")
        .header("x-request-id", "bare-qs")
        .body(Body::empty())
        .unwrap();

    let (_, events) = run_with_capture(req).await;

    assert_eq!(events.len(), 1);
    let uri = events[0].fields.get("uri").unwrap();
    assert_eq!(uri, "/test?<redacted>&page=<redacted>");
    assert!(
        !uri.contains("s3cretflag"),
        "bare query segments must not appear verbatim in the access log: {uri}"
    );
}

#[tokio::test]
async fn logs_uri_without_query_string() {
    let req = Request::builder()
        .uri("/test")
        .header("x-request-id", "no-qs")
        .body(Body::empty())
        .unwrap();

    let (_, events) = run_with_capture(req).await;

    assert_eq!(events.len(), 1);
    assert_eq!(events[0].fields.get("uri").unwrap(), "/test");
}

#[tokio::test]
async fn defaults_for_missing_headers() {
    let req = Request::builder().uri("/test").body(Body::empty()).unwrap();
    // No x-request-id, no user-agent, no content-length, no traceparent

    let (_, events) = run_with_capture(req).await;

    assert_eq!(events.len(), 1);
    let e = &events[0];
    assert_eq!(e.fields.get("content_length").unwrap(), "0");
    assert_eq!(e.fields.get("user_agent").unwrap(), "");
    // No `ClientIp` extension (this stack has no client-address layer).
    assert_eq!(e.fields.get("client_ip").unwrap(), "");
    // No `trace_id` event field is emitted at all — not even an empty string.
    // The formatter owns that name via the top-level splice.
    assert!(!e.fields.contains_key("trace_id"));
    // request_id is auto-generated by SetRequestIdLayer, so still non-empty
    assert!(!e.fields.get("request_id").unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// E2E test: exercises the full ApiGateway::apply_middleware_stack() via
// rest_finalize(), sending a request through the production middleware wiring
// (SetRequestIdLayer, PropagateRequestIdLayer, TraceLayer, push_req_id,
// HttpMetrics, access_log, …) and asserting the access log contains the
// expected remote_addr / remote_addr_port fields.
// ---------------------------------------------------------------------------

struct TestConfigProvider {
    config: serde_json::Value,
}

impl ConfigProvider for TestConfigProvider {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.config.get(gear)
    }
}

async fn e2e_handler() -> impl IntoResponse {
    "e2e-ok"
}

/// The production gateway router for `cfg`, with one anonymous route at
/// `/tests/v1/access-log-e2e`.
async fn e2e_app(cfg: serde_json::Value) -> anyhow::Result<Router> {
    let hub = Arc::new(toolkit::ClientHub::new());
    let ctx = GearCtx::new(
        "api-gateway",
        Uuid::new_v4(),
        Arc::new(TestConfigProvider { config: cfg }),
        hub,
        tokio_util::sync::CancellationToken::new(),
    );

    let api = api_gateway::ApiGateway::default();
    api.init(&ctx).await?;

    let router = OperationBuilder::get("/tests/v1/access-log-e2e")
        .operation_id("test:access-log-e2e")
        .summary("E2E access log test")
        .anonymous()
        .json_response(StatusCode::OK, "OK")
        .handler(get(e2e_handler))
        .register(Router::new(), &api);

    api.rest_finalize(
        &ctx,
        router,
        Arc::new(toolkit::RestHealthcheckRegistry::new()),
    )
}

#[tokio::test]
async fn e2e_full_middleware_stack_logs_remote_addr() -> anyhow::Result<()> {
    let app = e2e_app(json!({
        "api-gateway": {
            "config": {
                "bind_addr": "127.0.0.1:0",
                "cors_enabled": false,
                "auth_disabled": true,
            }
        }
    }))
    .await?;

    // Set up capturing layer for the access log.
    let layer = CapturingLayer::default();
    let events = layer.events.clone();
    let subscriber = tracing_subscriber::registry().with(layer);
    keep_interest_shared();
    let _guard = tracing::subscriber::set_default(subscriber);

    // Build a request with ConnectInfo<SocketAddr> injected to simulate
    // a real TCP connection (axum normally inserts this via
    // `into_make_service_with_connect_info`).
    let fake_addr: SocketAddr = "192.168.1.42:54321".parse().unwrap();

    let mut req = Request::builder()
        .method("GET")
        .uri("/tests/v1/access-log-e2e?q=hello")
        .header("x-request-id", "e2e-rid-99")
        .header("user-agent", "E2EAgent/2.0")
        .body(Body::empty())?;
    req.extensions_mut().insert(ConnectInfo(fake_addr));

    let response = app.oneshot(req).await?;

    assert_eq!(response.status(), StatusCode::OK);

    // x-request-id is propagated by the real PropagateRequestIdLayer.
    assert_eq!(
        response
            .headers()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok()),
        Some("e2e-rid-99"),
    );

    // Consume body to trigger CountingBody log emission.
    let body_bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    assert_eq!(&body_bytes[..], b"e2e-ok");

    let captured = events.lock().unwrap().clone();
    assert_eq!(captured.len(), 1, "expected exactly one access_log event");

    let e = &captured[0];
    assert_eq!(e.target, "access_log");
    assert_eq!(e.fields.get("method").unwrap(), "GET");
    assert_eq!(
        e.fields.get("uri").unwrap(),
        "/tests/v1/access-log-e2e?q=<redacted>"
    );
    assert_eq!(e.fields.get("request_id").unwrap(), "e2e-rid-99");
    assert_eq!(e.fields.get("user_agent").unwrap(), "E2EAgent/2.0");
    assert_eq!(e.fields.get("status").unwrap(), "200");

    // remote_addr fields populated from ConnectInfo<SocketAddr>
    assert_eq!(
        e.fields.get("remote_addr").unwrap(),
        "192.168.1.42:54321",
        "remote_addr must reflect ConnectInfo"
    );
    assert_eq!(
        e.fields.get("remote_addr_ip").unwrap(),
        "192.168.1.42",
        "remote_addr_ip must reflect ConnectInfo"
    );
    assert_eq!(
        e.fields.get("remote_addr_port").unwrap(),
        "54321",
        "remote_addr_port must reflect ConnectInfo"
    );
    // Without trusted proxies the resolved client address is the peer.
    assert_eq!(e.fields.get("client_ip").unwrap(), "192.168.1.42");

    // bytes_sent should reflect actual body size
    let bytes_sent: u64 = e.fields.get("bytes_sent").unwrap().parse().unwrap();
    assert!(
        bytes_sent > 0,
        "bytes_sent should be non-zero for a response with a body"
    );

    assert!(e.fields.contains_key("duration_ms"));
    assert!(e.fields.contains_key("duration"));
    assert!(e.fields.contains_key("pid"));

    Ok(())
}

/// Behind a reverse proxy the peer is the proxy: `client_ip` carries the
/// caller's address the gateway resolved from `X-Forwarded-For`, also for a
/// request the gateway itself refuses before any handler runs.
#[tokio::test]
async fn e2e_behind_a_trusted_proxy_logs_the_resolved_client_ip() -> anyhow::Result<()> {
    let app = e2e_app(json!({
        "api-gateway": {
            "config": {
                "bind_addr": "127.0.0.1:0",
                "cors_enabled": false,
                "auth_disabled": true,
                "trusted_proxy_hops": 1,
            }
        }
    }))
    .await?;

    let layer = CapturingLayer::default();
    let events = layer.events.clone();
    let subscriber = tracing_subscriber::registry().with(layer);
    keep_interest_shared();
    let _guard = tracing::subscriber::set_default(subscriber);

    // The proxy's own address is the peer; it appended the caller's address to
    // a header the caller had already filled with a spoofed one.
    let proxy: SocketAddr = "10.42.5.146:43210".parse().unwrap();
    for uri in ["/tests/v1/access-log-e2e", "/tests/v1/no-such-route"] {
        let mut req = Request::builder()
            .uri(uri)
            .header("x-forwarded-for", "198.51.100.1, 203.0.113.7")
            .body(Body::empty())?;
        req.extensions_mut().insert(ConnectInfo(proxy));
        let response = app.clone().oneshot(req).await?;
        let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await?;
    }

    let captured = events.lock().unwrap().clone();
    assert_eq!(
        captured.len(),
        2,
        "expected one access_log event per request"
    );
    let statuses: Vec<&str> = captured
        .iter()
        .map(|e| e.fields.get("status").unwrap().as_str())
        .collect();
    assert_eq!(statuses, ["200", "404"]);
    for e in &captured {
        assert_eq!(e.fields.get("remote_addr_ip").unwrap(), "10.42.5.146");
        assert_eq!(e.fields.get("client_ip").unwrap(), "203.0.113.7");
    }

    Ok(())
}

/// Keeps a second dispatcher registered for the whole binary. With only one, tracing-core
/// computes a callsite's interest from the registering thread's default, so a test without a
/// capture can cache `never` for a callsite another test's capture needs. Call it before
/// installing a thread-local subscriber (`set_default` / `with_default`).
fn keep_interest_shared() {
    static SHARED: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    SHARED.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
}
