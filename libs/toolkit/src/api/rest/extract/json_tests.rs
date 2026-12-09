use axum::Router;
use axum::body::Body;
use axum::http::{Request as HttpRequest, StatusCode, header};
use axum::routing::post;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::Json;

const RESOURCE_TYPE: &str = toolkit_gts::gts_id!("cf.core.http.request.v1~");
const INVALID_ARGUMENT_TYPE: &str =
    "gts://gts.cf.core.errors.err.v1~cf.core.err.invalid_argument.v1~";

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Widget {
    name: String,
}

fn app() -> Router {
    Router::new().route(
        "/widgets",
        post(|Json(w): Json<Widget>| async move { (StatusCode::CREATED, Json(w)) }),
    )
}

async fn post_body(body: &'static str, content_type: &str) -> axum::response::Response {
    let req = HttpRequest::builder()
        .method("POST")
        .uri("/widgets")
        .header(header::CONTENT_TYPE, content_type)
        .body(Body::from(body))
        .unwrap();
    app().oneshot(req).await.unwrap()
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).expect("response body is valid JSON")
}

#[tokio::test]
async fn valid_body_extracts_normally() {
    // Echoes the extracted value back via the `IntoResponse` impl and
    // asserts it, not just the status - a `Json<T>` that silently
    // yielded a wrong, empty, or defaulted payload would still return
    // 201 and pass a status-only assertion.
    let res = post_body(r#"{"name":"a"}"#, "application/json").await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let json = body_json(res).await;
    assert_eq!(json, json!({"name": "a"}));
}

#[tokio::test]
async fn usable_as_a_response_body() {
    // The common `Json(body): Json<Req> -> ... -> Json(resp)` handler
    // shape must compile and round-trip unchanged from `axum::Json`.
    let app = Router::new().route(
        "/widgets",
        post(|Json(w): Json<Widget>| async move { Json(w) }),
    );
    let req = HttpRequest::builder()
        .method("POST")
        .uri("/widgets")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"name":"a"}"#))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();

    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/json"
    );
    let json = body_json(res).await;
    assert_eq!(json, json!({"name": "a"}));
}

#[tokio::test]
async fn malformed_json_returns_400_problem() {
    let res = post_body("{not-json}", "application/json").await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/problem+json"
    );
    let json = body_json(res).await;
    assert_eq!(
        json,
        json!({
            "type": INVALID_ARGUMENT_TYPE,
            "title": "Invalid Argument",
            "status": 400,
            "detail": "Request validation failed",
            "context": {
                "resource_type": RESOURCE_TYPE,
                "field_violations": [{
                    "field": "body",
                    "description": "request body is not valid JSON",
                    "reason": "json_syntax_error",
                }],
            },
        })
    );
}

#[tokio::test]
async fn unknown_field_returns_422_problem_with_code() {
    let res = post_body(r#"{"name":"a","extra":1}"#, "application/json").await;
    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/problem+json"
    );
    let json = body_json(res).await;
    assert_eq!(
        json,
        json!({
            "type": INVALID_ARGUMENT_TYPE,
            "title": "Invalid Argument",
            "status": 422,
            "detail": "Request validation failed",
            "context": {
                "resource_type": RESOURCE_TYPE,
                "field_violations": [{
                    "field": "body",
                    "description": "request body does not match the expected JSON schema",
                    "reason": "invalid_json_body",
                }],
            },
        })
    );
}

#[tokio::test]
async fn invalid_enum_variant_returns_422_problem() {
    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "snake_case")]
    #[allow(dead_code)]
    enum Mode {
        Monotonic,
        Stateless,
    }

    #[derive(Debug, Deserialize)]
    struct WithMode {
        #[allow(dead_code)]
        mode: Mode,
    }

    let app = Router::new().route(
        "/producers",
        post(|Json(_w): Json<WithMode>| async { StatusCode::CREATED }),
    );
    let req = HttpRequest::builder()
        .method("POST")
        .uri("/producers")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"mode":"not_a_real_mode"}"#))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();

    assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/problem+json"
    );
    let json = body_json(res).await;
    assert_eq!(
        json,
        json!({
            "type": INVALID_ARGUMENT_TYPE,
            "title": "Invalid Argument",
            "status": 422,
            "detail": "Request validation failed",
            "context": {
                "resource_type": RESOURCE_TYPE,
                "field_violations": [{
                    "field": "body",
                    "description": "request body does not match the expected JSON schema",
                    "reason": "invalid_json_body",
                }],
            },
        })
    );
}

