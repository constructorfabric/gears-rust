//! Router-level tests for the record forget route. The security context the
//! gateway injects in production is injected with an `Extension` layer.

use std::sync::Arc;

use authz_resolver_sdk::AuthZResolverApi;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode, header};
use axum::{Extension, Router};
use serde_json::{Value, json};
use toolkit::api::OpenApiRegistryImpl;
use tower::ServiceExt;

use crate::api::rest::dto::ForgottenRecordDto;
use crate::api::rest::routes::register_record_forget_route;
use crate::domain::record_forget::{PROVENANCE_LIMIT, VERSION_LIMIT};
use crate::domain::record_intake::{IdentityParts, RecordKey};
use crate::test_support::{AllowResolver, DenyResolver, ForgettingConnector, context_of};

fn routes(connector: &ForgettingConnector, resolver: Arc<dyn AuthZResolverApi>) -> Router {
    register_record_forget_route(
        Router::new(),
        &OpenApiRegistryImpl::new(),
        Arc::new(connector.service(resolver)),
    )
    .layer(Extension(context_of(connector.connector, connector.tenant)))
}

async fn send(
    connector: &ForgettingConnector,
    resolver: Arc<dyn AuthZResolverApi>,
    body: &Value,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let response = routes(connector, resolver)
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!(
                    "/construct/v1/records/forget?tenant={}",
                    connector.tenant
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (
        status,
        headers,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn a_connector_is_answered_200_with_the_counts_and_its_record_identity_goes() {
    let connector = ForgettingConnector::new();
    let body = json!({
        "records": [{ "subject_id": connector.subject, "provenance": "msg-1", "version": "v1" }]
    });

    let (status, headers, answer) = send(&connector, Arc::new(AllowResolver), &body).await;

    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        answer,
        json!({ "removed": 1, "kept": 1, "under_review": 0 })
    );
    assert_eq!(
        headers
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let connector_id = connector.connector.to_string();
    assert_eq!(
        *connector.ids.0.lock().unwrap(),
        [(
            connector.tenant,
            vec![RecordKey::of(IdentityParts {
                connector: &connector_id,
                provenance: "msg-1",
                version: "v1",
            })]
        )]
    );
}

#[tokio::test]
async fn no_records_a_refused_connector_or_an_unknown_field_changes_nothing() {
    let connector = ForgettingConnector::new();
    let record = json!({ "subject_id": connector.subject, "provenance": "msg-1", "version": "v1" });
    let cases = [
        (
            json!({ "records": [] }),
            Arc::new(AllowResolver) as Arc<dyn AuthZResolverApi>,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json!({ "records": [record.clone()] }),
            Arc::new(DenyResolver),
            StatusCode::FORBIDDEN,
        ),
        (
            json!({ "records": [record], "all": true }),
            Arc::new(AllowResolver),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ];

    for (body, resolver, expected) in cases {
        let (status, _, answer) = send(&connector, resolver, &body).await;

        assert_eq!(status, expected, "{body}: {answer}");
    }
    assert!(connector.writer.plans().is_empty());
    assert!(connector.ids.0.lock().unwrap().is_empty());
}

#[test]
fn the_documented_lengths_are_those_the_forget_takes() {
    let schema =
        serde_json::to_value(<ForgottenRecordDto as utoipa::PartialSchema>::schema()).unwrap();

    assert_eq!(
        schema["properties"]["provenance"]["maxLength"],
        PROVENANCE_LIMIT
    );
    assert_eq!(schema["properties"]["version"]["maxLength"], VERSION_LIMIT);
}
