//! The shared ingress observability stack on the `OoP` gear router: request
//! id, access log and HTTP metrics, with the same names as the `api-gateway`.

use super::*;
use axum::body::Bytes;
use axum::extract::ConnectInfo;
use axum::routing::{get, post};
use std::collections::HashMap;
use std::sync::Mutex;
use tracing_subscriber::layer::SubscriberExt as _;

const DEADLINE: Duration = Duration::from_secs(2);
const PEER: &str = "192.0.2.9:50000";

type Fields = HashMap<String, String>;

/// Fields of every `access_log` event, and of every `http_request` span, seen
/// while installed.
#[derive(Clone, Default)]
struct AccessLog {
    events: Arc<Mutex<Vec<Fields>>>,
    spans: Arc<Mutex<Vec<Fields>>>,
}

impl AccessLog {
    fn events(&self) -> Vec<Fields> {
        self.events.lock().unwrap().clone()
    }

    fn spans(&self) -> Vec<Fields> {
        self.spans.lock().unwrap().clone()
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for AccessLog {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() == "access_log" {
            let mut fields = Fields::new();
            event.record(&mut Visitor(&mut fields));
            self.events.lock().unwrap().push(fields);
        }
    }

    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        _: &tracing::span::Id,
        _: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if attrs.metadata().name() == "http_request" {
            let mut fields = Fields::new();
            attrs.record(&mut Visitor(&mut fields));
            self.spans.lock().unwrap().push(fields);
        }
    }
}

struct Visitor<'a>(&'a mut Fields);

impl tracing::field::Visit for Visitor<'_> {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name().to_owned(), format!("{value:?}"));
    }
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.insert(field.name().to_owned(), value.to_owned());
    }
    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.0.insert(field.name().to_owned(), value.to_string());
    }
}

fn capture() -> (AccessLog, tracing::subscriber::DefaultGuard) {
    let log = AccessLog::default();
    crate::test_tracing::keep_interest_shared();
    let guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(log.clone()));
    (log, guard)
}

fn options() -> OopServeOptions {
    // No authenticator: the unlisted routes run only in development mode.
    OopServeOptions::new(
        "observed-gear".to_owned(),
        "i-1".to_owned(),
        "http://127.0.0.1:0".to_owned(),
        "127.0.0.1:0".parse().unwrap(),
        Arc::new(E2eDirectory::default()),
    )
    .with_auth_disabled(true)
    .with_request_limits(OopRequestLimits::new(4, DEADLINE).unwrap())
}

fn routes() -> Router {
    Router::new()
        .route(
            "/items/{id}",
            get(|| async { toolkit_trace_context::current_request_id().unwrap_or_default() }),
        )
        .route("/upload", post(|body: Bytes| async move { body }))
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(DEADLINE * 5).await;
                "late"
            }),
        )
}

fn app() -> Router {
    let options = options();
    layer_gear_router(
        routes(),
        OopRoutePolicy::default(),
        options.tenant_plane(),
        DrainGuard::new(readiness(Vec::<String>::new())),
        &options,
    )
}

/// Send through the router with the listener's connect info, consume the body
/// (which emits the access log record) and return status, the `x-request-id`
/// response header and the body.
async fn send(router: Router, mut request: Request<Body>) -> (StatusCode, String, Bytes) {
    let peer: SocketAddr = PEER.parse().unwrap();
    request.extensions_mut().insert(ConnectInfo(peer));
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let request_id = response
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, request_id, body)
}

fn get_request(path: &str) -> Request<Body> {
    Request::builder().uri(path).body(Body::empty()).unwrap()
}

fn oversize_upload() -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri("/upload")
        .header("content-length", "5")
        .body(Body::from("abcde"))
        .unwrap()
}

fn field<'a>(event: &'a Fields, name: &str) -> Option<&'a str> {
    event.get(name).map(String::as_str)
}

