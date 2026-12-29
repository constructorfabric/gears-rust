//! The REST error path from an HTTP response to a [`CanonicalError`]: a
//! gateway in front of the provider answers with a plain-text or empty body,
//! and the category the caller sees must still say what happened.
//!
//! 429 is throttling (`ResourceExhausted`, with the `Retry-After` hint when
//! the gateway sent one), 504 and the client's own deadline are
//! `DeadlineExceeded`, and 503 preserves the hint in `ServiceUnavailable`.
//! Gateway text stays out of these errors.

#![cfg(feature = "rest-client")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use axum::Router;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::get;
use toolkit_canonical_errors::{CanonicalError, Problem, ProblemCategory};
use toolkit_contract::runtime::client::{build_default_http_client, send_unary};
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_contract::runtime::transport_error::TransportError;

/// The resource the canonical 404 names: plain data, which no GTS prefix
/// check applies to.
const TYPE_RESOURCE: &str = "gts.cf.types.type.v1~";

/// Text a gateway might put in its body; it must not reach the caller.
const GATEWAY_TEXT: &str = "upstream nginx says: rate limit zone=api exceeded";

/// A FIPS build requires TLS by default and installs no crypto provider. The
/// mock server here is plaintext, so opt in and install one.
fn plaintext_config(base_url: impl Into<String>) -> ClientConfig {
    drop(toolkit_security::tls::configured_provider().install_default());
    ClientConfig::new(base_url).with_require_tls(false)
}

fn retry_after(secs: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::RETRY_AFTER, HeaderValue::from_static(secs));
    headers
}

