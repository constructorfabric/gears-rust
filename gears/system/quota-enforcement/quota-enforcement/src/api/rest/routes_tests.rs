#![allow(clippy::expect_used)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::{Extension, Router};
use serde_json::{Value, json};
use toolkit::api::openapi_registry::OpenApiRegistryImpl;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::{PATH_PREFIX, register_routes};
use crate::domain::Service;
use crate::test_support::{
    METRIC_TOKENS, PermitTenantsPdp, USER_SUBJECT_TYPE, bound_service, ctx, tenant, unbound_service,
};

fn permitting() -> Arc<PermitTenantsPdp> {
    Arc::new(PermitTenantsPdp::new(vec![tenant().as_uuid()]))
}

fn app(service: Arc<Service>) -> Router {
    register_routes(Router::new(), &OpenApiRegistryImpl::new(), service).layer(Extension(ctx()))
}

async fn send(
    app: &Router,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(format!("{PATH_PREFIX}{path}"));
    let body = match body {
        Some(json) => {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(json.to_string())
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(request.body(body).expect("request"))
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, value)
}

fn create_body() -> Value {
    json!({
        "tenant_id": tenant().as_uuid(),
        "subject": { "type": USER_SUBJECT_TYPE, "id": "u1" },
        "metric": METRIC_TOKENS,
        "quota_type": "gts.cf.core.qe.quota_type.v1~cf.core.qe.consumption.v1",
        "period": "gts.cf.core.qe.period_type.v1~cf.core.qe.month.v1",
        "enforcement_mode": "gts.cf.core.qe.enforcement_type.v1~cf.core.qe.hard.v1",
        "cap": 100,
        "notification_thresholds": [50],
        "metadata": {},
        "source": "gts.cf.core.qe.source_type.v1~cf.core.qe.operator.v1"
    })
}

async fn created(app: &Router) -> Uuid {
    let (status, body) = send(app, Method::POST, "/quotas", Some(create_body())).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    body["id"].as_str().expect("id").parse().expect("uuid")
}

#[tokio::test]
async fn create_answers_201_with_the_view_and_a_location_header() {
    let app = app(bound_service(permitting()).await);
    let request = Request::builder()
        .method(Method::POST)
        .uri(format!("{PATH_PREFIX}/quotas"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(create_body().to_string()))
        .expect("request");
    let response = app.clone().oneshot(request).await.expect("response");
    assert_eq!(response.status(), StatusCode::CREATED);
    let location = response
        .headers()
        .get(header::LOCATION)
        .expect("location")
        .to_str()
        .expect("ascii")
        .to_owned();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let body: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(
        location,
        format!("{PATH_PREFIX}/quotas/{}", body["id"].as_str().expect("id"))
    );
    assert_eq!(body["status"], json!("active"));
    assert_eq!(body["record_version"], json!(1));
    assert_eq!(body["currently_within_window"], json!(true));
    assert_eq!(body["metric_kind"], json!("counter"));
    assert_eq!(body["metadata"], json!({}));
    assert_eq!(
        body["subject"],
        json!({ "type": USER_SUBJECT_TYPE, "id": "u1" })
    );
    assert!(body.get("constraint_contract").is_none());
}

#[tokio::test]
async fn shape_rejections_carry_their_tokens_and_statuses() {
    let app = app(bound_service(permitting()).await);
    let cases: Vec<(Value, StatusCode, &str)> = vec![
        (
            {
                let mut b = create_body();
                b["quota_type"] = json!("gts.cf.core.qe.quota_type.v1~cf.core.qe.rate.v1");
                b.as_object_mut().expect("object").remove("period");
                b
            },
            StatusCode::NOT_IMPLEMENTED,
            "NOT_YET_IMPLEMENTED",
        ),
        (
            {
                let mut b = create_body();
                b["quota_type"] = json!("gts.cf.core.qe.quota_type.v1~cf.core.qe.allocation.v1");
                b["period"] = Value::Null;
                b
            },
            StatusCode::BAD_REQUEST,
            "PERIOD_NOT_ALLOWED",
        ),
        (
            {
                let mut b = create_body();
                b.as_object_mut().expect("object").remove("period");
                b
            },
            StatusCode::BAD_REQUEST,
            "PERIOD_REQUIRED",
        ),
        (
            {
                let mut b = create_body();
                b["cap"] = json!(-1);
                b
            },
            StatusCode::BAD_REQUEST,
            "CAP_MUST_BE_NON_NEGATIVE",
        ),
        (
            {
                let mut b = create_body();
                b["metadata"] = json!({ "weight": "heavy" });
                b
            },
            StatusCode::BAD_REQUEST,
            "QUOTA_METADATA_REJECTED",
        ),
        (
            {
                let mut b = create_body();
                b["bogus"] = json!(1);
                b
            },
            // The toolkit's JSON extractor rejects a body it cannot decode
            // with 422, the platform convention `standard_errors` declares,
            // and a fixed description that never quotes the input.
            StatusCode::UNPROCESSABLE_ENTITY,
            "request body does not match the expected JSON schema",
        ),
    ];
    for (body, expected, token) in cases {
        let (status, answer) = send(&app, Method::POST, "/quotas", Some(body.clone())).await;
        assert_eq!(status, expected, "{body} -> {answer}");
        assert!(answer.to_string().contains(token), "{token}: {answer}");
    }
}

#[tokio::test]
async fn update_gates_rate_before_the_immutable_fields_and_applies_a_patch() {
    let app = app(bound_service(permitting()).await);
    let id = created(&app).await;
    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/quotas/{id}"),
        Some(
            json!({ "quota_type": "gts.cf.core.qe.quota_type.v1~cf.core.qe.rate.v1", "metric": null }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{body}");
    assert!(
        body["detail"]
            .as_str()
            .expect("detail")
            .starts_with("NOT_YET_IMPLEMENTED")
    );

    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/quotas/{id}"),
        Some(json!({ "metric": null })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.to_string().contains("IMMUTABLE_FIELD"), "{body}");

    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/quotas/{id}"),
        Some(json!({ "bogus": 1 })),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "unknown keys fail at the extractor: {body}"
    );

    let (status, body) = send(
        &app,
        Method::PATCH,
        &format!("/quotas/{id}"),
        Some(json!({ "cap": 250, "fail_open_hint": true })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["cap"], json!(250));
    assert_eq!(body["fail_open_hint"], json!(true));
    assert_eq!(body["record_version"], json!(2));
}

/// Percent-encode a query value: spaces and quotes, the characters `$filter`
/// carries that a URI cannot.
fn enc(raw: &str) -> String {
    raw.replace(' ', "%20").replace('\'', "%27")
}

/// A crafted continuation, for the cursor contract's refusals.
fn crafted_cursor(sort: &str, direction: &str, hash: Option<&str>) -> String {
    toolkit_odata::CursorV1 {
        k: vec!["AZM".to_owned()],
        o: toolkit_odata::SortDir::Asc,
        s: sort.to_owned(),
        f: hash.map(str::to_owned),
        d: direction.to_owned(),
    }
    .encode()
    .expect("cursor")
}

async fn list(app: &Router, query: &str) -> (StatusCode, Value) {
    send(app, Method::GET, &format!("/quotas?{query}"), None).await
}

#[tokio::test]
async fn reads_one_quota_and_answers_404_for_an_unknown_id() {
    let app = app(bound_service(permitting()).await);
    let first = created(&app).await;
    let (status, body) = send(&app, Method::GET, &format!("/quotas/{first}"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], json!(first.to_string()));

    let (status, body) = send(
        &app,
        Method::GET,
        &format!("/quotas/{}", Uuid::from_u128(404)),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(body.to_string().contains("cf.core.qe.quota.v1"), "{body}");
}

#[tokio::test]
async fn the_list_filters_through_odata_and_pages_forward_with_a_bound_cursor() {
    let app = app(bound_service(permitting()).await);
    let first = created(&app).await;
    let second = created(&app).await;
    let third = created(&app).await;

    let (status, body) = list(&app, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"].as_array().map(Vec::len), Some(3), "{body}");
    assert!(body["page_info"]["next_cursor"].is_null(), "{body}");
    assert!(body["page_info"]["prev_cursor"].is_null(), "{body}");

    let every_field = format!(
        "tenant_id eq {} and subject_type eq '{USER_SUBJECT_TYPE}' and subject_id eq 'u1' \
         and metric eq '{METRIC_TOKENS}' and status eq 'active' and id eq {third}",
        tenant().as_uuid()
    );
    let (status, body) = list(&app, &format!("$filter={}", enc(&every_field))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"].as_array().map(Vec::len), Some(1), "{body}");
    assert_eq!(body["items"][0]["id"], json!(third.to_string()));

    for order in ["id", "id asc"] {
        let (status, body) = list(&app, &format!("$orderby={}", enc(order))).await;
        assert_eq!(status, StatusCode::OK, "{order}: {body}");
    }

    let filter = enc(&format!("id in ({first}, {second})"));
    let (status, body) = list(&app, &format!("$filter={filter}&$top=1")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"][0]["id"], json!(first.to_string()));
    assert_eq!(body["page_info"]["limit"], json!(1));
    assert!(
        body["page_info"]["prev_cursor"].is_null(),
        "forward only: {body}"
    );
    let cursor = body["page_info"]["next_cursor"]
        .as_str()
        .expect("more rows follow")
        .to_owned();

    let (status, body) = list(&app, &format!("$filter={filter}&limit=1&cursor={cursor}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"][0]["id"], json!(second.to_string()));
    assert!(body["page_info"]["next_cursor"].is_null(), "{body}");

    // The cursor is bound to the effective filter: changing or dropping it is refused.
    let narrower = enc(&format!("id in ({first})"));
    for (query, reason) in [
        (
            format!("$filter={narrower}&cursor={cursor}"),
            "FILTER_MISMATCH",
        ),
        (format!("cursor={cursor}"), "FILTER_MISMATCH"),
        (
            format!("$filter={filter}&cursor={cursor}&$orderby=id"),
            "ORDER_WITH_CURSOR",
        ),
    ] {
        let (status, body) = list(&app, &query).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        assert!(body.to_string().contains(reason), "{query}: {body}");
    }
}

#[tokio::test]
async fn the_list_refuses_what_its_grammar_does_not_hold_with_a_400_naming_why() {
    let app = app(bound_service(permitting()).await);
    let _ = created(&app).await;
    let tenant_id = tenant().as_uuid();
    let backward = crafted_cursor("+id", "bwd", Some("0000000000000000"));
    let unbound = crafted_cursor("+id", "fwd", None);
    let other_order = crafted_cursor("+version", "fwd", Some("0000000000000000"));
    for (query, reason) in [
        // The former plain parameters are gone, not ignored.
        (format!("tenant_id={tenant_id}"), "UNSUPPORTED_QUERY_PARAM"),
        (format!("id={tenant_id}"), "UNSUPPORTED_QUERY_PARAM"),
        ("$select=id".to_owned(), "UNSUPPORTED_QUERY_PARAM"),
        // Operators, connectives and fields outside the allow-list.
        (
            format!("$filter={}", enc("metric ne 'x'")),
            "INVALID_FILTER",
        ),
        (
            format!("$filter={}", enc("metric eq 'a' or metric eq 'b'")),
            "INVALID_FILTER",
        ),
        (
            format!("$filter={}", enc("not (status eq 'active')")),
            "INVALID_FILTER",
        ),
        (
            format!("$filter={}", enc("contains(subject_id, 'u')")),
            "INVALID_FILTER",
        ),
        (
            format!("$filter={}", enc("metric in ('a', 'b')")),
            "INVALID_FILTER",
        ),
        (
            format!("$filter={}", enc("metric eq 'a' and metric eq 'b'")),
            "INVALID_FILTER",
        ),
        (format!("$filter={}", enc("cap eq 5")), "INVALID_FILTER"),
        (
            format!("$filter={}", enc("tenant_id eq 'not-a-uuid'")),
            "INVALID_FILTER",
        ),
        // Well-formed, but not a value the list understands.
        (
            format!(
                "$filter={}",
                enc(&format!("subject_type eq '{USER_SUBJECT_TYPE}'"))
            ),
            "LIST_SUBJECT_INCOMPLETE",
        ),
        (
            format!("$filter={}", enc("status eq 'paused'")),
            "STATUS_INVALID",
        ),
        (
            format!("$filter={}", enc("metric eq 'not-a-metric'")),
            "METRIC_INVALID",
        ),
        // Ordering: the cursor's keyset order only.
        (
            format!("$orderby={}", enc("id desc")),
            "INVALID_ORDERBY_FIELD",
        ),
        ("$orderby=metric".to_owned(), "INVALID_ORDERBY_FIELD"),
        // Page size and continuation.
        ("$top=0".to_owned(), "INVALID_LIMIT"),
        ("$top=501".to_owned(), "INVALID_LIMIT"),
        ("cursor=not-a-cursor".to_owned(), "INVALID_CURSOR"),
        (format!("cursor={backward}"), "INVALID_CURSOR"),
        (format!("cursor={unbound}"), "FILTER_MISMATCH"),
        (format!("cursor={other_order}"), "ORDER_MISMATCH"),
    ] {
        let (status, body) = list(&app, &query).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        assert!(body.to_string().contains(reason), "{query}: {body}");
    }
    let (status, body) = list(&app, "$top=1&limit=1").await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "one page size, not two: {body}"
    );
}

#[tokio::test]
async fn the_openapi_document_publishes_the_list_allow_list_and_its_one_order() {
    let registry = OpenApiRegistryImpl::new();
    let _router = register_routes(Router::new(), &registry, unbound_service(permitting()));
    let spec = registry
        .build_openapi(&toolkit::api::OpenApiInfo::default())
        .expect("spec");
    let spec = serde_json::to_value(&spec).expect("spec json");
    let list = &spec["paths"]["/quota-enforcement/v1/quotas"]["get"];
    assert_eq!(
        list["x-odata-filter"]["allowedFields"],
        json!({
            "id": ["eq", "in"],
            "tenant_id": ["eq"],
            "subject_type": ["eq"],
            "subject_id": ["eq"],
            "metric": ["eq"],
            "status": ["eq"]
        }),
        "{list}"
    );
    assert!(
        list.get("x-odata-orderby").is_none(),
        "no order beyond `id asc`: {list}"
    );
    let names: Vec<&str> = list["parameters"]
        .as_array()
        .expect("parameters")
        .iter()
        .filter_map(|p| p["name"].as_str())
        .collect();
    for name in ["$filter", "$orderby", "$top", "limit", "cursor"] {
        assert!(names.contains(&name), "{name} undeclared: {names:?}");
    }
    for gone in [
        "tenant_id",
        "subject_type",
        "subject_id",
        "metric",
        "status",
        "id",
    ] {
        assert!(!names.contains(&gone), "{gone} still declared: {names:?}");
    }
}

#[tokio::test]
async fn deactivate_answers_200_with_the_outcome_and_is_terminal() {
    let app = app(bound_service(permitting()).await);
    let id = created(&app).await;
    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/quotas/{id}/deactivate"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "resolved_leases": [] }));
    let (status, body) = send(
        &app,
        Method::POST,
        &format!("/quotas/{id}/deactivate"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("QUOTA_DEACTIVATED"), "{body}");
    let (status, body) = send(&app, Method::GET, &format!("/quotas/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], json!("deactivated"));
}

#[tokio::test]
async fn an_unbound_service_answers_503_not_ready() {
    let app = app(unbound_service(permitting()));
    let (status, body) = send(&app, Method::POST, "/quotas", Some(create_body())).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(body.to_string().contains("NOT_READY"), "{body}");
}

#[tokio::test]
async fn the_five_operations_are_registered_in_the_openapi_document() {
    let registry = OpenApiRegistryImpl::new();
    let _router = register_routes(Router::new(), &registry, unbound_service(permitting()));
    let spec = registry
        .build_openapi(&toolkit::api::OpenApiInfo::default())
        .expect("spec");
    let rendered = serde_json::to_string(&spec).expect("spec json");
    for operation in [
        "quota_enforcement.create_quota",
        "quota_enforcement.get_quota",
        "quota_enforcement.list_quotas",
        "quota_enforcement.update_quota",
        "quota_enforcement.deactivate_quota",
    ] {
        assert!(rendered.contains(operation), "{operation} missing");
    }
}
