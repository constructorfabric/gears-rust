use super::*;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::{
    Extension,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    routing::get,
};
use http::{Request, StatusCode};
use tower::ServiceExt as _;
use tracing_subscriber::layer::SubscriberExt as _;

use crate::request_id::XRequestId;

/// Fields of the `access_log` events seen while a capture is installed.
#[derive(Clone, Default)]
struct AccessLogCapture(Arc<Mutex<Vec<HashMap<String, String>>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for AccessLogCapture {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() != "access_log" {
            return;
        }
        let mut fields = HashMap::new();
        event.record(&mut FieldVisitor(&mut fields));
        self.0.lock().unwrap().push(fields);
    }
}

struct FieldVisitor<'a>(&'a mut HashMap<String, String>);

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
}

/// Keep a second dispatcher registered so a callsite's interest is not cached
/// from a thread without a capture (see `toolkit`'s `test_tracing`).
fn keep_interest_shared() {
    static SHARED: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    SHARED.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
}

/// The handler reports the request id it sees in the extensions and in the
/// outbound carrier, as `"<extension>|<carrier>"`.
async fn echo_request_id(Extension(XRequestId(rid)): Extension<XRequestId>) -> String {
    let carrier = toolkit_trace_context::current_request_id().unwrap_or_default();
    format!("{rid}|{carrier}")
}

fn app(layers: &ObservabilityLayers) -> Router {
    let router = Router::new()
        .route("/items/{id}", get(echo_request_id))
        .route_layer(axum::middleware::from_fn(
            crate::http_metrics::propagate_matched_path,
        ))
        // Added after the `route_layer`, so its response carries no matched
        // path: like a host layer that answers on its own outside it.
        .route("/reject", get(|| async { StatusCode::PAYLOAD_TOO_LARGE }));
    layers.layer(router, tower::layer::util::Identity::new())
}

fn peer() -> SocketAddr {
    "192.0.2.7:41000".parse().unwrap()
}

async fn send(router: Router, request: Request<Body>) -> (StatusCode, http::HeaderMap, String) {
    let mut request = request;
    request.extensions_mut().insert(ConnectInfo(peer()));
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    // Consuming the body emits the access log record.
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, headers, String::from_utf8(body.to_vec()).unwrap())
}

async fn send_captured(
    router: Router,
    request: Request<Body>,
) -> (
    StatusCode,
    http::HeaderMap,
    String,
    Vec<HashMap<String, String>>,
) {
    let capture = AccessLogCapture::default();
    keep_interest_shared();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    let (status, headers, body) = send(router, request).await;
    let events = capture.0.lock().unwrap().clone();
    (status, headers, body, events)
}

#[tokio::test]
async fn standalone_middleware_records_the_id_but_the_composed_stack_does_not_repeat_it() {
    use crate::request_id::push_req_id_to_extensions;
    use tracing::Instrument as _;

    #[derive(Clone, Default)]
    struct SpanUpdates(Arc<Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for SpanUpdates {
        fn on_record(
            &self,
            _: &tracing::span::Id,
            values: &tracing::span::Record<'_>,
            _: tracing_subscriber::layer::Context<'_, S>,
        ) {
            let mut fields = HashMap::new();
            values.record(&mut FieldVisitor(&mut fields));
            if let Some(id) = fields.remove("request_id") {
                self.0.lock().unwrap().push(id);
            }
        }
    }

    keep_interest_shared();
    let updates = SpanUpdates::default();
    let _guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(updates.clone()));
    let standalone = Router::new()
        .route("/items/{id}", get(echo_request_id))
        .layer(from_fn(push_req_id_to_extensions));
    for router in [standalone, app(&ObservabilityLayers::new())] {
        let request = Request::builder()
            .uri("/items/1")
            .header("x-request-id", "edge-42")
            .body(Body::empty())
            .unwrap();
        let (_, _, body) = send(router, request)
            .instrument(tracing::info_span!(
                "http_request",
                request_id = tracing::field::Empty
            ))
            .await;
        assert_eq!(body, "edge-42|edge-42");
        assert_eq!(*updates.0.lock().unwrap(), ["edge-42"]);
    }
}