#[tokio::test]
async fn a_request_id_is_minted_echoed_scoped_and_logged() {
    let (log, _guard) = capture();
    let (status, request_id, body) = send(app(), get_request("/items/7?token=t")).await;

    assert_eq!(status, StatusCode::OK);
    assert!(
        !request_id.is_empty(),
        "the response echoes a minted x-request-id"
    );
    assert_eq!(
        body, request_id,
        "the handler's outbound carrier holds the same id"
    );
    let events = log.events();
    assert_eq!(
        events.len(),
        1,
        "one access log record per request: {events:?}"
    );
    let event = &events[0];
    for (name, want) in [
        ("msg", "response completed"),
        ("request_id", request_id.as_str()),
        ("method", "GET"),
        ("uri", "/items/7?token=<redacted>"),
        ("remote_addr", PEER),
        ("remote_addr_ip", "192.0.2.9"),
        ("remote_addr_port", "50000"),
        ("status", "200"),
    ] {
        assert_eq!(field(event, name), Some(want), "{name}");
    }
    assert_eq!(
        field(event, "bytes_sent"),
        Some(body.len().to_string().as_str())
    );
    for name in [
        "pid",
        "content_length",
        "user_agent",
        "duration_ms",
        "duration",
    ] {
        assert!(event.contains_key(name), "{name} is present");
    }
    let spans = log.spans();
    assert_eq!(spans.len(), 1, "one request span: {spans:?}");
    assert_eq!(
        field(&spans[0], "request_id"),
        Some(request_id.as_str()),
        "the request span records the minted id"
    );
}

#[tokio::test]
async fn an_inbound_request_id_is_kept() {
    let (log, _guard) = capture();
    let request = Request::builder()
        .uri("/items/1")
        .header("x-request-id", "edge-7")
        .body(Body::empty())
        .unwrap();
    let (_, request_id, body) = send(app(), request).await;
    assert_eq!((request_id.as_str(), &body[..]), ("edge-7", &b"edge-7"[..]));
    assert_eq!(field(&log.events()[0], "request_id"), Some("edge-7"));
}

/// A body-limit `413` and a deadline `504` are answered inside the stack, so
/// they carry and log a request id like any other response.
#[tokio::test(start_paused = true)]
async fn limit_rejections_carry_and_log_the_request_id() {
    let (log, _guard) = capture();
    let (too_large, too_large_id, _) = send(app(), oversize_upload()).await;
    let (timed_out, timed_out_id, _) = send(app(), get_request("/slow")).await;

    assert_eq!(
        (too_large, timed_out),
        (StatusCode::PAYLOAD_TOO_LARGE, StatusCode::GATEWAY_TIMEOUT)
    );
    assert!(!too_large_id.is_empty() && !timed_out_id.is_empty());
    let logged: Vec<_> = log
        .events()
        .iter()
        .map(|event| {
            (
                field(event, "status").unwrap_or_default().to_owned(),
                field(event, "request_id").unwrap_or_default().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        logged,
        [
            ("413".to_owned(), too_large_id),
            ("504".to_owned(), timed_out_id)
        ]
    );
}

/// One `http.server.request.duration` data point: method, route, status, count.
#[cfg(feature = "otel")]
type Point = (String, String, String, u64);

/// Install an in-memory meter provider as the process-global one. Instruments
/// bind to it when a router is built, so call this first.
#[cfg(feature = "otel")]
fn install_meter() -> (
    opentelemetry_sdk::metrics::SdkMeterProvider,
    opentelemetry_sdk::metrics::InMemoryMetricExporter,
) {
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};

    let exporter = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder()
        .with_reader(PeriodicReader::builder(exporter.clone()).build())
        .build();
    opentelemetry::global::set_meter_provider(provider.clone());
    (provider, exporter)
}

/// The sorted duration points and the active-request values exported under
/// `gear`'s scope.
#[cfg(feature = "otel")]
fn collect(
    provider: &opentelemetry_sdk::metrics::SdkMeterProvider,
    exporter: &opentelemetry_sdk::metrics::InMemoryMetricExporter,
    gear: &str,
) -> (Vec<Point>, Vec<i64>) {
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, SumDataPoint};

    provider.force_flush().unwrap();
    let mut points = Vec::new();
    let mut active = Vec::new();
    // Each export is cumulative. Earlier periodic exports overlap the flush.
    let resource = exporter
        .get_finished_metrics()
        .unwrap()
        .pop()
        .expect("metrics after flush");
    for scope in resource.scope_metrics() {
        if scope.scope().name() != gear {
            continue;
        }
        for metric in scope.metrics() {
            match (metric.name(), metric.data()) {
                (
                    "http.server.request.duration",
                    AggregatedMetrics::F64(MetricData::Histogram(histogram)),
                ) => {
                    for point in histogram.data_points() {
                        let attrs: HashMap<String, String> = point
                            .attributes()
                            .map(|kv| (kv.key.to_string(), kv.value.to_string()))
                            .collect();
                        assert_eq!(attrs.len(), 3, "{attrs:?}");
                        points.push((
                            attrs["http.request.method"].clone(),
                            attrs["http.route"].clone(),
                            attrs["http.response.status_code"].clone(),
                            point.count(),
                        ));
                    }
                }
                ("http.server.active_requests", AggregatedMetrics::I64(MetricData::Sum(sum))) => {
                    active.extend(sum.data_points().map(SumDataPoint::value));
                }
                _ => {}
            }
        }
    }
    points.sort();
    (points, active)
}

