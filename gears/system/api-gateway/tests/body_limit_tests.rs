#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Integration tests for request body size limits and compatibility with CORS

use anyhow::Result;
use async_trait::async_trait;
use authn_resolver_sdk::{
    AuthNResolverClient, AuthNResolverError, AuthenticationResult, ClientCredentialsRequest,
};
use axum::{
    Extension, Router,
    body::{Body, to_bytes},
    extract::{Json, Request},
    routing::{head, post, put},
};
use futures_util::{StreamExt as _, stream};
use http::StatusCode;
use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use toolkit::{
    Gear, GearCtx, RestApiCapability,
    api::OperationBuilder,
    config::ConfigProvider,
    contracts::{ApiGatewayCapability, OpenApiRegistry},
};
use toolkit_security::SecurityContext;
use tower::ServiceExt as _;
use uuid::Uuid;

const TOKEN: &str = "valid-token";

struct TestConfigProvider {
    config: serde_json::Value,
}

impl ConfigProvider for TestConfigProvider {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        if gear == "api-gateway" {
            Some(&self.config)
        } else {
            None
        }
    }
}

fn wrap_config(config: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "config": config
    })
}

fn create_test_gear_ctx_with_body_limit(limit_bytes: usize) -> GearCtx {
    let config = wrap_config(&serde_json::json!({
        "bind_addr": "127.0.0.1:0",
        "cors_enabled": true,
        "auth_disabled": true,
        "defaults": {
            "body_limit_bytes": limit_bytes
        }
    }));

    let hub = Arc::new(toolkit::ClientHub::new());

    GearCtx::new(
        "api-gateway",
        Uuid::new_v4(),
        Arc::new(TestConfigProvider { config }),
        hub,
        tokio_util::sync::CancellationToken::new(),
    )
}

#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request, response)]
struct LargePayload {
    data: String,
}

#[derive(Default)]
pub struct BodyLimitTestGear {
    stream_entries: Arc<AtomicUsize>,
}

#[async_trait]
impl Gear for BodyLimitTestGear {
    async fn init(&self, _ctx: &toolkit::GearCtx) -> Result<()> {
        Ok(())
    }
}

impl RestApiCapability for BodyLimitTestGear {
    fn register_rest(
        &self,
        _ctx: &toolkit::GearCtx,
        router: axum::Router,
        openapi: &dyn OpenApiRegistry,
    ) -> Result<axum::Router> {
        let router = OperationBuilder::post("/files/v1/upload")
            .operation_id("test:upload")
            .summary("Upload endpoint with body limit")
            .json_request::<LargePayload>(openapi, "Large payload")
            .max_request_body(4096)
            .anonymous()
            .json_response(http::StatusCode::OK, "Success")
            .json_response(http::StatusCode::PAYLOAD_TOO_LARGE, "Payload too large")
            .handler(post(upload_handler))
            .register(router, openapi);

        let router = OperationBuilder::post("/files/v1/upload/with-extractor-override")
            .operation_id("test:upload_with_extractor_override")
            .json_request::<LargePayload>(openapi, "Large payload")
            .max_request_body(4096)
            .anonymous()
            .json_response(StatusCode::OK, "Success")
            .handler(upload_handler)
            .body_limit(4096, openapi)
            .register(router, openapi);

        let router = OperationBuilder::post("/files/v1/upload/extractor-only")
            .operation_id("test:upload_extractor_only")
            .json_request::<LargePayload>(openapi, "Large payload")
            .anonymous()
            .json_response(StatusCode::OK, "Success")
            .handler(upload_handler)
            .body_limit(4096, openapi)
            .register(router, openapi);

        let router = OperationBuilder::post("/files/v1/{id}/stream")
            .operation_id("test:stream")
            .max_request_body(4096)
            .anonymous()
            .json_response(StatusCode::OK, "Bytes received")
            .handler(stream_handler)
            .register(router, openapi);

        // GET answers an undeclared HEAD, so HEAD gets the GET limit.
        let router = OperationBuilder::get("/files/v1/{id}/stream")
            .operation_id("test:stream_get")
            .max_request_body(4096)
            .anonymous()
            .json_response(StatusCode::OK, "Bytes received")
            .handler(stream_handler)
            .register(router, openapi);

        // An explicit HEAD keeps its own limit, here the default.
        let router = OperationBuilder::get("/files/v1/{id}/head")
            .operation_id("test:head_get")
            .max_request_body(4096)
            .anonymous()
            .json_response(StatusCode::OK, "Bytes received")
            .handler(stream_handler)
            .register(router, openapi);
        let router = OperationBuilder::new(http::Method::HEAD, "/files/v1/{id}/head")
            .operation_id("test:head_explicit")
            .anonymous()
            .json_response(StatusCode::OK, "Bytes received")
            .method_router(head(stream_handler))
            .register(router, openapi);

        // A wildcard route resolves by its template like any other.
        let router = OperationBuilder::post("/blobs/v1/{*key}")
            .operation_id("test:blob")
            .max_request_body(4096)
            .anonymous()
            .json_response(StatusCode::OK, "Bytes received")
            .handler(stream_handler)
            .register(router, openapi);

        let router = OperationBuilder::post("/files/v1/{id}/private")
            .operation_id("test:private_stream")
            .max_request_body(4096)
            .authenticated()
            .no_license_required()
            .json_response(StatusCode::OK, "Bytes received")
            .handler(stream_handler)
            .register(router, openapi);

        Ok(router
            .route("/files/v1/{id}/stream", put(stream_handler))
            .route("/files/v1/other", post(stream_handler))
            .fallback(stream_handler)
            .layer(Extension(Arc::clone(&self.stream_entries))))
    }
}

