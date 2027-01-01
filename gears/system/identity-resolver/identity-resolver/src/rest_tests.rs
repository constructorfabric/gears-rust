//! The router of the resolver: served only on request, not cacheable, bounded
//! bodies and documented problems. The check of the token is the one of the host
//! and has its tests in `tests/remote_role.rs`.

use axum::body::Body;
use axum::http::Request;
use identity_resolver_sdk::testing::MockIdentityResolver;
use identity_resolver_sdk::{GetUsersResponse, UserId};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::ClientHub;
use toolkit::api::{OpenApiInfo, OpenApiRegistryImpl};
use toolkit::config::ConfigProvider;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_security::SecurityContext;
use tower::ServiceExt as _;
use types_registry_sdk::PlatformTypesRegistryApi;
use types_registry_sdk::testing_platform::Call;
use uuid::Uuid;

use super::*;
use crate::domain::test_support::{
    HIDDEN, MISSING, NAME, STRANGER, TENANT, USER, hub_with, in_tenant, named_user, records, users,
    viewer,
};

const USERS: &str = "/identity-resolver/v1/users/lookup";
const IN_TENANT: &str = "/identity-resolver/v1/user-in-tenant/lookup";

#[resource_error(toolkit_gts::gts_id!("cf.test.identity.plugin.v1~"))]
struct Plugin;

struct Config(Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, _gear: &str) -> Option<&Value> {
        Some(&self.0)
    }
}

/// The gear with the settings `rest` over `plugin`, and what it mounts. The context
/// stands in for the one that the check of the host adds.
async fn serve(
    plugin: &Arc<MockIdentityResolver>,
    rest: Value,
    viewer: SecurityContext,
) -> (IdentityResolver, axum::Router, Value) {
    serve_on(hub_with(plugin.clone()).0, rest, viewer).await
}

async fn serve_on(
    hub: Arc<ClientHub>,
    rest: Value,
    viewer: SecurityContext,
) -> (IdentityResolver, axum::Router, Value) {
    let config = json!({ "config": { "vendor": "acme", "rest": rest } });
    let ctx = GearCtx::new(
        IdentityResolver::MODULE_NAME,
        Uuid::from_u128(1),
        Arc::new(Config(config)),
        hub,
        CancellationToken::new(),
    );
    let gear = IdentityResolver::default();
    gear.init(&ctx).await.expect("init");
    gear.post_init(&ctx).await.expect("post_init");
    let openapi = OpenApiRegistryImpl::new();
    let router = gear
        .register_rest(&ctx, axum::Router::new(), &openapi)
        .expect("register_rest")
        .layer(axum::Extension(viewer));
    let spec = openapi.build_openapi(&OpenApiInfo::default()).unwrap();
    (gear, router, serde_json::to_value(spec).unwrap())
}

async fn enabled(plugin: &Arc<MockIdentityResolver>) -> axum::Router {
    enabled_for(plugin, viewer()).await
}

async fn enabled_for(plugin: &Arc<MockIdentityResolver>, viewer: SecurityContext) -> axum::Router {
    serve(plugin, json!({ "enabled": true }), viewer).await.1
}

fn post(path: &str, content_type: Option<&str>, body: impl Into<Body>) -> Request<Body> {
    let mut request = Request::post(path);
    if let Some(content_type) = content_type {
        request = request.header(header::CONTENT_TYPE, content_type);
    }
    request.body(body.into()).unwrap()
}

fn json_post(path: &str, body: &impl serde::Serialize) -> Request<Body> {
    let body = serde_json::to_string(body).unwrap();
    post(path, Some("application/json"), body)
}

/// Status, `Cache-Control` and the body as text.
async fn send(
    router: &axum::Router,
    request: Request<Body>,
) -> (StatusCode, Option<String>, String) {
    let response = router.clone().oneshot(request).await.expect("a response");
    let status = response.status();
    let cache = response.headers().get(header::CACHE_CONTROL);
    let cache = cache.map(|value| value.to_str().unwrap().to_owned());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("a body");
    (status, cache, String::from_utf8(bytes.to_vec()).unwrap())
}

/// One request for each operation.
fn lookups() -> [Request<Body>; 2] {
    [
        json_post(USERS, &users(&[USER])),
        json_post(IN_TENANT, &in_tenant(USER)),
    ]
}