#[tokio::test]
async fn a_request_without_an_id_gets_one_on_the_response_extensions_and_carrier() {
    let request = Request::builder()
        .uri("/items/1")
        .body(Body::empty())
        .unwrap();
    let (status, headers, body) = send(app(&ObservabilityLayers::new()), request).await;
    assert_eq!(status, StatusCode::OK);
    let minted = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .expect("a minted x-request-id is echoed on the response");
    assert!(!minted.is_empty());
    assert_eq!(body, format!("{minted}|{minted}"));
}

#[tokio::test]
async fn an_inbound_request_id_is_kept() {
    let request = Request::builder()
        .uri("/items/1")
        .header("x-request-id", "edge-42")
        .body(Body::empty())
        .unwrap();
    let (_, headers, body) = send(app(&ObservabilityLayers::new()), request).await;
    assert_eq!(headers.get("x-request-id").unwrap(), "edge-42");
    assert_eq!(body, "edge-42|edge-42");
}

#[tokio::test]
async fn the_access_log_records_the_request_including_inner_rejections() {
    let request = Request::builder()
        .uri("/items/7?token=secret")
        .header("x-request-id", "rid-1")
        .header("user-agent", "probe/1")
        .body(Body::empty())
        .unwrap();
    let (_, _, body, events) = send_captured(app(&ObservabilityLayers::new()), request).await;
    assert_eq!(events.len(), 1, "one access log record per request");
    let event = &events[0];
    for (field, want) in [
        ("msg", "response completed"),
        ("request_id", "rid-1"),
        ("method", "GET"),
        ("uri", "/items/7?token=<redacted>"),
        ("remote_addr", "192.0.2.7:41000"),
        ("remote_addr_ip", "192.0.2.7"),
        ("remote_addr_port", "41000"),
        ("user_agent", "probe/1"),
        ("status", "200"),
    ] {
        assert_eq!(event.get(field).map(String::as_str), Some(want), "{field}");
    }
    assert_eq!(
        event.get("bytes_sent").map(String::as_str),
        Some(body.len().to_string().as_str())
    );

    // A response produced by an inner layer is logged with the minted id.
    let request = Request::builder()
        .uri("/reject")
        .body(Body::empty())
        .unwrap();
    let (status, headers, _, events) =
        send_captured(app(&ObservabilityLayers::new()), request).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].get("status").map(String::as_str), Some("413"));
    assert_eq!(
        events[0].get("request_id").map(String::as_str),
        headers.get("x-request-id").and_then(|v| v.to_str().ok()),
    );
}