async fn stream_handler(
    Extension(stream_entries): Extension<Arc<AtomicUsize>>,
    request: Request,
) -> Result<String, StatusCode> {
    stream_entries.fetch_add(1, Ordering::Relaxed);
    let mut frames = request.into_body().into_data_stream();
    let mut received = 0;
    while let Some(frame) = frames.next().await {
        received += frame.map_err(|error| body_error_status(&error))?.len();
    }
    Ok(received.to_string())
}

/// Streaming handlers tell a transport-limit overflow from a client abort by
/// finding `LengthLimitError` in the error chain, so any other error is a 500.
fn body_error_status(error: &axum::Error) -> StatusCode {
    let over_limit =
        std::iter::successors(Some(error as &(dyn std::error::Error + 'static)), |error| {
            error.source()
        })
        .any(<dyn std::error::Error>::is::<http_body_util::LengthLimitError>);
    if over_limit {
        StatusCode::PAYLOAD_TOO_LARGE
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    }
}

/// Accepts only [`TOKEN`].
struct TokenAuthn;

#[async_trait]
impl AuthNResolverClient for TokenAuthn {
    async fn authenticate(
        &self,
        bearer_token: &str,
    ) -> Result<AuthenticationResult, AuthNResolverError> {
        if bearer_token != TOKEN {
            return Err(AuthNResolverError::Unauthorized("invalid token".to_owned()));
        }
        Ok(AuthenticationResult {
            security_context: SecurityContext::builder()
                .subject_id(Uuid::new_v4())
                .subject_tenant_id(Uuid::new_v4())
                .build()
                .unwrap(),
        })
    }

    async fn exchange_client_credentials(
        &self,
        _request: &ClientCredentialsRequest,
    ) -> Result<AuthenticationResult, AuthNResolverError> {
        Err(AuthNResolverError::Internal("not used".to_owned()))
    }
}

async fn finalized_router(prefix: &str, defaults: serde_json::Value) -> (Router, Arc<AtomicUsize>) {
    finalize(prefix, defaults, false).await
}

/// With `auth`, requests authenticate through [`TokenAuthn`].
async fn finalize(
    prefix: &str,
    defaults: serde_json::Value,
    auth: bool,
) -> (Router, Arc<AtomicUsize>) {
    let config = wrap_config(&serde_json::json!({
        "bind_addr": "127.0.0.1:0",
        "auth_disabled": !auth,
        "prefix_path": prefix,
        "cors_enabled": true,
        "cors": {"allowed_origins": ["https://panel.example"]},
        "defaults": defaults,
    }));
    let hub = Arc::new(toolkit::ClientHub::new());
    if auth {
        hub.register::<dyn AuthNResolverClient>(Arc::new(TokenAuthn));
    }
    let ctx = GearCtx::new(
        "api-gateway",
        Uuid::new_v4(),
        Arc::new(TestConfigProvider { config }),
        hub,
        tokio_util::sync::CancellationToken::new(),
    );
    let gateway = api_gateway::ApiGateway::default();
    gateway.init(&ctx).await.unwrap();
    let gear = BodyLimitTestGear::default();
    let router = gear.register_rest(&ctx, Router::new(), &gateway).unwrap();
    let router = gateway
        .rest_finalize(
            &ctx,
            router,
            Arc::new(toolkit::RestHealthcheckRegistry::new()),
        )
        .unwrap();
    (router, gear.stream_entries)
}

async fn http_request(addr: SocketAddr, framing: &str, body: &str) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut connection = TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "POST /edge/files/v1/one/stream HTTP/1.1\r\nHost: localhost\r\nOrigin: https://panel.example\r\nX-Request-Id: body-limit-test\r\nConnection: close\r\nContent-Type: application/octet-stream\r\n{framing}\r\n\r\n{body}",
        );
        connection.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        connection.read_to_string(&mut response).await.unwrap();
        response
    })
    .await
    .expect("gateway response while the connection remains open")
}