async fn server() -> String {
    let app = Router::new()
        .route(
            "/429-text-hint",
            get(|| async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    retry_after("7"),
                    GATEWAY_TEXT,
                )
            }),
        )
        .route(
            "/429-empty-hint",
            get(|| async { (StatusCode::TOO_MANY_REQUESTS, retry_after("7")) }),
        )
        .route(
            // Any JSON object parses as a `Problem` (every field has a
            // default), so this one takes the non-canonical problem fallback.
            "/429-json-hint",
            get(|| async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    retry_after("7"),
                    [(header::CONTENT_TYPE, "application/json")],
                    format!(r#"{{"message":"{GATEWAY_TEXT}"}}"#),
                )
            }),
        )
        .route(
            "/429-text",
            get(|| async { (StatusCode::TOO_MANY_REQUESTS, GATEWAY_TEXT) }),
        )
        .route(
            "/429-empty",
            get(|| async { StatusCode::TOO_MANY_REQUESTS }),
        )
        .route(
            "/429-html",
            get(|| async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(header::CONTENT_TYPE, "text/html")],
                    format!("<html><body>{GATEWAY_TEXT}</body></html>"),
                )
            }),
        )
        .route(
            "/504-text",
            get(|| async { (StatusCode::GATEWAY_TIMEOUT, GATEWAY_TEXT) }),
        )
        .route("/504-empty", get(|| async { StatusCode::GATEWAY_TIMEOUT }))
        .route(
            "/504-json",
            get(|| async {
                (
                    StatusCode::GATEWAY_TIMEOUT,
                    [(header::CONTENT_TYPE, "application/json")],
                    format!(r#"{{"message":"{GATEWAY_TEXT}"}}"#),
                )
            }),
        )
        .route(
            // An RFC 9457 problem with no type of its own.
            "/504-about-blank",
            get(|| async {
                (
                    StatusCode::GATEWAY_TIMEOUT,
                    [(header::CONTENT_TYPE, "application/problem+json")],
                    format!(
                        r#"{{"type":"about:blank","title":"Gateway Timeout","status":504,"detail":"{GATEWAY_TEXT}"}}"#
                    ),
                )
            }),
        )
        .route(
            "/429-zero-hint",
            get(|| async { (StatusCode::TOO_MANY_REQUESTS, retry_after("0")) }),
        )
        .route(
            "/503-text",
            get(|| async { (StatusCode::SERVICE_UNAVAILABLE, GATEWAY_TEXT) }),
        )
        .route(
            "/503-text-hint",
            get(|| async { (StatusCode::SERVICE_UNAVAILABLE, retry_after("7"), GATEWAY_TEXT) }),
        )
        .route(
            "/503-zero-hint",
            get(|| async { (StatusCode::SERVICE_UNAVAILABLE, retry_after("0")) }),
        )
        .route(
            "/502-text",
            get(|| async { (StatusCode::BAD_GATEWAY, GATEWAY_TEXT) }),
        )
        .route(
            // A gateway's JSON that claims another status than its response.
            "/429-json-claims-403",
            get(|| async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    retry_after("7"),
                    [(header::CONTENT_TYPE, "application/json")],
                    format!(r#"{{"status":403,"detail":"{GATEWAY_TEXT}"}}"#),
                )
            }),
        )
        .route(
            // A canonical type whose claimed status its category refuses.
            "/429-canonical-claims-500",
            get(|| async {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    retry_after("7"),
                    [(header::CONTENT_TYPE, "application/problem+json")],
                    format!(
                        r#"{{"type":"gts://{}","title":"Not Found","status":500,"detail":"{GATEWAY_TEXT}","context":{{}}}}"#,
                        ProblemCategory::NotFound.gts_fragment()
                    ),
                )
            }),
        )
        .route(
            "/403-json-claims-500",
            get(|| async {
                (
                    StatusCode::FORBIDDEN,
                    [(header::CONTENT_TYPE, "application/json")],
                    format!(r#"{{"status":500,"detail":"{GATEWAY_TEXT}"}}"#),
                )
            }),
        )
        .route(
            "/500-json-claims-429",
            get(|| async {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    [(header::CONTENT_TYPE, "application/json")],
                    format!(r#"{{"status":429,"detail":"{GATEWAY_TEXT}"}}"#),
                )
            }),
        )
        .route(
            "/500-empty",
            get(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
        )
        .route(
            "/problem-404",
            get(|| async {
                let err = CanonicalError::try_from(Problem {
                    problem_type: format!("gts://{}", ProblemCategory::NotFound.gts_fragment()),
                    title: "Not Found".to_owned(),
                    status: Some(404),
                    detail: "type not registered".to_owned(),
                    instance: None,
                    trace_id: None,
                    context: serde_json::json!({
                        "resource_type": TYPE_RESOURCE,
                        "resource_name": "x",
                    }),
                    error_code: None,
                    error_domain: None,
                })
                .unwrap();
                let problem = Problem::from_error(&err).unwrap();
                (
                    StatusCode::NOT_FOUND,
                    [(header::CONTENT_TYPE, "application/problem+json")],
                    serde_json::to_string(&problem).unwrap(),
                )
                    .into_response()
            }),
        )
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                axum::Json(serde_json::json!({}))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// One unary GET with retries off, converted the way a generated client's
/// caller converts it.
async fn canonical(base: &str, path: &str, timeout: Duration) -> CanonicalError {
    let config = plaintext_config(base);
    let client = build_default_http_client("rest-error-canonical", &config).unwrap();
    let url = format!("{base}{path}");
    let err = send_unary::<_, serde_json::Value>(|| Ok(client.get(&url)), Some(timeout))
        .await
        .expect_err("the stub answers every path with an error");
    CanonicalError::from(err)
}

async fn get_canonical(base: &str, path: &str) -> CanonicalError {
    canonical(base, path, Duration::from_secs(10)).await
}

/// What a caller of a REST endpoint would get on the wire.
fn wire(err: &CanonicalError) -> String {
    serde_json::to_string(&Problem::from_error(err).unwrap()).unwrap()
}

fn assert_no_gateway_text(err: &CanonicalError) {
    let wire = wire(err);
    assert!(
        !wire.contains("nginx") && !wire.contains("zone=api"),
        "gateway text reached the caller: {wire}"
    );
}

#[tokio::test]
async fn throttling_with_a_hint_is_resource_exhausted_and_carries_it() {
    let base = server().await;
    for path in [
        "/429-text-hint",
        "/429-empty-hint",
        "/429-json-hint",
        "/429-json-claims-403",
        "/429-canonical-claims-500",
    ] {
        let err = get_canonical(&base, path).await;
        let CanonicalError::ResourceExhausted { ref ctx, .. } = err else {
            panic!("{path}: expected ResourceExhausted, got {err:?}");
        };
        assert_eq!(ctx.violations.len(), 1, "{path}");
        assert_eq!(ctx.violations[0].retry_after_seconds, Some(7), "{path}");
        assert_eq!(err.retry_after_seconds(), Some(7), "{path}");
        assert_eq!(err.status_code(), 429, "{path}");
        assert_no_gateway_text(&err);
    }
}

#[tokio::test]
async fn a_zero_hint_is_kept_as_one_second() {
    let base = server().await;
    let err = get_canonical(&base, "/429-zero-hint").await;
    assert!(matches!(err, CanonicalError::ResourceExhausted { .. }));
    assert_eq!(err.retry_after_seconds(), Some(1));
}

#[tokio::test]
async fn throttling_without_a_hint_is_resource_exhausted_with_no_hint() {
    let base = server().await;
    for path in ["/429-text", "/429-empty", "/429-html"] {
        let err = get_canonical(&base, path).await;
        let CanonicalError::ResourceExhausted { ref ctx, .. } = err else {
            panic!("{path}: expected ResourceExhausted, got {err:?}");
        };
        assert_eq!(ctx.violations.len(), 1, "{path}");
        assert_eq!(ctx.violations[0].retry_after_seconds, None, "{path}");
        assert_eq!(err.retry_after_seconds(), None, "{path}");
        assert_no_gateway_text(&err);
    }
}

#[tokio::test]
async fn gateway_timeout_is_deadline_exceeded() {
    let base = server().await;
    for path in ["/504-text", "/504-empty", "/504-json", "/504-about-blank"] {
        let err = get_canonical(&base, path).await;
        assert!(
            matches!(err, CanonicalError::DeadlineExceeded { .. }),
            "{path}: expected DeadlineExceeded, got {err:?}"
        );
        assert_eq!(err.status_code(), 504, "{path}");
        assert_no_gateway_text(&err);
    }
}

#[tokio::test]
async fn client_timeout_is_deadline_exceeded() {
    let base = server().await;
    let err = canonical(&base, "/slow", Duration::from_millis(50)).await;
    assert!(
        matches!(err, CanonicalError::DeadlineExceeded { .. }),
        "expected DeadlineExceeded, got {err:?}"
    );
    assert_eq!(err.status_code(), 504);
}

#[tokio::test]
async fn service_unavailable_preserves_the_optional_retry_hint() {
    let base = server().await;
    for (path, hint) in [
        ("/503-text", None),
        ("/503-text-hint", Some(7)),
        ("/503-zero-hint", Some(1)),
    ] {
        let err = get_canonical(&base, path).await;
        assert!(
            matches!(err, CanonicalError::ServiceUnavailable { .. }),
            "{path}: {err:?}"
        );
        assert_eq!(err.status_code(), 503, "{path}");
        assert_eq!(err.retry_after_seconds(), hint, "{path}");
        assert_no_gateway_text(&err);
    }
}

#[tokio::test]
async fn statuses_without_a_mapping_stay_internal_and_keep_the_text_server_side() {
    let base = server().await;
    for (path, status) in [
        ("/502-text", 502),
        ("/500-empty", 500),
        ("/500-json-claims-429", 500),
    ] {
        let err = get_canonical(&base, path).await;
        assert!(
            matches!(err, CanonicalError::Internal { .. }),
            "{path}: expected Internal, got {err:?}"
        );
        let diagnostic = err.diagnostic().unwrap();
        assert!(
            diagnostic.starts_with(&format!("HTTP {status}")),
            "{path}: {diagnostic}"
        );
        // The wire form of `Internal` carries a generic detail, not the
        // diagnostic.
        assert_no_gateway_text(&err);
    }
}

#[tokio::test]
async fn a_body_contradicting_a_403_keeps_its_text_from_the_caller() {
    let base = server().await;
    let err = get_canonical(&base, "/403-json-claims-500").await;
    assert!(
        matches!(err, CanonicalError::PermissionDenied { .. }),
        "expected PermissionDenied, got {err:?}"
    );
    assert_no_gateway_text(&err);
}

#[tokio::test]
async fn canonical_problem_keeps_its_category() {
    let base = server().await;
    let err = get_canonical(&base, "/problem-404").await;
    let CanonicalError::NotFound { .. } = err else {
        panic!("expected NotFound, got {err:?}");
    };
    assert_eq!(err.resource_type(), Some(TYPE_RESOURCE));
    assert_eq!(err.resource_name(), Some("x"));
}

#[test]
fn a_non_canonical_problem_keeps_the_header_hint() {
    for status in [429, 503] {
        let err = CanonicalError::from(TransportError::Problem {
            problem: Box::new(Problem {
                problem_type: "https://gateway.example/errors/overloaded".to_owned(),
                title: "Overloaded".to_owned(),
                status: Some(status),
                detail: GATEWAY_TEXT.to_owned(),
                instance: None,
                trace_id: None,
                context: serde_json::json!({}),
                error_code: None,
                error_domain: None,
            }),
            retry_after: Some(Duration::from_secs(3)),
        });
        assert_eq!(err.status_code(), status);
        assert_eq!(err.retry_after_seconds(), Some(3));
        assert_no_gateway_text(&err);
    }
}

#[test]
fn a_canonical_503_keeps_its_own_hint() {
    let unavailable = CanonicalError::service_unavailable()
        .with_retry_after_seconds(7)
        .create();
    let err = CanonicalError::from(TransportError::Problem {
        problem: Box::new(Problem::from_error(&unavailable).unwrap()),
        retry_after: Some(Duration::from_secs(3)),
    });
    assert_eq!(err.retry_after_seconds(), Some(7));
}