#[tokio::test]
async fn missing_content_type_returns_415_problem() {
    let res = post_body(r#"{"name":"a"}"#, "text/plain").await;
    assert_eq!(res.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/problem+json"
    );
    let json = body_json(res).await;
    assert_eq!(
        json,
        json!({
            "type": INVALID_ARGUMENT_TYPE,
            "title": "Invalid Argument",
            "status": 415,
            "detail": "Request validation failed",
            "context": {
                "resource_type": RESOURCE_TYPE,
                "field_violations": [{
                    "field": "body",
                    "description": "Expected request with `Content-Type: application/json`",
                    "reason": "missing_json_content_type",
                }],
            },
        })
    );
}

#[tokio::test]
async fn oversized_body_returns_problem_with_axum_status() {
    use axum::extract::DefaultBodyLimit;

    let app = Router::new()
        .route(
            "/widgets",
            post(|Json(_w): Json<Widget>| async { StatusCode::CREATED }),
        )
        .layer(DefaultBodyLimit::max(4));

    let req = HttpRequest::builder()
        .method("POST")
        .uri("/widgets")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"name":"a"}"#))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();

    // `DefaultBodyLimit::max` reports an over-limit body as a
    // `BytesRejection(LengthLimitError)`, which axum resolves to exactly
    // 413 - assert that precisely rather than any 4xx.
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/problem+json"
    );
    let json = body_json(res).await;
    assert_eq!(
        json,
        json!({
            "type": INVALID_ARGUMENT_TYPE,
            "title": "Invalid Argument",
            "status": 413,
            "detail": "Request validation failed",
            "context": {
                "resource_type": RESOURCE_TYPE,
                "field_violations": [{
                    "field": "body",
                    "description": "request body exceeds the size limit",
                    "reason": "json_body_read_error",
                }],
            },
        })
    );
}

#[tokio::test]
async fn usable_via_canonical_prelude_glob_import() {
    // No explicit `use super::Json` here - only the prelude's glob
    // import, mirroring how a handler module actually adopts it. The
    // prelude re-exports the `extract` module (not a flattened
    // name), so the type is reached as `extract::Json`.
    use crate::api::canonical_prelude::*;

    #[derive(Debug, Deserialize)]
    struct FromPrelude {
        #[allow(dead_code)]
        name: String,
    }

    let app = Router::new().route(
        "/via-prelude",
        post(|extract::Json(_w): extract::Json<FromPrelude>| async { StatusCode::CREATED }),
    );
    let req = HttpRequest::builder()
        .method("POST")
        .uri("/via-prelude")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"name":"a"}"#))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
}

/// The diagnostics gate: a secret placed anywhere in a rejected body must not
/// reach the Problem, whatever serde would have said about it, nor the logs.
mod no_input_in_diagnostics {
    use std::collections::BTreeMap;

    use axum::Router;
    use axum::body::Body;
    use axum::http::{Request as HttpRequest, StatusCode, header};
    use axum::routing::post;
    use serde::Deserialize;
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use super::super::Json;
    use super::{INVALID_ARGUMENT_TYPE, RESOURCE_TYPE};

    const SECRET: &str = "s3cr3t-SENTINEL-7f2c";

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    #[allow(dead_code)]
    struct Credentials {
        client_secret: String,
        count: u32,
        #[serde(default)]
        mode: Option<Mode>,
        #[serde(default)]
        custom_metadata: BTreeMap<String, Option<String>>,
    }