#[tokio::test]
async fn registered_stream_enforces_the_transport_limit_over_http() {
    let (router, stream_entries) = finalized_router(
        "/edge",
        serde_json::json!({"body_limit_bytes": 1024, "max_body_limit_bytes": 8192}),
    )
    .await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await });

    let accepted = http_request(addr, "Content-Length: 1025", &"x".repeat(1025)).await;
    assert!(accepted.starts_with("HTTP/1.1 200 "), "{accepted}");
    assert!(accepted.ends_with("\r\n\r\n1025"), "{accepted}");
    assert_eq!(stream_entries.load(Ordering::Relaxed), 1);

    let declared_oversize = http_request(addr, "Content-Length: 4097", "").await;
    assert!(
        declared_oversize.starts_with("HTTP/1.1 413 "),
        "{declared_oversize}"
    );
    assert_eq!(stream_entries.load(Ordering::Relaxed), 1);

    let chunked_body = format!("1000\r\n{}\r\n1\r\nx\r\n0\r\n\r\n", "x".repeat(4096));
    let chunked_oversize = http_request(addr, "Transfer-Encoding: chunked", &chunked_body).await;
    assert!(
        chunked_oversize.starts_with("HTTP/1.1 413 "),
        "{chunked_oversize}"
    );
    assert_eq!(stream_entries.load(Ordering::Relaxed), 2);

    for response in [&accepted, &declared_oversize, &chunked_oversize] {
        let (headers, _) = response.split_once("\r\n\r\n").unwrap();
        assert_eq!(
            header(headers, "access-control-allow-origin"),
            Some("https://panel.example"),
            "{headers}"
        );
        assert_eq!(
            header(headers, "x-request-id"),
            Some("body-limit-test"),
            "{headers}"
        );
    }
    // The gateway's own 413 and the handler's are both problem documents.
    for response in [&declared_oversize, &chunked_oversize] {
        let (headers, body) = response.split_once("\r\n\r\n").unwrap();
        assert_eq!(
            header(headers, "content-type"),
            Some("application/problem+json"),
            "{headers}"
        );
        let problem: serde_json::Value = serde_json::from_str(body).expect(response);
        assert_eq!(problem["status"], 413, "{response}");
    }

    server.abort();
}

fn header<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(found, _)| found.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.trim())
}