#[cfg(feature = "otel")]
fn point(method: &str, route: &str, status: &str, count: u64) -> Point {
    (
        method.to_owned(),
        route.to_owned(),
        status.to_owned(),
        count,
    )
}

/// Check every scope, including any created by the outer router itself.
#[cfg(feature = "otel")]
fn has_duration_for_method(
    provider: &opentelemetry_sdk::metrics::SdkMeterProvider,
    exporter: &opentelemetry_sdk::metrics::InMemoryMetricExporter,
    method: &str,
) -> bool {
    use opentelemetry_sdk::metrics::data::{
        AggregatedMetrics, MetricData, ResourceMetrics, ScopeMetrics,
    };

    provider.force_flush().unwrap();
    let exports = exporter.get_finished_metrics().unwrap();
    exports
        .iter()
        .flat_map(ResourceMetrics::scope_metrics)
        .flat_map(ScopeMetrics::metrics)
        .any(|metric| {
            let (
                "http.server.request.duration",
                AggregatedMetrics::F64(MetricData::Histogram(hist)),
            ) = (metric.name(), metric.data())
            else {
                return false;
            };
            hist.data_points().any(|point| {
                point.attributes().any(|kv| {
                    kv.key.as_str() == "http.request.method" && kv.value.as_str() == method
                })
            })
        })
}

/// `options()` under another gear name, so a metrics test reads only its own scope.
fn options_for(gear: &str) -> OopServeOptions {
    OopServeOptions {
        gear_name: gear.to_owned(),
        ..options()
    }
}

/// The gear name is the metrics scope; metric names and attributes match the
/// `api-gateway`, and a rejection of a matched route keeps its template.
///
/// Sets the process-global meter provider, so it is serialized against other
/// tests that do and reads only its own scope.
#[cfg(feature = "otel")]
#[tokio::test(start_paused = true)]
#[serial_test::serial(otel_global_meter)]
async fn metrics_count_every_response_under_the_gear_scope() {
    const GEAR: &str = "observed-metrics-gear";
    let (provider, exporter) = install_meter();
    let options = options_for(GEAR);
    let router = layer_gear_router(
        routes(),
        OopRoutePolicy::default(),
        options.tenant_plane(),
        DrainGuard::new(readiness(Vec::<String>::new())),
        &options,
    );

    for request in [
        get_request("/items/1"),
        get_request("/items/2"),
        oversize_upload(),
        get_request("/slow"),
        get_request("/nowhere"),
    ] {
        send(router.clone(), request).await;
    }

    // Simulate a periodic export before the final flush.
    provider.force_flush().unwrap();
    let (points, active) = collect(&provider, &exporter, GEAR);
    assert_eq!(
        points,
        [
            point("GET", "/items/{id}", "200", 2),
            point("GET", "/slow", "504", 1),
            point("GET", "unmatched", "404", 1),
            point("POST", "/upload", "413", 1),
        ]
    );
    assert!(
        !active.is_empty() && active.iter().all(|value| *value == 0),
        "active requests return to zero: {active:?}"
    );
}

