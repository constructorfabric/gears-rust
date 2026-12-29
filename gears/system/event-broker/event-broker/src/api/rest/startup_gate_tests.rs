use std::sync::{Arc, OnceLock};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::routing::get;
use event_broker_sdk::backend::Phase;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tokio::sync::watch;
use toolkit::{ClientHub, Gear, RestApiCapability};
use tower::ServiceExt;

use crate::api::rest::routes::route_spec_recorder::RecordingOpenApiRegistry;
use crate::domain::backend::Name;
use crate::infra::backend::Startup;
use crate::test_support::gear_db::ScratchSqlite;
use crate::test_support::mapping_lines;
use crate::test_support::module_boot::module_ctx;
use crate::{EventBrokerModule, test_support};

/// The status and the body of `method path` with no request body.
async fn answer(host: &Router, method: &Method, path: &str) -> (StatusCode, String) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .expect("a valid request");
    let response = host
        .clone()
        .oneshot(request)
        .await
        .expect("the router is infallible");
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("the body arrives")
        .to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

/// Drives every operation `register_rest` declares on a host that already
/// serves another gear's route.
#[tokio::test]
#[tracing_test::traced_test]
async fn every_broker_route_answers_503_until_the_backends_have_started() {
    const OTHER_GEAR: &str = "/other-gear/v1/things";
    const UNKNOWN: &str = "/event-broker/v1/unknown";
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn authz_resolver_sdk::AuthZResolverApi>(Arc::new(
        test_support::authz_doubles::AllowAllAuthZ,
    ));
    let scratch = ScratchSqlite::open("cf-eb-startup-gate-test").await;
    let ctx = module_ctx("standalone", hub, &json!({}), scratch.db().as_ref().clone()).await;
    let mut module = EventBrokerModule::default();
    module.init(&ctx).await.expect("init must succeed");
    let (main, phase) = watch::channel(Phase::Starting);
    let name = Name::parse("main").expect("a valid registry name");
    module.startup = OnceLock::from(Arc::new(Startup::new(vec![(name, phase)])));

    let declared = RecordingOpenApiRegistry::default();
    let host = Router::new().route(OTHER_GEAR, get(|| async { "things" }));
    let host = module
        .register_rest(&ctx, host, &declared)
        .expect("the routes register")
        .layer(axum::middleware::from_fn(
            toolkit::api::canonical_error_middleware,
        ))
        .layer(axum::Extension(
            toolkit_security::SecurityContext::anonymous(),
        ));
    let operations: Vec<(Method, String)> = declared
        .operations
        .lock()
        .expect("operations lock")
        .iter()
        .map(|operation| (operation.method.clone(), operation.path.clone()))
        .collect();
    assert_eq!(operations.len(), 19, "{operations:?}");

    for (method, template) in &operations {
        let path = template.replace("{id}", "00000000-0000-0000-0000-00000000a11d");
        let (status, body) = answer(&host, method, &path).await;
        assert_eq!(
            (status, serde_json::from_str::<Value>(&body).ok()),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Some(json!({
                    "type": "gts://gts.cf.core.errors.err.v1~cf.core.err.service_unavailable.v1~",
                    "title": "Service Unavailable",
                    "status": 503,
                    "detail": "Service temporarily unavailable",
                    "instance": path,
                    "context": {},
                }))
            ),
            "{method} {template}: {body}"
        );
    }
    logs_assert(|lines| {
        let expected = "WARN answering 503 with the generic body error=storage backend \
                        unavailable: registry entry 'main' has not started";
        let logged = mapping_lines(lines);
        if logged == vec![expected; 19] {
            Ok(())
        } else {
            Err(format!("{logged:#?}"))
        }
    });
    let other_gear = (StatusCode::OK, "things".to_owned());
    assert_eq!(answer(&host, &Method::GET, OTHER_GEAR).await, other_gear);
    assert_eq!(
        answer(&host, &Method::GET, UNKNOWN).await.0,
        StatusCode::NOT_FOUND
    );

    main.send_replace(Phase::Started);

    let mut answered = Vec::new();
    for (method, template) in &operations {
        let path = template.replace("{id}", "00000000-0000-0000-0000-00000000a11d");
        let (status, _) = answer(&host, method, &path).await;
        answered.push((method.as_str(), template.as_str(), status.as_u16()));
    }
    // Each handler's own answer to a request with no body and no parameters.
    assert_eq!(
        answered,
        vec![
            ("POST", "/event-broker/v1/events", 400),
            ("POST", "/event-broker/v1/events:batch", 400),
            ("POST", "/event-broker/v1/producers", 415),
            ("GET", "/event-broker/v1/producers/{id}/cursors", 404),
            ("POST", "/event-broker/v1/producers/{id}", 400),
            ("GET", "/event-broker/v1/topics", 200),
            ("GET", "/event-broker/v1/topics/segments", 400),
            ("GET", "/event-broker/v1/event-types", 200),
            ("GET", "/event-broker/v1/events:stream", 400),
            ("GET", "/event-broker/v1/events:sse", 400),
            ("POST", "/event-broker/v1/consumer-groups", 403),
            ("GET", "/event-broker/v1/consumer-groups", 403),
            ("GET", "/event-broker/v1/consumer-groups/{id}", 400),
            ("DELETE", "/event-broker/v1/consumer-groups/{id}", 400),
            ("POST", "/event-broker/v1/subscriptions", 415),
            ("GET", "/event-broker/v1/subscriptions", 403),
            ("GET", "/event-broker/v1/subscriptions/{id}", 403),
            ("DELETE", "/event-broker/v1/subscriptions/{id}", 403),
            ("POST", "/event-broker/v1/subscriptions/{id}", 415),
        ]
    );
    assert_eq!(answer(&host, &Method::GET, OTHER_GEAR).await, other_gear);
}
