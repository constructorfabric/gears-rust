//! The router of the resolver: served only on request, not cacheable, bounded
//! bodies and documented problems. The check of the token is the one of the host
//! and has its tests in `tests/remote_role.rs`.

use axum::body::Body;
use axum::http::Request;
use identity_resolver_sdk::testing::{MockIdentityDirectory, MockIdentityResolver};
use identity_resolver_sdk::{GetDirectGroupIdsResponse, GetUsersResponse, UserGroupId, UserId};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::api::{OpenApiInfo, OpenApiRegistryImpl};
use toolkit::config::ConfigProvider;
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use tower::ServiceExt as _;
use uuid::Uuid;

use super::*;
use crate::domain::test_support::{
    GROUP, HIDDEN, HIDDEN_GROUP, MISSING, NAME, NO_GROUP, STRANGER, TENANT, USER, add_directory,
    direct, group_state, groups, hub_with, in_tenant, named_user, one_group, records, users,
    viewer,
};

const DIRECT_GROUPS: &str = "/identity-resolver/v1/direct-groups/lookup";
const GROUP_STATE: &str = "/identity-resolver/v1/group-state/lookup";
const USERS: &str = "/identity-resolver/v1/directory/users/lookup";
const GROUPS: &str = "/identity-resolver/v1/directory/groups/lookup";
const IN_TENANT: &str = "/identity-resolver/v1/directory/user-in-tenant/lookup";

struct Config(Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, _gear: &str) -> Option<&Value> {
        Some(&self.0)
    }
}

/// The gear with the settings `rest`, and what it mounts. The contexts stand in for
/// those that the checks of the host add.
async fn serve(
    plugin: &Arc<MockIdentityResolver>,
    rest: Value,
) -> (IdentityResolver, axum::Router, Value) {
    serve_both(plugin, &records(), rest, viewer()).await
}

async fn serve_both(
    plugin: &Arc<MockIdentityResolver>,
    directory: &Arc<MockIdentityDirectory>,
    rest: Value,
    viewer: SecurityContext,
) -> (IdentityResolver, axum::Router, Value) {
    let platform = hub_with(plugin.clone());
    add_directory(
        &platform,
        "cf.test.directory.plugin.v1",
        "acme",
        directory.clone(),
    );
    let (hub, _registry) = platform;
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
        .layer(axum::Extension(PlatformSecurityContext::outbound_marker()))
        .layer(axum::Extension(viewer));
    let spec = openapi.build_openapi(&OpenApiInfo::default()).unwrap();
    (gear, router, serde_json::to_value(spec).unwrap())
}