/// An auth `401` and a drain `503` are answered inside the stack: each is
/// logged with its request id and counted under the route template.
#[tokio::test]
#[serial_test::serial(otel_global_meter)]
async fn auth_and_drain_rejections_are_logged_and_counted() {
    use toolkit_security::RouteAuth;

    const GEAR: &str = "observed-rejections-gear";
    #[cfg(feature = "otel")]
    let (provider, exporter) = install_meter();

    let authenticated =
        options_for(GEAR).with_bearer_authenticator(Some(DynBearerAuthenticator::new(AxisBearer)));
    let auth_router = layer_gear_router(
        routes(),
        OopRoutePolicy {
            auth: [(
                Method::GET,
                "/items/{id}".to_owned(),
                RouteAuth::Authenticated,
            )]
            .into_iter()
            .collect(),
            ..OopRoutePolicy::default()
        },
        authenticated.tenant_plane(),
        DrainGuard::new(readiness(Vec::<String>::new())),
        &authenticated,
    );
    let draining = DrainGuard::new(readiness(Vec::<String>::new()));
    draining.begin_drain();
    let options = options_for(GEAR);
    let drain_router = layer_gear_router(
        routes(),
        OopRoutePolicy::default(),
        options.tenant_plane(),
        draining,
        &options,
    );

    let (log, _guard) = capture();
    let (unauthorized, unauthorized_id, _) = send(auth_router, get_request("/items/1")).await;
    let (unavailable, unavailable_id, _) = send(drain_router, get_request("/items/2")).await;

    assert_eq!(
        (unauthorized, unavailable),
        (StatusCode::UNAUTHORIZED, StatusCode::SERVICE_UNAVAILABLE)
    );
    assert!(!unauthorized_id.is_empty() && !unavailable_id.is_empty());
    let logged: Vec<_> = log
        .events()
        .iter()
        .map(|event| {
            (
                field(event, "status").unwrap_or_default().to_owned(),
                field(event, "request_id").unwrap_or_default().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        logged,
        [
            ("401".to_owned(), unauthorized_id),
            ("503".to_owned(), unavailable_id)
        ]
    );

    #[cfg(feature = "otel")]
    assert_eq!(
        collect(&provider, &exporter, GEAR).0,
        [
            point("GET", "/items/{id}", "401", 1),
            point("GET", "/items/{id}", "503", 1),
        ]
    );
}

/// Before the gear router is published, gear routes answer `503 starting`
/// from the outer fallback: neither logged nor counted. Once published, the
/// same path is logged and counted.
///
/// The pre-attach request uses `TRACE`, which no other test sends. A router
/// that a parallel test builds while this test's meter provider is the
/// global one records into it under its own scope; filtering on the method
/// keeps those points out of the check that no scope counted the reply.
#[tokio::test]
#[serial_test::serial(otel_global_meter)]
async fn the_pre_attach_starting_reply_is_not_logged_or_counted() {
    const GEAR: &str = "observed-starting-gear";
    #[cfg(feature = "otel")]
    let (provider, exporter) = install_meter();

    let readiness = readiness(Vec::<String>::new());
    let late = LateRoutes::default();
    let outer = build_outer_router(Arc::clone(&readiness), late.clone());

    let options = options_for(GEAR);
    let gear = layer_gear_router(
        Router::new().route("/items/{id}", axum::routing::trace(|| async { "ok" })),
        OopRoutePolicy::default(),
        options.tenant_plane(),
        DrainGuard::new(readiness),
        &options,
    );
    let request = || {
        Request::builder()
            .method(Method::TRACE)
            .uri("/items/1")
            .body(Body::empty())
            .unwrap()
    };
    let (log, _guard) = capture();
    let (starting, starting_id, starting_body) = send(outer.clone(), request()).await;
    assert_eq!(starting, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        &starting_body[..],
        b"starting",
        "the reply is the outer fallback's"
    );
    assert!(starting_id.is_empty(), "the fallback is outside the stack");
    assert!(log.events().is_empty(), "{:?}", log.events());
    assert!(log.spans().is_empty(), "{:?}", log.spans());

    #[cfg(feature = "otel")]
    assert!(!has_duration_for_method(&provider, &exporter, "TRACE"));

    late.publish(gear, Arc::from("{}"));
    let (served, served_id, _) = send(outer, request()).await;
    assert_eq!(served, StatusCode::OK);
    let events = log.events();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(field(&events[0], "request_id"), Some(served_id.as_str()));

    #[cfg(feature = "otel")]
    {
        assert!(has_duration_for_method(&provider, &exporter, "TRACE"));
        assert_eq!(
            collect(&provider, &exporter, GEAR).0,
            [point("TRACE", "/items/{id}", "200", 1)]
        );
    }
}

/// `publish_bootstrap_routes` serves the gear routes behind the bootstrap gate
/// before the application group starts. A tenant route's gate `503` is
/// answered inside the stack, so it carries a request id, is logged once and,
/// with the `otel` feature, counted once under the gear scope and its route
/// template.
#[tokio::test]
#[serial_test::serial(otel_global_meter)]
async fn a_bootstrap_gated_tenant_route_is_logged_and_counted() {
    use toolkit_security::RouteAuth;

    const GEAR: &str = "observed-bootstrap-gear";
    #[cfg(feature = "otel")]
    let (provider, exporter) = install_meter();

    let cancel = CancellationToken::new();
    let mut server = super::OopHttpServer::start(
        readiness(Vec::<String>::new()),
        options_for(GEAR),
        cancel.clone(),
    )
    .await
    .expect("server should bind");
    let policy = OopRoutePolicy {
        auth: [(
            Method::GET,
            "/items/{id}".to_owned(),
            RouteAuth::Authenticated,
        )]
        .into_iter()
        .collect(),
        ..OopRoutePolicy::default()
    };
    server.publish_bootstrap_routes(routes(), "{}".to_owned(), policy);
    // The router the listener serves: probes, then the published gear routes.
    let outer = build_outer_router(Arc::clone(&server.readiness), server.late.clone());

    let (log, guard) = capture();
    let (status, request_id, body) = send(outer, get_request("/items/1")).await;
    let events = log.events();
    drop(guard);
    #[cfg(feature = "otel")]
    let points = collect(&provider, &exporter, GEAR).0;

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), server.join())
        .await
        .expect("server should shut down promptly after cancel")
        .expect("server shuts down");

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    let problem: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        problem["detail"], "tenant-plane routes are served once the application group has started",
        "the reply is the bootstrap gate's: {problem}"
    );
    assert!(
        !request_id.is_empty(),
        "the gate reply carries a request id"
    );
    assert_eq!(events.len(), 1, "one access log record: {events:?}");
    for (name, want) in [
        ("request_id", request_id.as_str()),
        ("method", "GET"),
        ("uri", "/items/1"),
        ("status", "503"),
    ] {
        assert_eq!(field(&events[0], name), Some(want), "{name}");
    }

    #[cfg(feature = "otel")]
    assert_eq!(points, [point("GET", "/items/{id}", "503", 1)]);
}