#[tokio::test]
async fn by_default_nothing_is_served_or_listed() {
    let plugin = records();
    let (gear, router, spec) = serve(&plugin, json!({}), viewer()).await;

    for request in lookups() {
        let (status, _, _) = send(&router, request).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    assert!(!gear.advertised_in_directory());
    assert_eq!(spec["paths"].as_object().map_or(0, serde_json::Map::len), 0);
    assert_eq!(plugin.call_count(), 0);
}

#[tokio::test]
async fn an_enabled_resolver_serves_both_operations_and_is_listed() {
    let plugin = records();
    let (gear, router, _) = serve(&plugin, json!({ "enabled": true }), viewer()).await;

    let answers = [
        json!({ "users": [named_user()] }),
        json!({ "in_tenant": true }),
    ];
    for (request, answer) in lookups().into_iter().zip(answers) {
        let (status, cache, body) = send(&router, request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), answer);
    }
    assert!(gear.advertised_in_directory());
    assert_eq!(plugin.call_count(), 2);
}

/// The start-up selects nothing. The first request does, and the later ones use its
/// selection.
#[tokio::test]
async fn the_first_request_selects_the_plugin() {
    for first in lookups() {
        let (hub, registry) = hub_with(records());
        let (_, router, _) = serve_on(hub, json!({ "enabled": true }), viewer()).await;
        assert_eq!(registry.calls(Call::List), 0);

        for request in std::iter::once(first).chain(lookups()) {
            let (status, _, body) = send(&router, request).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(registry.calls(Call::List), 1);
        }
    }
}