#[tokio::test]
async fn transport_limits_scope_by_method_and_path_and_count_streamed_bytes() {
    let (router, stream_entries) = finalized_router(
        "/edge",
        serde_json::json!({"body_limit_bytes": 1024, "max_body_limit_bytes": 8192}),
    )
    .await;
    for (method, path, limit) in [
        ("POST", "/edge/files/v1/one/stream", 4096),
        ("POST", "/edge/blobs/v1/a/b/c", 4096),
        ("GET", "/edge/files/v1/one/stream", 4096),
        ("HEAD", "/edge/files/v1/one/stream", 4096),
        ("HEAD", "/edge/files/v1/one/head", 1024),
        ("PUT", "/edge/files/v1/one/stream", 1024),
        ("POST", "/edge/files/v1/other", 1024),
        ("POST", "/edge/files/v1/not-registered", 1024),
    ] {
        for (size, want) in [
            (limit, StatusCode::OK),
            (limit + 1, StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            for known_length in [true, false] {
                let mut request = Request::builder().method(method).uri(path);
                let body = if known_length {
                    // This stream panics if polled. An oversized declared length must
                    // be rejected before the request can read even one byte.
                    request = request.header(http::header::CONTENT_LENGTH, size);
                    if size > limit {
                        Body::from_stream(stream::poll_fn(
                            |_| -> std::task::Poll<Option<Result<bytes::Bytes, std::io::Error>>> {
                                panic!("oversized request polled its body")
                            },
                        ))
                    } else {
                        Body::from(vec![b'x'; size])
                    }
                } else {
                    let frames = [vec![b'x'; limit], vec![b'x'; size - limit]];
                    Body::from_stream(stream::iter(frames.map(Ok::<_, std::io::Error>)))
                };
                let before = stream_entries.load(Ordering::Relaxed);
                let response = router
                    .clone()
                    .oneshot(request.body(body).unwrap())
                    .await
                    .unwrap();
                assert_eq!(
                    response.status(),
                    want,
                    "{method} {path}, {size} bytes, known length {known_length}"
                );
                let expected_entries = usize::from(!known_length || size <= limit);
                assert_eq!(
                    stream_entries.load(Ordering::Relaxed) - before,
                    expected_entries,
                    "handler entries for {method} {path}, {size} bytes, known length {known_length}"
                );
                // A HEAD response has no body.
                if want == StatusCode::OK && method != "HEAD" {
                    let received = to_bytes(response.into_body(), 32).await.unwrap();
                    assert_eq!(received, size.to_string());
                }
            }
        }
    }
}

#[tokio::test]
async fn declared_transport_limit_cannot_exceed_the_maximum() {
    // Unset, the maximum is the default, so a declaration cannot raise it.
    for (cap, limit) in [(None, 1024), (Some(2048), 2048), (Some(8192), 4096)] {
        let (router, _) = finalized_router(
            "/edge",
            serde_json::json!({
                "body_limit_bytes": 1024,
                "max_body_limit_bytes": cap,
            }),
        )
        .await;
        for (size, want) in [
            (limit, StatusCode::OK),
            (limit + 1, StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let response = router
                .clone()
                .oneshot(
                    Request::post("/edge/files/v1/one/stream")
                        .header(http::header::CONTENT_LENGTH, size)
                        .body(Body::from(vec![b'x'; size]))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), want, "{size} bytes, cap {cap:?}");
        }
    }
}

#[tokio::test]
async fn declared_limit_resolves_without_prefix_and_can_lower_the_default() {
    // The 8 KiB default exceeds the route's 4 KiB declaration, which lowers it.
    let (router, _) = finalized_router("", serde_json::json!({"body_limit_bytes": 8192})).await;
    for (path, size, want) in [
        ("/files/v1/one/stream", 4096, StatusCode::OK),
        ("/files/v1/one/stream", 4097, StatusCode::PAYLOAD_TOO_LARGE),
        ("/files/v1/other", 4097, StatusCode::OK),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::post(path)
                    .header(http::header::CONTENT_LENGTH, size)
                    .body(Body::from(vec![b'x'; size]))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), want, "{path}, {size} bytes");
    }
}