/// Records, per `access_log` event, the trace id of the `OTel` context current
/// when it is emitted: what the log-correlation formatter splices.
#[cfg(feature = "otel")]
#[derive(Clone, Default)]
struct TraceIdProbe(Arc<Mutex<Vec<String>>>);

#[cfg(feature = "otel")]
impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for TraceIdProbe {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        use opentelemetry::trace::TraceContextExt as _;

        if event.metadata().target() == "access_log" {
            let context = opentelemetry::Context::current();
            let span_context = context.span().span_context().clone();
            let id = if span_context.is_valid() {
                span_context.trace_id().to_string()
            } else {
                String::new()
            };
            self.0.lock().unwrap().push(id);
        }
    }
}

/// The access-log record is emitted from the response body after the request
/// span's future has returned; it must still carry the inbound trace, so the
/// log line correlates with the caller's trace.
#[cfg(feature = "otel")]
#[tokio::test]
async fn the_access_log_record_carries_the_inbound_trace() {
    use opentelemetry::trace::TracerProvider as _;

    const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
    let traceparent_request = || {
        Request::builder()
            .uri("/items/1")
            .header("traceparent", format!("00-{TRACE_ID}-00f067aa0ba902b7-01"))
            .body(Body::empty())
            .unwrap()
    };

    opentelemetry::global::set_text_map_propagator(
        opentelemetry_sdk::propagation::TraceContextPropagator::new(),
    );
    let tracer = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .build()
        .tracer("oop-access-log-trace-test");
    let probe = TraceIdProbe::default();
    let subscriber = tracing_subscriber::registry()
        .with(tracing_opentelemetry::layer().with_tracer(tracer))
        .with(probe.clone());

    let router = app();
    // Register the callsites before installing the subscriber, so the interest
    // rebuild `set_default` runs covers them (see the canonical-error test).
    send(router.clone(), traceparent_request()).await;
    crate::test_tracing::keep_interest_shared();
    let _guard = tracing::subscriber::set_default(subscriber);

    // `send` consumes the body outside any span: the normal completion path.
    let (status, _, _) = send(router, traceparent_request()).await;
    assert_eq!(status, StatusCode::OK);
    let ids = { probe.0.lock().unwrap().clone() };
    assert_eq!(ids, [TRACE_ID.to_owned()]);
}