async fn enabled(plugin: &Arc<MockIdentityResolver>) -> axum::Router {
    serve(plugin, json!({ "enabled": true })).await.1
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

#[tokio::test]
async fn by_default_nothing_is_served_or_listed() {
    let plugin = one_group();
    let (gear, router, spec) = serve(&plugin, json!({})).await;

    let facts = [
        json_post(DIRECT_GROUPS, &direct()),
        json_post(GROUP_STATE, &group_state()),
    ];
    for request in facts.into_iter().chain(lookups()) {
        let (status, _, _) = send(&router, request).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    assert!(!gear.advertised_in_directory());
    assert_eq!(spec["paths"].as_object().map_or(0, serde_json::Map::len), 0);
    assert_eq!(plugin.call_count(), 0);
}

#[tokio::test]
async fn an_enabled_resolver_serves_both_operations_and_is_listed() {
    let plugin = one_group();
    let (gear, router, _) = serve(&plugin, json!({ "enabled": true })).await;

    for (request, answer) in [
        (
            json_post(DIRECT_GROUPS, &direct()),
            json!({ "group_ids": [GROUP] }),
        ),
        (
            json_post(GROUP_STATE, &group_state()),
            json!({ "state": "active", "role_assignable": true }),
        ),
    ] {
        let (status, cache, body) = send(&router, request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), answer);
    }
    assert!(gear.advertised_in_directory());
}

/// A refused request must not send the id of the user back: it would get into
/// the logs of whoever asked.
#[tokio::test]
async fn a_bad_request_is_a_problem_that_does_not_quote_it() {
    let plugin = one_group();
    let router = enabled(&plugin).await;
    let quoted = "alice@example.com";
    let json = Some("application/json");
    for (request, expected) in [
        (post(DIRECT_GROUPS, json, "{"), StatusCode::BAD_REQUEST),
        (
            json_post(
                DIRECT_GROUPS,
                &json!({ "user": { "tenant_id": TENANT, "user_id": Uuid::nil() } }),
            ),
            StatusCode::BAD_REQUEST,
        ),
        (
            json_post(
                DIRECT_GROUPS,
                &json!({ "user": { "tenant_id": TENANT, "user_id": quoted } }),
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        // A question that this version does not know.
        (
            json_post(
                GROUP_STATE,
                &json!({ "tenant_id": TENANT, "group_id": GROUP, "later": quoted }),
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        // The parser quotes a value of the wrong type.
        (
            json_post(DIRECT_GROUPS, &json!({ "user": quoted })),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json_post(GROUP_STATE, &json!({ "tenant_id": TENANT })),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            post(DIRECT_GROUPS, None, "{}"),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
    ] {
        let (status, cache, body) = send(&router, request).await;
        assert_eq!(status, expected, "{body}");
        assert_eq!(cache.as_deref(), Some("no-store"), "{expected}");
        assert!(!body.contains("alice"), "{body}");
        let problem: Value = serde_json::from_str(&body).expect("a problem");
        assert_eq!(problem["status"], expected.as_u16());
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
    let plugin = one_group();
    let limit = 1024;
    let rest = json!({ "enabled": true, "max_body_bytes": limit });
    let (_, router, _) = serve(&plugin, rest).await;
    let json = Some("application/json");

    for path in [DIRECT_GROUPS, GROUP_STATE] {
        let body = |len| match path {
            DIRECT_GROUPS => padded(&direct(), len),
            _ => padded(&group_state(), len),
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

#[tokio::test]
async fn a_failure_of_the_plugin_is_a_problem_without_its_text() {
    const SENTINEL: &str = "plugin-sentinel-29aa";
    let plugin = one_group();
    let router = enabled(&plugin).await;
    let unavailable = CanonicalError::service_unavailable().with_detail(SENTINEL);
    for (error, expected) in [
        (unavailable.create(), StatusCode::SERVICE_UNAVAILABLE),
        (
            CanonicalError::internal(SENTINEL).create(),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            CanonicalError::unauthenticated()
                .with_reason(SENTINEL)
                .create(),
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
    ] {
        plugin.fail_with(error);
        for request in [
            json_post(DIRECT_GROUPS, &direct()),
            json_post(GROUP_STATE, &group_state()),
        ] {
            let (status, cache, body) = send(&router, request).await;
            assert_eq!(status, expected, "{body}");
            assert_eq!(cache.as_deref(), Some("no-store"), "{expected}");
            assert!(!body.contains(SENTINEL), "{body}");
        }
    }
}

#[tokio::test]
async fn an_answer_that_breaks_the_contract_is_a_500() {
    let plugin = one_group();
    plugin.direct_groups_returns(Ok(GetDirectGroupIdsResponse::new(vec![GROUP, GROUP])));
    let router = enabled(&plugin).await;

    let (status, _, body) = send(&router, json_post(DIRECT_GROUPS, &direct())).await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(!body.contains(&GROUP.0.to_string()), "{body}");
    assert!(!body.contains(&USER.0.to_string()), "{body}");
}

#[tokio::test]
async fn openapi_has_both_routes_with_their_problems() {
    let (_, _, spec) = serve(&one_group(), json!({ "enabled": true })).await;

    let paths = spec["paths"].as_object().expect("paths");
    assert_eq!(paths.len(), 2);
    for path in [DIRECT_GROUPS, GROUP_STATE] {
        let operation = &paths[path]["post"];
        assert!(operation["requestBody"].is_object(), "{path}");
        let responses = operation["responses"].as_object().expect("responses");
        for status in ["200", "400", "401", "413", "415", "422", "500", "503"] {
            assert!(responses.contains_key(status), "{path} documents {status}");
        }
    }
}

// The identity directory.

async fn with_directory(directory: &Arc<MockIdentityDirectory>) -> axum::Router {
    with_directory_for(directory, viewer()).await
}

async fn with_directory_for(
    directory: &Arc<MockIdentityDirectory>,
    viewer: SecurityContext,
) -> axum::Router {
    let rest = json!({ "enabled": true, "directory_enabled": true });
    serve_both(&one_group(), directory, rest, viewer).await.1
}

/// One request for each operation of the directory.
fn lookups() -> [Request<Body>; 3] {
    [
        json_post(USERS, &users(&[USER])),
        json_post(GROUPS, &groups(&[GROUP])),
        json_post(IN_TENANT, &in_tenant(USER)),
    ]
}

/// The paths of `spec`, in order.
fn paths(spec: &Value) -> Vec<&str> {
    let paths = spec["paths"].as_object().expect("paths");
    let mut paths: Vec<_> = paths.keys().map(String::as_str).collect();
    paths.sort_unstable();
    paths
}

#[tokio::test]
async fn each_contract_is_served_on_its_own() {
    let (plugin, directory) = (one_group(), records());
    let facts = || {
        [
            json_post(DIRECT_GROUPS, &direct()),
            json_post(GROUP_STATE, &group_state()),
        ]
    };

    let rest = json!({ "enabled": true });
    let (gear, router, spec) = serve_both(&plugin, &directory, rest, viewer()).await;
    assert!(gear.advertised_in_directory());
    assert_eq!(paths(&spec), [DIRECT_GROUPS, GROUP_STATE]);
    for request in lookups() {
        let (status, _, _) = send(&router, request).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    for request in facts() {
        assert_eq!(send(&router, request).await.0, StatusCode::OK);
    }
    assert_eq!((plugin.call_count(), directory.call_count()), (2, 0));

    let rest = json!({ "directory_enabled": true });
    let (gear, router, spec) = serve_both(&plugin, &directory, rest, viewer()).await;
    assert!(gear.advertised_in_directory());
    assert_eq!(paths(&spec), [GROUPS, IN_TENANT, USERS]);
    for request in facts() {
        let (status, _, _) = send(&router, request).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    for request in lookups() {
        assert_eq!(send(&router, request).await.0, StatusCode::OK);
    }
    assert_eq!((plugin.call_count(), directory.call_count()), (2, 3));
}

#[tokio::test]
async fn the_directory_gives_the_records_of_the_viewer() {
    let directory = records();
    let router = with_directory(&directory).await;
    let answers = [
        json!({ "users": [named_user()] }),
        json!({ "groups": [{ "id": GROUP, "tenant_id": TENANT, "name": format!("{NAME}-group") }] }),
        json!({ "in_tenant": true }),
    ];
    for (request, answer) in lookups().into_iter().zip(answers) {
        let (status, cache, body) = send(&router, request).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), answer);
    }
    let (status, _, _) = send(&router, json_post(DIRECT_GROUPS, &direct())).await;
    assert_eq!(status, StatusCode::OK, "the first contract is there too");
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
async fn a_missing_and_a_hidden_record_are_the_same_byte_for_byte() {
    let router = with_directory(&records()).await;
    let user = |id: UserId| json_post(USERS, &users(&[id]));
    let group = |id: UserGroupId| json_post(GROUPS, &groups(&[id]));

    let missing = everything(&router, user(MISSING)).await;
    assert_eq!(missing.1, br#"{"users":[]}"#);
    assert_eq!(missing, everything(&router, user(HIDDEN)).await);
    let missing = everything(&router, group(NO_GROUP)).await;
    assert_eq!(missing.1, br#"{"groups":[]}"#);
    assert_eq!(missing, everything(&router, group(HIDDEN_GROUP)).await);
}

/// A viewer without the permission learns nothing from the refusal either.
#[tokio::test]
async fn a_refusal_is_the_same_byte_for_byte_for_every_record() {
    let router = with_directory_for(&records(), STRANGER.context()).await;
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

#[tokio::test]
async fn a_bad_lookup_is_a_problem_that_does_not_quote_it() {
    let directory = records();
    let router = with_directory(&directory).await;
    let quoted = "alice@example.com";
    let json = Some("application/json");
    let too_many: Vec<_> = (1..102).map(Uuid::from_u128).collect();
    let user = json!({ "tenant_id": TENANT, "user_id": USER, "later": quoted });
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
            json_post(USERS, &json!({ "tenant_id": TENANT, "user_ids": [quoted] })),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json_post(USERS, &json!({ "tenant_id": TENANT, "user_ids": quoted })),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json_post(
                GROUPS,
                &json!({ "tenant_id": TENANT, "group_ids": [GROUP], "later": quoted }),
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json_post(IN_TENANT, &json!({ "user": user })),
            StatusCode::UNPROCESSABLE_ENTITY,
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
    assert_eq!(directory.call_count(), 0);
}

/// 100 different ids fit into the smallest limit, and repeated ones only up to it.
#[tokio::test]
async fn a_full_lookup_fits_and_the_limit_bounds_the_repeats() {
    let directory = records();
    let limit = 5 * 1024;
    let rest = json!({ "enabled": true, "directory_enabled": true, "max_body_bytes": limit });
    let (_, router, _) = serve_both(&one_group(), &directory, rest, viewer()).await;
    let all: Vec<_> = (0..100)
        .map(|n| UserId(Uuid::from_u128(u128::MAX - n)))
        .collect();

    let (status, _, body) = send(&router, json_post(USERS, &users(&all))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, _) = send(&router, json_post(USERS, &users(&[USER; 200]))).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(directory.call_count(), 1);
}

#[tokio::test]
async fn a_wrong_record_and_a_failure_are_problems_without_names() {
    let directory = records();
    let router = with_directory(&directory).await;
    directory.users_returns(Ok(GetUsersResponse::new(vec![named_user(), named_user()])));
    let (status, _, body) = send(&router, json_post(USERS, &users(&[USER]))).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert!(!body.contains(NAME) && !body.contains(&USER.0.to_string()));

    let unavailable = CanonicalError::service_unavailable().with_detail(NAME);
    directory.fail_with(unavailable.create());
    for request in lookups() {
        let (status, cache, body) = send(&router, request).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert!(!body.contains(NAME), "{body}");
    }
}

#[tokio::test]
async fn openapi_has_the_routes_of_the_directory_and_exposes_none() {
    let rest = json!({ "enabled": true, "directory_enabled": true });
    let (_, _, spec) = serve(&one_group(), rest).await;

    let paths = spec["paths"].as_object().expect("paths");
    assert_eq!(paths.len(), 5);
    for path in [USERS, GROUPS, IN_TENANT] {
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
    let rest = json!({ "enabled": true, "directory_enabled": true });
    let (_, _, spec) = serve(&one_group(), rest).await;

    let schemas = spec["components"]["schemas"].as_object().expect("schemas");
    let (ours, others): (Vec<_>, Vec<_>) = schemas
        .keys()
        .map(String::as_str)
        .partition(|name| name.starts_with("IdentityResolver"));
    assert_eq!(others, ["Problem"], "the type of the platform");
    let models = [
        "GetDirectGroupIdsRequest",
        "GetDirectGroupIdsResponse",
        "GetGroupStateRequest",
        "GetGroupStateResponse",
        "GetGroupsRequest",
        "GetGroupsResponse",
        "GetUsersRequest",
        "GetUsersResponse",
        "GroupInfo",
        "IsUserInTenantRequest",
        "IsUserInTenantResponse",
        "UserGroupId",
        "UserGroupState",
        "UserId",
        "UserInfo",
        "UserRef",
    ];
    assert_eq!(ours, models.map(|model| format!("IdentityResolver{model}")));
    let mut targets = Vec::new();
    references(&spec, &mut targets);
    for target in targets {
        let name = target.strip_prefix("#/components/schemas/").expect("ours");
        assert!(schemas.contains_key(name), "{target} is not there");
    }
}