#[tokio::test]
async fn json_extractor_gets_the_smaller_of_transport_and_extractor_limits() {
    let (router, _) = finalized_router(
        "/edge",
        serde_json::json!({"body_limit_bytes": 1024, "max_body_limit_bytes": 8192}),
    )
    .await;
    let payload = serde_json::json!({"data": "x".repeat(1024)}).to_string();
    for (path, status) in [
        ("/edge/files/v1/upload", StatusCode::PAYLOAD_TOO_LARGE),
        (
            "/edge/files/v1/upload/with-extractor-override",
            StatusCode::OK,
        ),
        // A raised extractor limit leaves the 1 KiB transport default in force.
        (
            "/edge/files/v1/upload/extractor-only",
            StatusCode::PAYLOAD_TOO_LARGE,
        ),
    ] {
        for known_length in [true, false] {
            let mut request =
                Request::post(path).header(http::header::CONTENT_TYPE, "application/json");
            let body = if known_length {
                request = request.header(http::header::CONTENT_LENGTH, payload.len());
                Body::from(payload.clone())
            } else {
                // Without a length the transport limit trips inside the extractor's read.
                Body::from_stream(stream::iter([Ok::<_, std::io::Error>(bytes::Bytes::from(
                    payload.clone(),
                ))]))
            };
            let response = router
                .clone()
                .oneshot(request.body(body).unwrap())
                .await
                .unwrap();
            assert_eq!(
                response.status(),
                status,
                "{path}, known length {known_length}"
            );
            if status == StatusCode::OK {
                let body = to_bytes(response.into_body(), 64).await.unwrap();
                assert_eq!(body, "{\"received\":1024}");
            }
        }
    }
}

/// Auth runs inside the body limit: an unauthenticated caller on a raised route is
/// refused without its body being read, and an authenticated one gets the raised limit.
#[tokio::test]
async fn raised_route_keeps_its_limit_with_auth_enabled() {
    let (router, stream_entries) = finalize(
        "/edge",
        serde_json::json!({"body_limit_bytes": 1024, "max_body_limit_bytes": 8192}),
        true,
    )
    .await;
    for (token, size, want) in [
        (None, 2048, StatusCode::UNAUTHORIZED),
        (Some("forged"), 2048, StatusCode::UNAUTHORIZED),
        (Some(TOKEN), 4096, StatusCode::OK),
        (Some(TOKEN), 4097, StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let mut request =
            Request::post("/edge/files/v1/one/private").header(http::header::CONTENT_LENGTH, size);
        if let Some(token) = token {
            request = request.header(http::header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let reads = want == StatusCode::OK;
        let body = if reads {
            Body::from(vec![b'x'; size])
        } else {
            Body::from_stream(stream::poll_fn(
                |_| -> std::task::Poll<Option<Result<bytes::Bytes, std::io::Error>>> {
                    panic!("refused request polled its body")
                },
            ))
        };
        let before = stream_entries.load(Ordering::Relaxed);
        let response = router
            .clone()
            .oneshot(request.body(body).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), want, "token {token:?}, {size} bytes");
        assert_eq!(
            stream_entries.load(Ordering::Relaxed) - before,
            usize::from(reads),
            "handler entries for token {token:?}, {size} bytes"
        );
    }
}

#[tokio::test]
#[tracing_test::traced_test]
async fn startup_logs_each_capped_and_raised_route() {
    let route = "method=POST path=/files/v1/{id}/stream ";
    let lines_for = |lines: &[&str], message: &str| {
        lines
            .iter()
            .filter(|line| line.contains(message) && line.contains(route))
            .map(|line| (*line).to_owned())
            .collect::<Vec<_>>()
    };

    // Unset maximum: the 4 KiB declaration is capped to the 1 KiB default and raises nothing.
    let _unset = finalized_router("/edge", serde_json::json!({"body_limit_bytes": 1024})).await;
    logs_assert(|lines: &[&str]| {
        match (
            lines_for(lines, "route body limit capped").as_slice(),
            lines_for(lines, "route raises the request body limit").as_slice(),
        ) {
            ([capped], []) if capped.contains("declared_bytes=4096 max_bytes=1024") => Ok(()),
            other => Err(format!("{other:?}")),
        }
    });

    // A 2 KiB maximum caps the declaration there, which raises the default.
    let _capped = finalized_router(
        "/edge",
        serde_json::json!({"body_limit_bytes": 1024, "max_body_limit_bytes": 2048}),
    )
    .await;
    logs_assert(|lines: &[&str]| {
        match (
            lines_for(lines, "route body limit capped").as_slice(),
            lines_for(lines, "route raises the request body limit").as_slice(),
        ) {
            ([_, capped], [raised])
                if capped.contains("max_bytes=2048")
                    && raised.contains("limit_bytes=2048 default_bytes=1024") =>
            {
                Ok(())
            }
            other => Err(format!("{other:?}")),
        }
    });
}

async fn upload_handler(Json(payload): Json<LargePayload>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "received": payload.data.len()
    }))
}

