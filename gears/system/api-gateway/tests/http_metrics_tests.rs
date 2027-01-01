#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Integration tests for HTTP metrics middleware.
//!
//! Verifies that the metrics middleware (now a `layer()` instead of `route_layer()`)
//! captures responses from all middleware layers — including auth, rate-limit, MIME,
//! and timeout — and that `http.route` uses the route template (not raw path).
//! Built-in health probes merged onto the main router are left out of the
//! access log and metrics.

use anyhow::Result;
use authn_resolver_sdk::AuthNResolverApi;
use authn_resolver_sdk::testing::MockAuthNResolver;
use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    response::IntoResponse,
};
use opentelemetry_sdk::metrics::{
    InMemoryMetricExporter, Instrument, PeriodicReader, SdkMeterProvider, Stream,
    data::{AggregatedMetrics, MetricData},
};
use serde_json::json;
use std::sync::Arc;
use tokio::sync::Mutex;
use toolkit::{
    Gear,
    api::{OperationBuilder, ThrottlingSpec},
    config::ConfigProvider,
    context::GearCtx,
    contracts::ApiGatewayCapability,
};
use tower::ServiceExt;
use uuid::Uuid;

/// Global lock to serialize tests that mutate the OpenTelemetry global meter provider.
static METER_LOCK: Mutex<()> = Mutex::const_new(());

struct TestConfigProvider {
    config: serde_json::Value,
}

impl ConfigProvider for TestConfigProvider {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.config.get(gear)
    }
}

fn create_api_gateway_ctx(config: serde_json::Value) -> GearCtx {
    let hub = Arc::new(toolkit::ClientHub::new());
    GearCtx::new(
        "api-gateway",
        Uuid::new_v4(),
        Arc::new(TestConfigProvider { config }),
        hub,
        tokio_util::sync::CancellationToken::new(),
    )
}

/// Install an in-memory meter provider as the OpenTelemetry global so that
/// `HttpMetrics::new` (which uses `opentelemetry::global::meter_with_scope`)
/// records into our exporter.
fn install_test_meter_provider() -> (SdkMeterProvider, InMemoryMetricExporter) {
    let exporter = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder()
        .with_reader(PeriodicReader::builder(exporter.clone()).build())
        .with_view(|_: &Instrument| Stream::builder().with_cardinality_limit(2000).build().ok())
        .build();
    opentelemetry::global::set_meter_provider(provider.clone());
    (provider, exporter)
}

/// Check whether a metric with the given name exists in the exported data (any type).
fn metric_exists(exporter: &InMemoryMetricExporter, name: &str) -> bool {
    let metrics = exporter.get_finished_metrics().unwrap();
    metrics.iter().any(|rm| {
        rm.scope_metrics()
            .any(|sm| sm.metrics().any(|m| m.name() == name))
    })
}

/// Sum of all histogram data point counts for the named metric in the last
/// export. The exporter is cumulative, so the last export already holds every
/// recording and earlier exports must not be added again. Zero when nothing
/// was exported.
fn histogram_count(exporter: &InMemoryMetricExporter, name: &str) -> u64 {
    let metrics = exporter.get_finished_metrics().unwrap();
    let Some(resource_metrics) = metrics.last() else {
        return 0;
    };
    let mut total = 0u64;
    for scope_metrics in resource_metrics.scope_metrics() {
        for metric in scope_metrics.metrics() {
            if metric.name() == name
                && let AggregatedMetrics::F64(MetricData::Histogram(hist)) = metric.data()
            {
                for dp in hist.data_points() {
                    total += dp.count();
                }
            }
        }
    }
    total
}