/// Through the real listener: the access log takes the peer from the
/// listener's connect info, and probes stay outside the stack.
#[tokio::test]
async fn the_listener_logs_gear_routes_with_the_peer_and_not_probes() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let options = options().with_listener(listener);
    let cancel = CancellationToken::new();
    let mut server =
        super::OopHttpServer::start(readiness(Vec::<String>::new()), options, cancel.clone())
            .await
            .expect("server should bind");
    server
        .attach(routes(), "{}".to_owned(), OopRoutePolicy::default())
        .expect("attach");
    server.start_presence();

    let (log, guard) = capture();
    // The probe goes first, so any record it produced would precede the gear's.
    assert_eq!(http_get(addr, "/healthz").await, Some(200));
    assert!(poll_status(addr, "/items/1", 200, Duration::from_secs(3)).await);
    // The record is emitted when the server has sent the body; wait for it.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while log.events().is_empty() && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let events = log.events();
    drop(guard);

    assert!(!events.is_empty(), "the gear request was logged");
    for event in &events {
        assert_eq!(field(event, "uri"), Some("/items/1"), "{event:?}");
        assert_eq!(field(event, "remote_addr_ip"), Some("127.0.0.1"));
        assert!(field(event, "request_id").is_some_and(|id| !id.is_empty()));
    }

    cancel.cancel();
    let joined = tokio::time::timeout(Duration::from_secs(5), server.join()).await;
    assert!(
        joined.is_ok(),
        "server should shut down promptly after cancel"
    );
}