#[tokio::test]
async fn test_body_limit_configured() {
    let limit = 1024; // 1KB limit
    let api_gateway = api_gateway::ApiGateway::default();
    let ctx = create_test_gear_ctx_with_body_limit(limit);
    api_gateway.init(&ctx).await.expect("Failed to init");

    let gear = BodyLimitTestGear::default();
    let router = Router::new();
    let router = gear
        .register_rest(&ctx, router, &api_gateway)
        .expect("Failed to register routes");

    let _final_router = api_gateway
        .rest_finalize(
            &ctx,
            router,
            Arc::new(toolkit::RestHealthcheckRegistry::new()),
        )
        .expect("Failed to finalize router");

    // Verify router builds with custom body limit
    let config = api_gateway.get_config();
    assert_eq!(
        config.defaults.body_limit_bytes, limit,
        "Body limit should match config"
    );
}

#[test]
fn configured_maximum_must_allow_the_default_body_limit() {
    let mut defaults = api_gateway::ApiGatewayConfig::default().defaults;
    defaults.body_limit_bytes = 1024;
    defaults.max_body_limit_bytes = Some(1023);
    assert!(defaults.validate().is_err());
    defaults.max_body_limit_bytes = Some(1024);
    defaults.validate().unwrap();
}

#[tokio::test]
async fn test_default_body_limit() {
    let config = wrap_config(&serde_json::json!({
        "bind_addr": "127.0.0.1:0",
        "auth_disabled": true,
    }));

    let hub = Arc::new(toolkit::ClientHub::new());

    let ctx = GearCtx::new(
        "api-gateway",
        Uuid::new_v4(),
        Arc::new(TestConfigProvider { config }),
        hub,
        tokio_util::sync::CancellationToken::new(),
    );

    let api_gateway = api_gateway::ApiGateway::default();
    api_gateway.init(&ctx).await.expect("Failed to init");

    let gear = BodyLimitTestGear::default();
    let router = Router::new();
    let router = gear
        .register_rest(&ctx, router, &api_gateway)
        .expect("Failed to register routes");

    let _final_router = api_gateway
        .rest_finalize(
            &ctx,
            router,
            Arc::new(toolkit::RestHealthcheckRegistry::new()),
        )
        .expect("Failed to finalize router");

    // Verify default body limit is applied (16MB)
    let config = api_gateway.get_config();
    assert_eq!(
        config.defaults.body_limit_bytes,
        16 * 1024 * 1024,
        "Default body limit should be 16MB"
    );
}

#[tokio::test]
async fn test_openapi_includes_413_response() {
    let api_gateway = api_gateway::ApiGateway::default();
    let ctx = create_test_gear_ctx_with_body_limit(1024);
    api_gateway.init(&ctx).await.expect("Failed to init");

    let gear = BodyLimitTestGear::default();
    let router = Router::new();
    let _router = gear
        .register_rest(&ctx, router, &api_gateway)
        .expect("Failed to register routes");

    let openapi = api_gateway
        .build_openapi()
        .expect("Failed to build OpenAPI");
    let json = serde_json::to_value(&openapi).expect("Failed to serialize");

    // Verify 413 response is documented
    // Path is /files/v1/upload, JSON pointer escapes / as ~1
    let upload_op = json
        .pointer("/paths/~1files~1v1~1upload/post")
        .expect("Upload endpoint not found");
    let responses = upload_op.get("responses").expect("Responses not found");
    let response_413 = responses.get("413");
    assert!(
        response_413.is_some(),
        "413 Payload Too Large response should be documented"
    );
}