/// Check whether a histogram data point exists with the given attribute values.
fn histogram_has_attributes(
    exporter: &InMemoryMetricExporter,
    name: &str,
    expected_attrs: &[(&str, &str)],
) -> bool {
    let metrics = exporter.get_finished_metrics().unwrap();
    for resource_metrics in &metrics {
        for scope_metrics in resource_metrics.scope_metrics() {
            for metric in scope_metrics.metrics() {
                if metric.name() == name
                    && let AggregatedMetrics::F64(MetricData::Histogram(hist)) = metric.data()
                {
                    for dp in hist.data_points() {
                        let attrs: Vec<_> = dp.attributes().collect();
                        let all_match = expected_attrs.iter().all(|(key, val)| {
                            attrs
                                .iter()
                                .any(|kv| kv.key.as_str() == *key && kv.value.as_str() == *val)
                        });
                        if all_match {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Extract the explicit bucket boundaries of the named histogram, if exported.
fn histogram_bounds(exporter: &InMemoryMetricExporter, name: &str) -> Option<Vec<f64>> {
    let metrics = exporter.get_finished_metrics().unwrap();
    for resource_metrics in &metrics {
        for scope_metrics in resource_metrics.scope_metrics() {
            for metric in scope_metrics.metrics() {
                if metric.name() == name
                    && let AggregatedMetrics::F64(MetricData::Histogram(hist)) = metric.data()
                    && let Some(dp) = hist.data_points().next()
                {
                    return Some(dp.bounds().collect());
                }
            }
        }
    }
    None
}

/// Sum of all data points of a `u64` counter whose data points carry the given
/// attribute values.
fn counter_sum_with_attributes(
    exporter: &InMemoryMetricExporter,
    name: &str,
    expected_attrs: &[(&str, &str)],
) -> u64 {
    let metrics = exporter.get_finished_metrics().unwrap();
    let mut total = 0u64;
    for resource_metrics in &metrics {
        for scope_metrics in resource_metrics.scope_metrics() {
            for metric in scope_metrics.metrics() {
                if metric.name() == name
                    && let AggregatedMetrics::U64(MetricData::Sum(sum)) = metric.data()
                {
                    for dp in sum.data_points() {
                        let attrs: Vec<_> = dp.attributes().collect();
                        let all_match = expected_attrs.iter().all(|(key, val)| {
                            attrs
                                .iter()
                                .any(|kv| kv.key.as_str() == *key && kv.value.as_str() == *val)
                        });
                        if all_match {
                            total += dp.value();
                        }
                    }
                }
            }
        }
    }
    total
}

async fn ok_handler() -> impl IntoResponse {
    StatusCode::OK
}

fn base_config() -> serde_json::Value {
    json!({
        "api-gateway": {
            "config": {
                "bind_addr": "127.0.0.1:0",
                "cors_enabled": false,
                "auth_disabled": true,
            }
        }
    })
}

#[tokio::test]
async fn metrics_capture_successful_request() -> Result<()> {
    let _lock = METER_LOCK.lock().await;
    let (provider, exporter) = install_test_meter_provider();
    let ctx = create_api_gateway_ctx(base_config());
    let api = api_gateway::ApiGateway::default();
    api.init(&ctx).await?;

    let router = OperationBuilder::get("/tests/v1/items")
        .operation_id("test:list-items")
        .summary("List items")
        .anonymous()
        .json_response(StatusCode::OK, "OK")
        .handler(axum::routing::get(ok_handler))
        .register(Router::new(), &api);
    let app = api.rest_finalize(
        &ctx,
        router,
        Arc::new(toolkit::RestHealthcheckRegistry::new()),
    )?;

    let res = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/tests/v1/items")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res.status(), StatusCode::OK);

    provider.force_flush().unwrap();

    let count = histogram_count(&exporter, "http.server.request.duration");
    assert!(
        count >= 1,
        "expected at least 1 duration data point, got {count}"
    );

    assert!(
        histogram_has_attributes(
            &exporter,
            "http.server.request.duration",
            &[
                ("http.request.method", "GET"),
                ("http.route", "/tests/v1/items"),
                ("http.response.status_code", "200"),
            ]
        ),
        "duration histogram should have correct method/route/status attributes"
    );

    Ok(())
}

#[tokio::test]
async fn metrics_capture_mime_rejection() -> Result<()> {
    let _lock = METER_LOCK.lock().await;
    let (provider, exporter) = install_test_meter_provider();
    let ctx = create_api_gateway_ctx(base_config());
    let api = api_gateway::ApiGateway::default();
    api.init(&ctx).await?;

    let router = OperationBuilder::post("/tests/v1/items")
        .operation_id("test:create-item")
        .summary("Create item")
        .anonymous()
        .allow_content_types(&["application/json"])
        .json_response(StatusCode::OK, "OK")
        .handler(axum::routing::post(ok_handler))
        .register(Router::new(), &api);
    let app = api.rest_finalize(
        &ctx,
        router,
        Arc::new(toolkit::RestHealthcheckRegistry::new()),
    )?;

    let res = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/tests/v1/items")
                .header("content-type", "text/plain")
                .body(Body::from("hi"))?,
        )
        .await?;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    provider.force_flush().unwrap();

    let count = histogram_count(&exporter, "http.server.request.duration");
    assert!(
        count >= 1,
        "MIME rejection (400) must be captured by metrics, got {count} data points"
    );

    assert!(
        histogram_has_attributes(
            &exporter,
            "http.server.request.duration",
            &[("http.response.status_code", "400"),]
        ),
        "duration histogram should record 400 status from MIME rejection"
    );

    Ok(())
}

#[tokio::test]
async fn metrics_capture_rate_limit() -> Result<()> {
    let _lock = METER_LOCK.lock().await;
    let cfg = json!({
        "api-gateway": {
            "config": {
                "bind_addr": "127.0.0.1:0",
                "cors_enabled": false,
                "auth_disabled": true,
                "rate_limit_zones": {
                    "rl_limited": {
                        "rate_limit": "1/s",
                        "burst_limit": 1,
                        "key": { "type": "ip" },
                        "max_keys": 1000
                    }
                },
            }
        }
    });

    let (provider, exporter) = install_test_meter_provider();
    let ctx = create_api_gateway_ctx(cfg);
    let api = api_gateway::ApiGateway::default();
    api.init(&ctx).await?;

    let router = OperationBuilder::get("/tests/v1/limited")
        .operation_id("test:limited")
        .summary("Rate-limited endpoint")
        .anonymous()
        .with_throttling(ThrottlingSpec {
            rate_limit_zone: Some("rl_limited".to_owned()),
            in_flight_limit_zone: None,
            require_security_context: false,
            dry_run: false,
        })
        .json_response(StatusCode::OK, "OK")
        .handler(axum::routing::get(ok_handler))
        .register(Router::new(), &api);
    let app = api.rest_finalize(
        &ctx,
        router,
        Arc::new(toolkit::RestHealthcheckRegistry::new()),
    )?;

    // First request — succeeds and consumes the token
    let res1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/tests/v1/limited")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res1.status(), StatusCode::OK);

    // Second request immediately — rate-limited
    let res2 = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/tests/v1/limited")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res2.status(), StatusCode::TOO_MANY_REQUESTS);

    provider.force_flush().unwrap();

    let count = histogram_count(&exporter, "http.server.request.duration");
    assert!(
        count >= 2,
        "both 200 and 429 must be captured by metrics, got {count} data points"
    );

    assert!(
        histogram_has_attributes(
            &exporter,
            "http.server.request.duration",
            &[("http.response.status_code", "429"),]
        ),
        "duration histogram should record 429 from rate limiting"
    );

    // Enforced rejection must bump the throttling counter, labeled by zone/kind.
    let rejections = counter_sum_with_attributes(
        &exporter,
        "throttling.rejections",
        &[("zone", "rl_limited"), ("kind", "rate_limit")],
    );
    assert_eq!(
        rejections, 1,
        "throttling.rejections must count the enforced 429 for zone/kind"
    );

    Ok(())
}

/// Refusals from a gear's service layer use the same counter and attributes.
#[tokio::test]
async fn metrics_capture_service_rate_limit() -> Result<()> {
    let _lock = METER_LOCK.lock().await;
    let (provider, exporter) = install_test_meter_provider();
    let mut config = base_config();
    config["api-gateway"]["config"]["rate_limit_zones"] = json!({
        "rl_service": {
            "rate_limit": "1/s",
            "burst_limit": 1,
            "key": { "type": "instance" },
            "max_keys": 1
        }
    });
    let ctx = create_api_gateway_ctx(config);
    api_gateway::ApiGateway::default().init(&ctx).await?;

    let limiter = ctx
        .client_hub()
        .get::<toolkit_http_middleware::throttling::ServiceRateLimits>()?
        .limiter("rl_service")?;
    let caller = toolkit_security::SecurityContext::anonymous();
    limiter.check(&caller)?;
    limiter.check(&caller).unwrap_err();

    provider.force_flush().unwrap();
    assert_eq!(
        counter_sum_with_attributes(
            &exporter,
            "throttling.rejections",
            &[("zone", "rl_service"), ("kind", "rate_limit")],
        ),
        1
    );
    Ok(())
}

#[tokio::test]
async fn metrics_capture_dry_run() -> Result<()> {
    let _lock = METER_LOCK.lock().await;
    let cfg = json!({
        "api-gateway": {
            "config": {
                "bind_addr": "127.0.0.1:0",
                "cors_enabled": false,
                "auth_disabled": true,
                "rate_limit_zones": {
                    "rl_dry": {
                        "rate_limit": "1/s",
                        "burst_limit": 1,
                        "key": { "type": "ip" },
                        "max_keys": 1000
                    },
                    "rl_enforced": {
                        "rate_limit": "1/s",
                        "burst_limit": 1,
                        "key": { "type": "ip" },
                        "max_keys": 1000
                    }
                },
            }
        }
    });

    let (provider, exporter) = install_test_meter_provider();
    let ctx = create_api_gateway_ctx(cfg);
    let api = api_gateway::ApiGateway::default();
    api.init(&ctx).await?;

    let throttling = |zone: &str, dry_run: bool| ThrottlingSpec {
        rate_limit_zone: Some(zone.to_owned()),
        in_flight_limit_zone: None,
        require_security_context: false,
        dry_run,
    };
    let router = OperationBuilder::get("/tests/v1/dry")
        .operation_id("test:limited-dry-run")
        .summary("Rate-limited endpoint in dry-run mode")
        .anonymous()
        .with_throttling(throttling("rl_dry", true))
        .json_response(StatusCode::OK, "OK")
        .handler(axum::routing::get(ok_handler))
        .register(Router::new(), &api);
    let router = OperationBuilder::get("/tests/v1/enforced")
        .operation_id("test:limited-enforced")
        .summary("Rate-limited endpoint in enforce mode")
        .anonymous()
        .with_throttling(throttling("rl_enforced", false))
        .json_response(StatusCode::OK, "OK")
        .handler(axum::routing::get(ok_handler))
        .register(router, &api);
    let app = api.rest_finalize(
        &ctx,
        router,
        Arc::new(toolkit::RestHealthcheckRegistry::new()),
    )?;

    let get = |uri: &str| {
        Request::builder()
            .method("GET")
            .uri(uri)
            .body(Body::empty())
            .expect("request builds")
    };

    // Dry-run: both requests are served, the second exceeds the limit but is
    // observed instead of enforced.
    for _ in 0..2 {
        let res = app.clone().oneshot(get("/tests/v1/dry")).await?;
        assert_eq!(res.status(), StatusCode::OK);
    }
    // Enforce: the second request is rejected, proving the two instruments
    // are distinct and correctly named.
    let res = app.clone().oneshot(get("/tests/v1/enforced")).await?;
    assert_eq!(res.status(), StatusCode::OK);
    let res = app.oneshot(get("/tests/v1/enforced")).await?;
    assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);

    provider.force_flush().unwrap();

    let dry_attrs = [("zone", "rl_dry"), ("kind", "rate_limit")];
    let enforced_attrs = [("zone", "rl_enforced"), ("kind", "rate_limit")];
    let sum =
        |name: &str, attrs: &[(&str, &str)]| counter_sum_with_attributes(&exporter, name, attrs);
    assert_eq!(
        sum("throttling.dry_run_rejections", &dry_attrs),
        1,
        "throttling.dry_run_rejections must count the would-be rejection for zone/kind"
    );
    assert_eq!(
        sum("throttling.rejections", &enforced_attrs),
        1,
        "throttling.rejections must count the enforced 429"
    );
    assert_eq!(
        sum("throttling.rejections", &dry_attrs),
        0,
        "dry-run must not count as an enforced rejection"
    );
    assert_eq!(
        sum("throttling.dry_run_rejections", &enforced_attrs),
        0,
        "enforced rejection must not count as dry-run"
    );

    Ok(())
}

#[tokio::test]
async fn metrics_route_attribute_uses_template() -> Result<()> {
    let _lock = METER_LOCK.lock().await;
    let (provider, exporter) = install_test_meter_provider();
    let ctx = create_api_gateway_ctx(base_config());
    let api = api_gateway::ApiGateway::default();
    api.init(&ctx).await?;

    let router = OperationBuilder::get("/tests/v1/items/{id}")
        .operation_id("test:get-item")
        .summary("Get item")
        .anonymous()
        .json_response(StatusCode::OK, "OK")
        .handler(axum::routing::get(ok_handler))
        .register(Router::new(), &api);
    let app = api.rest_finalize(
        &ctx,
        router,
        Arc::new(toolkit::RestHealthcheckRegistry::new()),
    )?;

    let res = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/tests/v1/items/42")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res.status(), StatusCode::OK);

    provider.force_flush().unwrap();

    // Must use the template "/tests/v1/items/{id}", NOT the raw path "/tests/v1/items/42"
    assert!(
        histogram_has_attributes(
            &exporter,
            "http.server.request.duration",
            &[
                ("http.route", "/tests/v1/items/{id}"),
                ("http.response.status_code", "200"),
            ]
        ),
        "http.route must be the template, not the concrete path"
    );

    // Verify it does NOT record the raw path
    assert!(
        !histogram_has_attributes(
            &exporter,
            "http.server.request.duration",
            &[("http.route", "/tests/v1/items/42"),]
        ),
        "http.route must NOT contain the concrete path (cardinality explosion)"
    );

    Ok(())
}

#[tokio::test]
async fn metrics_auth_rejection_on_matched_route_uses_template() -> Result<()> {
    let _lock = METER_LOCK.lock().await;
    let (provider, exporter) = install_test_meter_provider();

    let mut config = base_config();
    config["api-gateway"]["config"]["auth_disabled"] = json!(false);
    let ctx = create_api_gateway_ctx(config);
    ctx.client_hub()
        .register::<dyn AuthNResolverApi>(Arc::new(MockAuthNResolver::new()));
    let api = api_gateway::ApiGateway::default();
    api.init(&ctx).await?;
    api.post_init(&ctx).await?;

    let router = OperationBuilder::get("/tests/v1/items/{id}")
        .operation_id("test:get-item-authenticated")
        .summary("Get item")
        .authenticated()
        .no_license_required()
        .json_response(StatusCode::OK, "OK")
        .handler(axum::routing::get(ok_handler))
        .register(Router::new(), &api);
    let app = api.rest_finalize(
        &ctx,
        router,
        Arc::new(toolkit::RestHealthcheckRegistry::new()),
    )?;

    let res = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/tests/v1/items/42")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);

    provider.force_flush().unwrap();

    assert!(
        histogram_has_attributes(
            &exporter,
            "http.server.request.duration",
            &[
                ("http.request.method", "GET"),
                ("http.route", "/tests/v1/items/{id}"),
                ("http.response.status_code", "401"),
            ]
        ),
        "a 401 from the auth layer on a matched route must record the route template"
    );
    assert!(
        !histogram_has_attributes(
            &exporter,
            "http.server.request.duration",
            &[("http.route", "unmatched")]
        ),
        "a matched route must not be recorded as unmatched"
    );

    Ok(())
}

#[tokio::test]
async fn metrics_unmatched_route() -> Result<()> {
    let _lock = METER_LOCK.lock().await;
    let (provider, exporter) = install_test_meter_provider();
    let ctx = create_api_gateway_ctx(base_config());
    let api = api_gateway::ApiGateway::default();
    api.init(&ctx).await?;

    let router = OperationBuilder::get("/tests/v1/items")
        .operation_id("test:list-items")
        .summary("List items")
        .anonymous()
        .json_response(StatusCode::OK, "OK")
        .handler(axum::routing::get(ok_handler))
        .register(Router::new(), &api);
    let app = api.rest_finalize(
        &ctx,
        router,
        Arc::new(toolkit::RestHealthcheckRegistry::new()),
    )?;

    let res = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/no/such/route")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res.status(), StatusCode::NOT_FOUND);

    provider.force_flush().unwrap();

    let count = histogram_count(&exporter, "http.server.request.duration");
    assert!(
        count >= 1,
        "unmatched route 404 must be captured by metrics, got {count} data points"
    );

    assert!(
        histogram_has_attributes(
            &exporter,
            "http.server.request.duration",
            &[
                ("http.route", "unmatched"),
                ("http.response.status_code", "404"),
            ]
        ),
        "unmatched route should have http.route='unmatched' and status 404"
    );

    Ok(())
}

#[tokio::test]
async fn metrics_duration_uses_second_scale_bucket_boundaries() -> Result<()> {
    let _lock = METER_LOCK.lock().await;
    let (provider, exporter) = install_test_meter_provider();
    let ctx = create_api_gateway_ctx(base_config());
    let api = api_gateway::ApiGateway::default();
    api.init(&ctx).await?;

    let router = OperationBuilder::get("/tests/v1/items")
        .operation_id("test:list-items")
        .summary("List items")
        .anonymous()
        .json_response(StatusCode::OK, "OK")
        .handler(axum::routing::get(ok_handler))
        .register(Router::new(), &api);
    let app = api.rest_finalize(
        &ctx,
        router,
        Arc::new(toolkit::RestHealthcheckRegistry::new()),
    )?;

    let res = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/tests/v1/items")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res.status(), StatusCode::OK);

    provider.force_flush().unwrap();

    let bounds = histogram_bounds(&exporter, "http.server.request.duration")
        .expect("duration histogram should be exported with at least one data point");
    assert_eq!(
        bounds,
        vec![
            0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0
        ],
        "http.server.request.duration must use semconv seconds-scale bucket \
         boundaries, not the SDK's millisecond-scale defaults"
    );

    Ok(())
}

fn prefixed_config() -> serde_json::Value {
    json!({
        "api-gateway": {
            "config": {
                "bind_addr": "127.0.0.1:0",
                "cors_enabled": false,
                "auth_disabled": true,
                "metrics": { "prefix": "myapp" },
            }
        }
    })
}

#[tokio::test]
async fn metrics_prefix_applied_to_instrument_names() -> Result<()> {
    let _lock = METER_LOCK.lock().await;
    let (provider, exporter) = install_test_meter_provider();
    let ctx = create_api_gateway_ctx(prefixed_config());
    let api = api_gateway::ApiGateway::default();
    api.init(&ctx).await?;

    let router = OperationBuilder::get("/tests/v1/items")
        .operation_id("test:list-items")
        .summary("List items")
        .anonymous()
        .json_response(StatusCode::OK, "OK")
        .handler(axum::routing::get(ok_handler))
        .register(Router::new(), &api);
    let app = api.rest_finalize(
        &ctx,
        router,
        Arc::new(toolkit::RestHealthcheckRegistry::new()),
    )?;

    let res = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/tests/v1/items")
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(res.status(), StatusCode::OK);

    provider.force_flush().unwrap();

    let count = histogram_count(&exporter, "myapp.http.server.request.duration");
    assert!(
        count >= 1,
        "expected at least 1 data point for prefixed metric name, got {count}"
    );

    // Verify active_requests counter is also prefixed
    assert!(
        metric_exists(&exporter, "myapp.http.server.active_requests"),
        "active_requests counter should use the configured prefix"
    );

    // The unprefixed names should NOT exist when prefix is configured
    assert!(
        !metric_exists(&exporter, "http.server.request.duration"),
        "unprefixed duration should not exist when prefix is configured"
    );
    assert!(
        !metric_exists(&exporter, "http.server.active_requests"),
        "unprefixed active_requests should not exist when prefix is configured"
    );

    Ok(())
}

#[derive(Clone, Default)]
struct AccessLogCount(Arc<std::sync::atomic::AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for AccessLogCount {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if event.metadata().target() == "access_log" {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

fn capture_access_log() -> (AccessLogCount, tracing::subscriber::DefaultGuard) {
    use tracing_subscriber::layer::SubscriberExt as _;

    // Keep callsite interest shared with other test threads (see access_log_tests.rs).
    static SHARED: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    SHARED.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
    let capture = AccessLogCount::default();
    let guard =
        tracing::subscriber::set_default(tracing_subscriber::registry().with(capture.clone()));
    (capture, guard)
}

/// Finalize a gateway whose config is [`base_config`] plus `extra`, with one
/// anonymous `GET route` of its own.
async fn finalize_with_route(extra: serde_json::Value, route: &str) -> Result<Router> {
    let mut config = base_config();
    for (key, value) in extra.as_object().expect("extra config is an object") {
        config["api-gateway"]["config"][key] = value.clone();
    }
    let ctx = create_api_gateway_ctx(config);
    let api = api_gateway::ApiGateway::default();
    api.init(&ctx).await?;
    let router = OperationBuilder::get(route)
        .operation_id("test:own-route")
        .summary("A gateway route of its own")
        .anonymous()
        .json_response(StatusCode::OK, "OK")
        .handler(axum::routing::get(ok_handler))
        .register(Router::new(), &api);
    api.rest_finalize(
        &ctx,
        router,
        Arc::new(toolkit::RestHealthcheckRegistry::new()),
    )
}

/// Send one request and drain the body, which writes the access log record.
/// Returns the status and whether the response carries an `x-request-id`.
async fn send(app: &Router, method: &str, uri: &str) -> Result<(StatusCode, bool)> {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::empty())?,
        )
        .await?;
    let status = res.status();
    let has_request_id = res.headers().contains_key("x-request-id");
    axum::body::to_bytes(res.into_body(), usize::MAX).await?;
    Ok((status, has_request_id))
}

/// In `main` mode under `prefix_path`, `GET`/`HEAD` on the built-in probes
/// write no access log record and no metric, yet keep their request id. A
/// gateway route and a non-probe method on a probe path are still recorded.
#[tokio::test]
async fn prefixed_built_in_probes_skip_access_log_and_metrics() -> Result<()> {
    let _lock = METER_LOCK.lock().await;
    let (provider, exporter) = install_test_meter_provider();
    let app = finalize_with_route(json!({ "prefix_path": "/cf" }), "/tests/v1/items").await?;
    let (log, _guard) = capture_access_log();

    for (method, probe) in [
        ("GET", "/cf/healthz"),
        ("HEAD", "/cf/readyz"),
        ("GET", "/cf/health"),
    ] {
        let (status, has_request_id) = send(&app, method, probe).await?;
        assert!(status.is_success(), "{method} {probe}: {status}");
        assert!(has_request_id, "{method} {probe} keeps its x-request-id");
    }
    provider.force_flush().unwrap();
    assert_eq!(log.0.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert!(!metric_exists(&exporter, "http.server.request.duration"));
    assert!(!metric_exists(&exporter, "http.server.active_requests"));

    let (status, _) = send(&app, "GET", "/cf/tests/v1/items").await?;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(&app, "POST", "/cf/healthz").await?;
    assert!(status.is_client_error(), "POST on a probe path: {status}");

    provider.force_flush().unwrap();
    assert_eq!(log.0.load(std::sync::atomic::Ordering::Relaxed), 2);
    assert!(
        histogram_has_attributes(
            &exporter,
            "http.server.request.duration",
            &[
                ("http.request.method", "GET"),
                ("http.route", "/cf/tests/v1/items"),
                ("http.response.status_code", "200"),
            ]
        ),
        "the gateway route is still measured"
    );
    assert!(
        histogram_has_attributes(
            &exporter,
            "http.server.request.duration",
            &[("http.request.method", "POST")]
        ),
        "a non-probe method on a probe path is still measured"
    );

    Ok(())
}

async fn no_content_handler() -> impl IntoResponse {
    StatusCode::NO_CONTENT
}

/// A gear's own `HEAD /healthz` route wins over the built-in probe's implicit
/// `HEAD`, so it is logged and measured, while `GET` on the probe and the
/// implicit `HEAD` of another probe stay excluded. `routes` builds the gear's
/// router holding that `HEAD /healthz` route.
async fn assert_explicit_head_at_a_probe_path_is_logged_and_measured(
    routes: impl FnOnce(&api_gateway::ApiGateway) -> Router,
) -> Result<()> {
    let _lock = METER_LOCK.lock().await;
    let (provider, exporter) = install_test_meter_provider();
    let mut config = base_config();
    config["api-gateway"]["config"]["prefix_path"] = json!("/cf");
    let ctx = create_api_gateway_ctx(config);
    let api = api_gateway::ApiGateway::default();
    api.init(&ctx).await?;
    let app = api.rest_finalize(
        &ctx,
        routes(&api),
        Arc::new(toolkit::RestHealthcheckRegistry::new()),
    )?;
    let (log, _guard) = capture_access_log();
    let logged = || log.0.load(std::sync::atomic::Ordering::Relaxed);

    // Built-in GET and an implicit HEAD on another probe: not logged or measured.
    for (method, probe) in [("GET", "/cf/healthz"), ("HEAD", "/cf/readyz")] {
        let (status, has_request_id) = send(&app, method, probe).await?;
        assert!(status.is_success(), "{method} {probe}: {status}");
        assert!(has_request_id, "{method} {probe} keeps its x-request-id");
    }
    provider.force_flush().unwrap();
    assert_eq!(logged(), 0);
    assert!(!metric_exists(&exporter, "http.server.request.duration"));

    // The gear's own HEAD reaches its handler and is logged and measured. The
    // built-in probe answers 200, so a 204 proves the gear's handler ran.
    let (status, has_request_id) = send(&app, "HEAD", "/cf/healthz").await?;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "HEAD /cf/healthz reaches the gear's handler, not the built-in probe"
    );
    assert!(has_request_id);

    // Two exports carry the same cumulative point; it must be counted once.
    provider.force_flush().unwrap();
    provider.force_flush().unwrap();
    assert_eq!(
        logged(),
        1,
        "the explicit HEAD writes one access log record"
    );
    assert_eq!(
        histogram_count(&exporter, "http.server.request.duration"),
        1
    );
    assert!(
        histogram_has_attributes(
            &exporter,
            "http.server.request.duration",
            &[
                ("http.request.method", "HEAD"),
                ("http.route", "/cf/healthz"),
                ("http.response.status_code", "204"),
            ]
        ),
        "the explicit HEAD is measured under its route"
    );

    Ok(())
}

#[tokio::test]
async fn operation_builder_head_at_a_probe_path_is_logged_and_measured() -> Result<()> {
    assert_explicit_head_at_a_probe_path_is_logged_and_measured(|api| {
        OperationBuilder::new(axum::http::Method::HEAD, "/healthz")
            .operation_id("test:own-head-healthz")
            .summary("A gear's own HEAD at a probe path")
            .anonymous()
            .json_response(StatusCode::NO_CONTENT, "No content")
            .method_router(axum::routing::head(no_content_handler))
            .register(Router::new(), api)
    })
    .await
}

/// A raw axum route without an `OperationSpec` behaves the same.
#[tokio::test]
async fn raw_router_head_at_a_probe_path_is_logged_and_measured() -> Result<()> {
    assert_explicit_head_at_a_probe_path_is_logged_and_measured(|_| {
        Router::new().route("/healthz", axum::routing::head(no_content_handler))
    })
    .await
}

/// In `separate` mode the probes are not on the main router, so a gateway
/// route at the same path as a probe is logged and measured like any other.
#[tokio::test]
async fn separate_mode_route_at_a_probe_path_is_logged_and_measured() -> Result<()> {
    let _lock = METER_LOCK.lock().await;
    let (provider, exporter) = install_test_meter_provider();
    let app = finalize_with_route(
        json!({ "health": { "serve": "separate", "bind_addr": "127.0.0.1:0" } }),
        "/healthz",
    )
    .await?;
    let (log, _guard) = capture_access_log();

    let (status, _) = send(&app, "GET", "/healthz").await?;
    assert_eq!(status, StatusCode::OK);

    provider.force_flush().unwrap();

    assert_eq!(log.0.load(std::sync::atomic::Ordering::Relaxed), 1);
    assert!(
        histogram_has_attributes(
            &exporter,
            "http.server.request.duration",
            &[
                ("http.request.method", "GET"),
                ("http.route", "/healthz"),
                ("http.response.status_code", "200"),
            ]
        ),
        "the gateway's own /healthz route is measured"
    );

    Ok(())
}

/// A credential taken from `x-api-key` never becomes a metric attribute.
#[tokio::test]
async fn metrics_never_carry_an_x_api_key_value() -> Result<()> {
    let _lock = METER_LOCK.lock().await;
    let (provider, exporter) = install_test_meter_provider();
    let ctx = create_api_gateway_ctx(base_config());
    let api = api_gateway::ApiGateway::default();
    api.init(&ctx).await?;

    let router = OperationBuilder::get("/tests/v1/keyed")
        .authenticated_accepting(toolkit::api::CredentialHeader::XApiKey)
        .no_license_required()
        .json_response(StatusCode::OK, "OK")
        .handler(axum::routing::get(ok_handler))
        .register(Router::new(), &api);
    let app = api.rest_finalize(
        &ctx,
        router,
        Arc::new(toolkit::RestHealthcheckRegistry::new()),
    )?;

    let key = "sk-never-a-label";
    for (authorization, status) in [
        (None, StatusCode::OK),
        (Some("Bearer other"), StatusCode::UNAUTHORIZED),
    ] {
        let mut request = Request::builder()
            .uri("/tests/v1/keyed")
            .header("x-api-key", key);
        if let Some(authorization) = authorization {
            request = request.header("authorization", authorization);
        }
        let response = app.clone().oneshot(request.body(Body::empty())?).await?;
        assert_eq!(response.status(), status);
    }
    provider.force_flush().unwrap();

    let recorded = format!("{:?}", exporter.get_finished_metrics().unwrap());
    assert!(recorded.contains("/tests/v1/keyed"), "{recorded}");
    assert!(!recorded.contains(key), "{recorded}");
    Ok(())
}