/// The routes are there without a types registry. A failed selection is not kept.
#[tokio::test]
async fn each_request_is_unavailable_until_the_registry_is_there() {
    let (hub, registry) = hub_with(records());
    hub.remove::<dyn PlatformTypesRegistryApi>();
    let rest = json!({ "enabled": true });
    let (gear, router, _) = serve_on(Arc::clone(&hub), rest, viewer()).await;

    assert!(gear.advertised_in_directory());
    for request in lookups() {
        let (status, _, body) = send(&router, request).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    }

    registry.install(&hub);
    for request in lookups() {
        let (status, _, body) = send(&router, request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
}

/// Status, all headers and the body, as they go over the wire.
async fn everything(router: &axum::Router, request: Request<Body>) -> (String, Vec<u8>) {
    let response = router.clone().oneshot(request).await.expect("a response");
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("a body");
    (format!("{parts:?}"), bytes.to_vec())
}

#[tokio::test]
async fn a_missing_and_a_hidden_user_are_the_same_byte_for_byte() {
    let router = enabled(&records()).await;
    let user = |id: UserId| json_post(USERS, &users(&[id]));

    let missing = everything(&router, user(MISSING)).await;
    assert_eq!(missing.1, br#"{"users":[]}"#);
    assert_eq!(missing, everything(&router, user(HIDDEN)).await);
}

/// A viewer without the permission learns nothing from the refusal either.
#[tokio::test]
async fn a_refusal_is_the_same_byte_for_byte_for_every_user() {
    let router = enabled_for(&records(), STRANGER.context()).await;
    for path in [USERS, IN_TENANT] {
        let request = |id| match path {
            USERS => json_post(USERS, &users(&[id])),
            _ => json_post(IN_TENANT, &in_tenant(id)),
        };
        let refusal = everything(&router, request(USER)).await;
        assert!(refusal.0.contains("status: 403"), "{path}: {}", refusal.0);
        for id in [HIDDEN, MISSING] {
            assert_eq!(refusal, everything(&router, request(id)).await, "{path}");
        }
    }
}

/// A refused request must not send the id of the user back: it would get into
/// the logs of whoever asked.
#[tokio::test]
async fn a_bad_request_is_a_problem_that_does_not_quote_it() {
    let plugin = records();
    let router = enabled(&plugin).await;
    let quoted = "alice@example.com";
    let json = Some("application/json");
    let too_many: Vec<_> = (1..102).map(Uuid::from_u128).collect();
    for (request, expected) in [
        (post(USERS, json, "{"), StatusCode::BAD_REQUEST),
        (json_post(USERS, &users(&[])), StatusCode::BAD_REQUEST),
        (
            json_post(USERS, &json!({ "tenant_id": TENANT, "user_ids": too_many })),
            StatusCode::BAD_REQUEST,
        ),
        (
            json_post(
                USERS,
                &json!({ "tenant_id": TENANT, "user_ids": [Uuid::nil()] }),
            ),
            StatusCode::BAD_REQUEST,
        ),
        (
            json_post(
                IN_TENANT,
                &json!({ "tenant_id": TENANT, "user_id": Uuid::nil() }),
            ),
            StatusCode::BAD_REQUEST,
        ),
        // The parser quotes a value of the wrong type.
        (
            json_post(USERS, &json!({ "tenant_id": TENANT, "user_ids": [quoted] })),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json_post(USERS, &json!({ "tenant_id": TENANT, "user_ids": quoted })),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json_post(
                IN_TENANT,
                &json!({ "tenant_id": TENANT, "user_id": quoted }),
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json_post(IN_TENANT, &json!({ "tenant_id": TENANT })),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        // A question that this version does not know.
        (
            json_post(
                USERS,
                &json!({ "tenant_id": TENANT, "user_ids": [USER], "later": quoted }),
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json_post(
                IN_TENANT,
                &json!({ "tenant_id": TENANT, "user_id": USER, "later": quoted }),
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        // A model is an object, also on the wire.
        (
            json_post(USERS, &json!([TENANT, [USER]])),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json_post(IN_TENANT, &json!([TENANT, USER])),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json_post(
                USERS,
                &json!({ "tenant_id": Uuid::nil(), "user_ids": [quoted] }),
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (post(USERS, None, "{}"), StatusCode::UNSUPPORTED_MEDIA_TYPE),
        (
            post(USERS, Some("text/plain"), "{}"),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
        (
            post(IN_TENANT, None, "{}"),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
    ] {
        let (status, cache, body) = send(&router, request).await;
        assert_eq!(status, expected, "{body}");
        assert_eq!(cache.as_deref(), Some("no-store"), "{expected}");
        assert!(!body.contains("alice"), "{body}");
        assert!(!body.contains(&USER.0.to_string()), "{body}");
        let problem: Value = serde_json::from_str(&body).expect("a problem");
        assert_eq!(problem["status"], expected.as_u16());
    }
    assert_eq!(plugin.call_count(), 0);
}

/// A `400` says which field is wrong and why, by a fixed code.
#[tokio::test]
async fn a_refused_request_names_the_field_and_the_reason() {
    let plugin = records();
    let router = enabled(&plugin).await;
    let too_many: Vec<_> = (1..102).map(Uuid::from_u128).collect();
    let nil = Uuid::nil();
    for (request, field, reason) in [
        (json_post(USERS, &users(&[])), "user_ids", "NO_IDS"),
        (
            json_post(USERS, &json!({ "tenant_id": TENANT, "user_ids": too_many })),
            "user_ids",
            "TOO_MANY_IDS",
        ),
        (
            json_post(USERS, &json!({ "tenant_id": TENANT, "user_ids": [nil] })),
            "user_ids",
            "NIL_ID",
        ),
        (
            json_post(USERS, &json!({ "tenant_id": nil, "user_ids": [USER] })),
            "tenant_id",
            "NIL_ID",
        ),
        (
            json_post(IN_TENANT, &json!({ "tenant_id": nil, "user_id": USER })),
            "tenant_id",
            "NIL_ID",
        ),
        (
            json_post(IN_TENANT, &json!({ "tenant_id": TENANT, "user_id": nil })),
            "user_id",
            "NIL_ID",
        ),
    ] {
        let (status, _, body) = send(&router, request).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains(&format!("\"{field}\"")), "{field}: {body}");
        assert!(body.contains(reason), "{reason}: {body}");
        assert!(!body.contains(&USER.0.to_string()), "{body}");
    }
    assert_eq!(plugin.call_count(), 0);
}

/// `body` with blanks up to `len` bytes.
fn padded(body: &impl serde::Serialize, len: usize) -> String {
    let body = serde_json::to_string(body).unwrap();
    format!("{body:len$}")
}

#[tokio::test]
async fn a_body_above_the_limit_is_refused() {
    let plugin = records();
    let limit = 5 * 1024;
    let rest = json!({ "enabled": true, "max_body_bytes": limit });
    let (_, router, _) = serve(&plugin, rest, viewer()).await;
    let json = Some("application/json");

    for path in [USERS, IN_TENANT] {
        let body = |len| match path {
            USERS => padded(&users(&[USER]), len),
            _ => padded(&in_tenant(USER), len),
        };
        let (status, _, text) = send(&router, post(path, json, body(limit))).await;
        assert_eq!(status, StatusCode::OK, "{path}: {text}");
        let (status, cache, text) = send(&router, post(path, json, body(limit + 1))).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{path}");
        let problem: Value = serde_json::from_str(&text).expect("a problem");
        assert_eq!(problem["status"], 413, "{path}");
        assert_eq!(cache.as_deref(), Some("no-store"), "{path}");
    }
    assert_eq!(plugin.call_count(), 2);
}

/// 100 different ids fit into the smallest limit, and repeated ones only up to it.
#[tokio::test]
async fn a_full_lookup_fits_and_the_limit_bounds_the_repeats() {
    let plugin = records();
    let limit = 5 * 1024;
    let rest = json!({ "enabled": true, "max_body_bytes": limit });
    let (_, router, _) = serve(&plugin, rest, viewer()).await;
    let all: Vec<_> = (0..100)
        .map(|n| UserId(Uuid::from_u128(u128::MAX - n)))
        .collect();

    let (status, _, body) = send(&router, json_post(USERS, &users(&all))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, _) = send(&router, json_post(USERS, &users(&[USER; 200]))).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(plugin.call_count(), 1);
}

#[tokio::test]
async fn a_failure_of_the_plugin_is_a_problem_without_its_text() {
    const SENTINEL: &str = "plugin-sentinel-29aa";
    let plugin = records();
    let router = enabled(&plugin).await;
    let unavailable = CanonicalError::service_unavailable().with_detail(SENTINEL);
    for (error, expected) in [
        (unavailable.create(), StatusCode::SERVICE_UNAVAILABLE),
        (
            CanonicalError::internal(SENTINEL).create(),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            Plugin::not_found(SENTINEL).with_resource(SENTINEL).create(),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        // About the viewer: the plugin says it, and the resolver keeps the category.
        (
            CanonicalError::unauthenticated()
                .with_reason(SENTINEL)
                .create(),
            StatusCode::UNAUTHORIZED,
        ),
        (
            Plugin::permission_denied().with_reason(SENTINEL).create(),
            StatusCode::FORBIDDEN,
        ),
    ] {
        plugin.fail_with(error);
        for request in lookups() {
            let (status, cache, body) = send(&router, request).await;
            assert_eq!(status, expected, "{body}");
            assert_eq!(cache.as_deref(), Some("no-store"), "{expected}");
            assert!(!body.contains(SENTINEL), "{body}");
        }
    }
}

#[tokio::test]
async fn an_answer_that_breaks_the_contract_is_a_500_without_names() {
    let plugin = records();
    let router = enabled(&plugin).await;
    plugin.users_returns(Ok(GetUsersResponse::new(vec![named_user(), named_user()])));

    let (status, _, body) = send(&router, json_post(USERS, &users(&[USER]))).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(!body.contains(NAME) && !body.contains(&USER.0.to_string()));
}

#[tokio::test]
async fn openapi_has_both_routes_with_their_problems_and_exposes_none() {
    let (_, _, spec) = serve(&records(), json!({ "enabled": true }), viewer()).await;

    let paths = spec["paths"].as_object().expect("paths");
    assert_eq!(paths.len(), 2);
    for path in [USERS, IN_TENANT] {
        let operation = &paths[path]["post"];
        assert!(operation["requestBody"].is_object(), "{path}");
        let responses = operation["responses"].as_object().expect("responses");
        for status in [
            "200", "400", "401", "403", "413", "415", "422", "500", "503",
        ] {
            assert!(responses.contains_key(status), "{path} documents {status}");
        }
    }
    let marked = "x-toolkit-visibility";
    assert!(!spec.to_string().contains(marked), "no route is exposed");
}

/// Every `$ref` in `value`.
fn references(value: &Value, found: &mut Vec<String>) {
    match value {
        Value::Object(fields) => {
            if let Some(Value::String(target)) = fields.get("$ref") {
                found.push(target.clone());
            }
            fields.values().for_each(|field| references(field, found));
        }
        Value::Array(items) => items.iter().for_each(|item| references(item, found)),
        _ => {}
    }
}

/// All gears of a host share one document. A second type with one of these names would
/// stop its start-up.
#[tokio::test]
async fn openapi_names_every_schema_with_the_prefix_of_the_gear() {
    let (_, _, spec) = serve(&records(), json!({ "enabled": true }), viewer()).await;

    let schemas = spec["components"]["schemas"].as_object().expect("schemas");
    let (ours, others): (Vec<_>, Vec<_>) = schemas
        .keys()
        .map(String::as_str)
        .partition(|name| name.starts_with("IdentityResolver"));
    assert_eq!(others, ["Problem"], "the type of the platform");
    let models = [
        "GetUsersRequest",
        "GetUsersResponse",
        "IsUserInTenantRequest",
        "IsUserInTenantResponse",
        "UserId",
        "UserInfo",
    ];
    assert_eq!(ours, models.map(|model| format!("IdentityResolver{model}")));
    let mut targets = Vec::new();
    references(&spec, &mut targets);
    for target in targets {
        let name = target.strip_prefix("#/components/schemas/").expect("ours");
        assert!(schemas.contains_key(name), "{target} is not there");
    }
}