    #[derive(Debug, Deserialize)]
    #[serde(rename_all = "snake_case")]
    #[allow(dead_code)]
    enum Mode {
        Monotonic,
    }

    async fn send(body: String) -> (StatusCode, Value, String) {
        // The production error middleware: it enriches the Problem and logs
        // every error response, so the log check below sees a real event.
        let app = Router::new()
            .route(
                "/credentials",
                post(|Json(_c): Json<Credentials>| async { StatusCode::OK }),
            )
            .layer(axum::middleware::from_fn(
                crate::api::canonical_error_layer::canonical_error_middleware,
            ));
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/credentials")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap();
        let res = app.oneshot(req).await.unwrap();
        let status = res.status();
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        (status, serde_json::from_str(&text).unwrap(), text)
    }

    fn problem(status: u16, description: &str, reason: &str) -> Value {
        json!({
            "type": INVALID_ARGUMENT_TYPE,
            "title": "Invalid Argument",
            "status": status,
            "detail": "Request validation failed",
            "instance": "/credentials",
            "context": {
                "resource_type": RESOURCE_TYPE,
                "field_violations": [{
                    "field": "body",
                    "description": description,
                    "reason": reason,
                }],
            },
        })
    }

    async fn assert_data_error_without_secret(body: String) {
        let (status, json, text) = send(body.clone()).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}: {text}");
        assert_eq!(
            json,
            problem(
                422,
                "request body does not match the expected JSON schema",
                "invalid_json_body"
            ),
            "{body}"
        );
        assert!(
            !text.contains("SENTINEL"),
            "the rejection does not quote the body"
        );
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn a_wrong_typed_field_next_to_a_secret() {
        assert_data_error_without_secret(format!(
            r#"{{"client_secret":"{SECRET}","count":"{SECRET}"}}"#
        ))
        .await;
        assert!(
            logs_contain("canonical error response (client)"),
            "guard: the rejection was logged"
        );
        assert!(!logs_contain("SENTINEL"));
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn a_secret_as_an_unknown_field_name() {
        assert_data_error_without_secret(format!(
            r#"{{"client_secret":"x","count":1,"{SECRET}":1}}"#
        ))
        .await;
        assert!(
            logs_contain("canonical error response (client)"),
            "guard: the rejection was logged"
        );
        assert!(!logs_contain("SENTINEL"));
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn a_secret_as_an_unknown_enum_variant() {
        assert_data_error_without_secret(format!(
            r#"{{"client_secret":"x","count":1,"mode":"{SECRET}"}}"#
        ))
        .await;
        assert!(
            logs_contain("canonical error response (client)"),
            "guard: the rejection was logged"
        );
        assert!(!logs_contain("SENTINEL"));
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn a_secret_as_a_map_key_with_a_wrong_typed_value() {
        // The file-storage `custom_metadata` shape: serde's path names the key.
        assert_data_error_without_secret(format!(
            r#"{{"client_secret":"x","count":1,"custom_metadata":{{"{SECRET}":5}}}}"#
        ))
        .await;
        assert!(
            logs_contain("canonical error response (client)"),
            "guard: the rejection was logged"
        );
        assert!(!logs_contain("SENTINEL"));
    }

    #[tokio::test]
    #[tracing_test::traced_test]
    async fn malformed_json_with_a_secret() {
        for body in [
            format!(r#"{{"client_secret":"{SECRET}" "count":1}}"#),
            format!(r#"{{"client_secret":"{SECRET}"#),
            format!(r#"{{"client_secret":{SECRET}}}"#),
        ] {
            let (status, json, text) = send(body.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {text}");
            assert_eq!(
                json,
                problem(400, "request body is not valid JSON", "json_syntax_error"),
                "{body}"
            );
            assert!(
                !text.contains("SENTINEL"),
                "the rejection does not quote the body"
            );
        }
        assert!(
            logs_contain("canonical error response (client)"),
            "guard: the rejection was logged"
        );
        assert!(!logs_contain("SENTINEL"));
    }
}