/// An inbound id that is too long, outside `[A-Za-z0-9._:-]`, non-ASCII, empty
/// or repeated is replaced by a minted one, which is echoed, scoped and logged.
#[tokio::test]
async fn an_unacceptable_inbound_request_id_is_replaced() {
    let too_long = "a".repeat(crate::request_id::MAX_REQUEST_ID_LEN + 1);
    let cases: [(&str, Vec<&[u8]>); 5] = [
        ("over-long", vec![too_long.as_bytes()]),
        ("bad charset", vec![b"rid;drop table"]),
        ("non-ascii", vec!["rid-\u{e9}".as_bytes()]),
        ("empty", vec![b""]),
        ("repeated", vec![b"rid-a", b"rid-b"]),
    ];
    for (case, inbound) in cases {
        let mut request = Request::builder().uri("/items/1");
        for value in &inbound {
            request = request.header(
                "x-request-id",
                http::HeaderValue::from_bytes(value).unwrap(),
            );
        }
        let (status, headers, body, events) = send_captured(
            app(&ObservabilityLayers::new()),
            request.body(Body::empty()).unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{case}");
        let echoed: Vec<_> = headers.get_all("x-request-id").iter().collect();
        assert_eq!(echoed.len(), 1, "{case}: one id echoed");
        let minted = echoed[0].to_str().unwrap();
        assert!(
            crate::request_id::is_acceptable_request_id(minted.as_bytes())
                && !inbound.contains(&minted.as_bytes()),
            "{case}: a fresh id replaces the inbound one, got {minted:?}"
        );
        assert_eq!(body, format!("{minted}|{minted}"), "{case}");
        assert_eq!(events.len(), 1, "{case}");
        assert_eq!(
            events[0].get("request_id").map(String::as_str),
            Some(minted),
            "{case}"
        );
    }
}

#[tokio::test]
async fn an_acceptable_inbound_request_id_is_kept_up_to_the_length_limit() {
    let longest = "Z".repeat(crate::request_id::MAX_REQUEST_ID_LEN);
    for inbound in ["Ab0._:-z", longest.as_str()] {
        let request = Request::builder()
            .uri("/items/1")
            .header("x-request-id", inbound)
            .body(Body::empty())
            .unwrap();
        let (_, headers, body, events) =
            send_captured(app(&ObservabilityLayers::new()), request).await;
        assert_eq!(headers.get("x-request-id").unwrap(), inbound);
        assert_eq!(body, format!("{inbound}|{inbound}"));
        assert_eq!(
            events[0].get("request_id").map(String::as_str),
            Some(inbound)
        );
    }
}

#[tokio::test]
async fn only_marked_get_and_head_requests_skip_access_logging() {
    let layers = ObservabilityLayers::new();
    for method in [Method::GET, Method::HEAD, Method::POST] {
        let request = Request::builder()
            .method(method.clone())
            .uri("/items/1")
            .extension(HealthProbe)
            .body(Body::empty())
            .unwrap();
        let (_, headers, _, events) = send_captured(app(&layers), request).await;
        assert!(headers.contains_key("x-request-id"));
        assert_eq!(
            events.len(),
            usize::from(method == Method::POST),
            "{method}"
        );
    }
}

#[tokio::test]
async fn the_access_log_bounds_the_user_agent() {
    let user_agent = "u".repeat(300);
    let request = Request::builder()
        .uri("/items/1")
        .header("user-agent", user_agent.as_str())
        .body(Body::empty())
        .unwrap();
    let (_, _, _, events) = send_captured(app(&ObservabilityLayers::new()), request).await;
    assert_eq!(
        events[0].get("user_agent").map(String::as_str),
        Some(&user_agent[..256])
    );
}

#[tokio::test]
async fn metrics_record_route_template_method_and_status_under_the_given_scope() {
    use opentelemetry_sdk::metrics::{
        InMemoryMetricExporter, PeriodicReader, SdkMeterProvider,
        data::{AggregatedMetrics, MetricData},
    };

    let exporter = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder()
        .with_reader(PeriodicReader::builder(exporter.clone()).build())
        .build();
    opentelemetry::global::set_meter_provider(provider.clone());

    let layers = ObservabilityLayers::new().with_metrics(Arc::new(
        crate::http_metrics::HttpMetrics::new("some-gear", ""),
    ));
    for uri in ["/items/1", "/items/2", "/reject"] {
        let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
        send(app(&layers), request).await;
    }
    provider.force_flush().unwrap();

    // Cumulative temporality: the latest export holds the totals, and an
    // earlier periodic export would count the same requests again.
    let exports = exporter.get_finished_metrics().unwrap();
    let latest = exports.last().expect("the flush exports the metrics");
    let mut points = Vec::new();
    for scope in latest.scope_metrics() {
        for metric in scope.metrics() {
            // The scope is the name given to `HttpMetrics::new`.
            if metric.name() != "http.server.request.duration"
                || scope.scope().name() != "some-gear"
            {
                continue;
            }
            if let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = metric.data() {
                for point in histogram.data_points() {
                    let mut attrs: Vec<(String, String)> = point
                        .attributes()
                        .map(|kv| (kv.key.to_string(), kv.value.to_string()))
                        .collect();
                    attrs.sort();
                    points.push((attrs, point.count()));
                }
            }
        }
    }
    points.sort();
    let attrs = |route: &str, status: &str| {
        vec![
            ("http.request.method".to_owned(), "GET".to_owned()),
            ("http.response.status_code".to_owned(), status.to_owned()),
            ("http.route".to_owned(), route.to_owned()),
        ]
    };
    assert_eq!(
        points,
        vec![
            (attrs("/items/{id}", "200"), 2),
            (attrs("unmatched", "413"), 1)
        ]
    );
}
