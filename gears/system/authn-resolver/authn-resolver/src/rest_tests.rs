//! Test the resolver's router directly (authn-resolver DESIGN §3.2, §3.3).
//! Check opt-in local serving, the 64 KiB limit, `Cache-Control: no-store`
//! and Problem statuses. The remote fixture covers internal authentication.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{
    AuthNResolverPluginBackend, AuthNResolverPluginSpecV1, AuthenticationOutcome,
    AuthenticationRequest, AuthenticationResult, CachePolicy, MAX_AUTHENTICATION_REQUEST_BYTES,
    MAX_PRESENTED_TOKEN_BYTES, RejectionReason, TokenSha256, WireSecurityContext,
};
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::api::{OpenApiInfo, OpenApiRegistryImpl};
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::contracts::{Gear as _, RestApiCapability as _};
use toolkit::gts::PluginV1;
use toolkit::{ConfigProvider, GearCtx};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use tower::ServiceExt as _;
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

use super::AuthNResolver;
use crate::config::DEFAULT_MAX_BODY_BYTES;

const AUTHENTICATE: &str = "/authn-resolver/v1/authenticate";
const EXCHANGE: &str = "/authn-resolver/v1/exchange-client-credentials";

/// Stands in for a presented credential; it must never come back in a response.
const PRESENTED: &str = "presented-token-5d1c";

struct GearConfig(Value);

impl ConfigProvider for GearConfig {
    fn get_gear_config(&self, _gear: &str) -> Option<&Value> {
        Some(&self.0)
    }
}

fn ctx(section: Value, hub: &Arc<ClientHub>) -> GearCtx {
    GearCtx::new(
        "authn-resolver",
        Uuid::new_v4(),
        Arc::new(GearConfig(section)),
        Arc::clone(hub),
        CancellationToken::new(),
    )
}

fn identity() -> WireSecurityContext {
    WireSecurityContext::new(
        Uuid::from_u128(1),
        Uuid::from_u128(2),
        vec!["read".to_owned()],
    )
}

/// A Hub whose only (selected) plugin is `plugin`.
fn hub_with(plugin: &Arc<MockAuthNResolver>) -> Arc<ClientHub> {
    let hub = Arc::new(ClientHub::new());
    let registry = Arc::new(MockTypesRegistry::new());
    registry.install(&hub);
    let (id, content) = PluginV1::<AuthNResolverPluginSpecV1>::build_registration(
        "cf.builtin.mock.plugin.v1",
        "cf",
        0,
    )
    .unwrap();
    registry.seed(id.as_ref(), content);
    hub.register_scoped::<dyn AuthNResolverPluginBackend>(
        ClientScope::gts_id(id.as_ref()),
        Arc::clone(plugin) as Arc<dyn AuthNResolverPluginBackend>,
    );
    hub
}

/// The resolver initialised with `config`, and the router its `register_rest` returns, with
/// the platform context the internal-token middleware would insert.
async fn serve(
    plugin: &Arc<MockAuthNResolver>,
    config: Value,
) -> (AuthNResolver, axum::Router, OpenApiRegistryImpl) {
    let hub = hub_with(plugin);
    let ctx = ctx(json!({ "config": config }), &hub);
    let gear = AuthNResolver::default();
    gear.init(&ctx).await.expect("init");
    let openapi = OpenApiRegistryImpl::new();
    let router = gear
        .register_rest(&ctx, axum::Router::new(), &openapi)
        .expect("register_rest")
        .layer(axum::Extension(PlatformSecurityContext::outbound_marker()));
    (gear, router, openapi)
}

async fn enabled(plugin: &Arc<MockAuthNResolver>) -> axum::Router {
    serve(
        plugin,
        json!({ "vendor": "cf", "rest": { "enabled": true } }),
    )
    .await
    .1
}

fn post(path: &str, content_type: &str, body: impl Into<Body>) -> Request<Body> {
    Request::post(path)
        .header(header::CONTENT_TYPE, content_type)
        .body(body.into())
        .unwrap()
}

fn json_post(path: &str, body: &Value) -> Request<Body> {
    post(path, "application/json", body.to_string())
}

/// Status, `Cache-Control` and the body as text.
async fn send(
    router: &axum::Router,
    request: Request<Body>,
) -> (StatusCode, Option<String>, String) {
    let response = router.clone().oneshot(request).await.expect("response");
    let status = response.status();
    let cache = response
        .headers()
        .get(header::CACHE_CONTROL)
        .map(|v| v.to_str().unwrap().to_owned());
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    (
        status,
        cache,
        std::str::from_utf8(&bytes)
            .expect("the response must be UTF-8")
            .to_owned(),
    )
}

#[tokio::test]
async fn both_sdk_registrations_redact_only_authn_json_errors() {
    use toolkit::api::RestRouteOptions;
    use toolkit::api::rest::extract::Json;

    for with_options in [false, true] {
        let openapi = OpenApiRegistryImpl::new();
        let service = Arc::new(MockAuthNResolver::new());
        let router = axum::Router::new().route(
            "/ordinary",
            axum::routing::post(|_: Json<AuthenticationRequest>| async { StatusCode::OK }),
        );
        let router = if with_options {
            authn_resolver_sdk::register_auth_n_resolver_api_rest_routes_with(
                router,
                &openapi,
                service,
                &RestRouteOptions::default(),
            )
            .unwrap()
        } else {
            authn_resolver_sdk::register_auth_n_resolver_api_rest_routes(router, &openapi, service)
        }
        .layer(axum::Extension(PlatformSecurityContext::outbound_marker()));

        // A string in a boolean field makes the parser quote the value.
        let auth = json!({ "bearer_token": "x", "fresh": PRESENTED });
        let exchange = json!({ "client_id": "svc", "client_secret": "x", "fresh": PRESENTED });
        for (path, request) in [(AUTHENTICATE, &auth), (EXCHANGE, &exchange)] {
            let (status, _, body) = send(&router, json_post(path, request)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert!(!body.contains(PRESENTED));
            let problem: Value = serde_json::from_str(&body).unwrap();
            let violation = &problem["context"]["field_violations"][0];
            assert_eq!(violation["reason"], "invalid_json_body");
            assert_eq!(
                violation["description"],
                "request body does not match the expected JSON schema"
            );
        }

        let (status, _, body) = send(&router, json_post("/ordinary", &auth)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(body.contains("fresh"));
    }
}

#[tokio::test]
async fn by_default_nothing_is_served_or_advertised() {
    let plugin = Arc::new(MockAuthNResolver::new());
    let (gear, router, _) = serve(&plugin, json!({ "vendor": "cf" })).await;

    let (status, _, _) = send(
        &router,
        json_post(AUTHENTICATE, &json!({ "bearer_token": PRESENTED })),
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!gear.advertised_in_directory());
    plugin.assert_authenticate_not_called();
}

#[tokio::test]
async fn an_enabled_surface_is_advertised() {
    let plugin = Arc::new(MockAuthNResolver::new());
    let (gear, _, _) = serve(
        &plugin,
        json!({ "vendor": "cf", "rest": { "enabled": true } }),
    )
    .await;

    assert!(gear.advertised_in_directory());
}

#[tokio::test]
async fn authenticate_answers_the_outcome_without_echoing_the_token() {
    let plugin = Arc::new(MockAuthNResolver::new());
    plugin.authenticate_returns(Ok(AuthenticationOutcome::Authenticated(
        AuthenticationResult::new(
            identity(),
            CachePolicy::MaxAge(std::time::Duration::from_secs(30)),
        )
        .with_access_token("exchanged-access-token"),
    )));
    let router = enabled(&plugin).await;

    let (status, cache, body) = send(
        &router,
        json_post(
            AUTHENTICATE,
            &json!({ "bearer_token": PRESENTED, "fresh": true }),
        ),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(cache.as_deref(), Some("no-store"));
    let body: Value = serde_json::from_str(&body).expect("json");
    assert_eq!(body["outcome"], "authenticated");
    assert_eq!(
        body["security_context"]["subject_id"],
        json!(Uuid::from_u128(1))
    );
    assert_eq!(body["cache"]["mode"], "max-age");
    assert!(
        body["access_token"].is_string(),
        "the effective access token is returned"
    );
    assert!(
        !body.to_string().contains(PRESENTED),
        "the presented bearer is not echoed"
    );
    assert!(plugin.authenticate_calls()[0].fresh);
}

/// A plugin that hands back the presented bearer as the access token: the field is omitted, so
/// the presented bearer is never echoed.
#[tokio::test]
async fn an_access_token_equal_to_the_presented_bearer_is_omitted() {
    let plugin = Arc::new(MockAuthNResolver::new());
    plugin.authenticate_returns(Ok(AuthenticationOutcome::Authenticated(
        AuthenticationResult::new(identity(), CachePolicy::NoStore).with_access_token(PRESENTED),
    )));
    let router = enabled(&plugin).await;

    let (status, _, body) = send(
        &router,
        json_post(AUTHENTICATE, &json!({ "bearer_token": PRESENTED })),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let body: Value = serde_json::from_str(&body).expect("json");
    assert!(body["outcome"] == "authenticated", "not authenticated");
    assert!(
        body.get("access_token").is_none(),
        "an access token field is present"
    );
    assert!(
        !body.to_string().contains(PRESENTED),
        "the presented bearer is echoed"
    );
}

#[tokio::test]
async fn a_rejected_token_is_a_200_rejected() {
    let plugin = Arc::new(MockAuthNResolver::new());
    plugin.authenticate_returns(Ok(MockAuthNResolver::rejected(RejectionReason::Expired)));
    let router = enabled(&plugin).await;

    let (status, cache, body) = send(
        &router,
        json_post(AUTHENTICATE, &json!({ "bearer_token": PRESENTED })),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(cache.as_deref(), Some("no-store"));
    assert!(
        serde_json::from_str::<Value>(&body).unwrap()
            == json!({ "outcome": "rejected", "reason": "expired" }),
        "authenticate did not answer rejected/expired"
    );
}

#[tokio::test]
async fn exchange_answers_issued_and_rejected() {
    let plugin = Arc::new(MockAuthNResolver::new());
    plugin.exchange_returns(Ok(MockAuthNResolver::issued(identity(), "issued-token")));
    let router = enabled(&plugin).await;
    let request = json!({ "client_id": "svc", "client_secret": "s3cr3t", "scopes": ["read"] });

    let (status, cache, body) = send(&router, json_post(EXCHANGE, &request)).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(cache.as_deref(), Some("no-store"));
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["outcome"], "issued");
    assert!(body["access_token"].is_string());
    assert!(
        !body.to_string().contains("s3cr3t"),
        "the secret is not echoed"
    );

    plugin.exchange_returns(Ok(MockAuthNResolver::credentials_rejected(
        RejectionReason::InvalidClient,
    )));
    let (status, _, body) = send(&router, json_post(EXCHANGE, &request)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        serde_json::from_str::<Value>(&body).unwrap()
            == json!({ "outcome": "rejected", "reason": "invalid_client" }),
        "exchange did not answer rejected/invalid_client"
    );
}

#[tokio::test]
async fn invalid_requests_are_refused_before_the_plugin() {
    let plugin = Arc::new(MockAuthNResolver::new());
    let router = enabled(&plugin).await;
    let cases = [
        (
            json_post(AUTHENTICATE, &json!({ "bearer_token": "" })),
            StatusCode::BAD_REQUEST,
        ),
        (
            json_post(EXCHANGE, &json!({ "client_id": "", "client_secret": "x" })),
            StatusCode::BAD_REQUEST,
        ),
        (
            json_post(
                EXCHANGE,
                &json!({ "client_id": "svc", "client_secret": "" }),
            ),
            StatusCode::BAD_REQUEST,
        ),
        (
            post(AUTHENTICATE, "application/json", "{"),
            StatusCode::BAD_REQUEST,
        ),
        (
            post(
                AUTHENTICATE,
                "text/plain",
                json!({ "bearer_token": PRESENTED }).to_string(),
            ),
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
        ),
        (
            json_post(AUTHENTICATE, &json!({ "bearer_token": 5 })),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            json_post(
                EXCHANGE,
                &json!({ "client_id": "svc", "client_secret": "x", "scopes": [] }),
            ),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ];
    for (request, expected) in cases {
        let path = request.uri().path().to_owned();
        let (status, cache, body) = send(&router, request).await;
        assert!(
            status == expected,
            "{path}: expected {expected}, got {status}"
        );
        assert_eq!(cache.as_deref(), Some("no-store"), "{expected}");
        assert!(!body.contains(PRESENTED), "{expected} echoes the token");
    }
    plugin.assert_authenticate_not_called();
    plugin.assert_exchange_not_called();
}

/// SHA-256 of `abc` in unpadded base64url.
const ABC_SHA256: &str = "ungWv48Bz-pBQUDeXa4iI7ADYaOWF3qctBD_YfIAFa0";

#[tokio::test]
async fn a_malformed_token_digest_is_a_neutral_422() {
    let plugin = Arc::new(MockAuthNResolver::new());
    let router = enabled(&plugin).await;
    let malformed = [
        format!("{}b", &ABC_SHA256[..42]),
        format!("{ABC_SHA256}="),
        ABC_SHA256[..42].to_owned(),
        ABC_SHA256.replace('-', "+"),
    ];
    for digest in malformed {
        let body =
            json!({ "client_id": "svc", "client_secret": "x", "replace_if_token_sha256": digest });
        let (status, cache, body) = send(&router, json_post(EXCHANGE, &body)).await;
        assert!(
            status == StatusCode::UNPROCESSABLE_ENTITY,
            "a malformed digest got {status}"
        );
        assert_eq!(cache.as_deref(), Some("no-store"));
        assert!(
            !body.contains(&ABC_SHA256[..20]),
            "the 422 echoes the digest"
        );
    }
    plugin.assert_exchange_not_called();

    plugin.exchange_returns(Ok(MockAuthNResolver::issued(identity(), "B")));
    let body =
        json!({ "client_id": "svc", "client_secret": "x", "replace_if_token_sha256": ABC_SHA256 });
    let (status, _, _) = send(&router, json_post(EXCHANGE, &body)).await;
    assert!(status == StatusCode::OK, "a canonical digest got {status}");
    assert!(
        plugin.exchange_calls()[0].replace_if_token_sha256 == Some(TokenSha256::of("abc")),
        "the plugin did not get the digest sent"
    );
}

/// A JSON body of exactly `size` bytes for `path`, padded inside a string field.
fn body_of_size(path: &str, size: usize) -> String {
    let (prefix, suffix) = if path == AUTHENTICATE {
        (r#"{"bearer_token":""#, r#""}"#)
    } else {
        (r#"{"client_id":"svc","client_secret":""#, r#""}"#)
    };
    let pad = size - prefix.len() - suffix.len();
    format!("{prefix}{}{suffix}", "a".repeat(pad))
}

#[tokio::test]
async fn the_body_limit_is_64_kib_on_both_routes() {
    let plugin = Arc::new(MockAuthNResolver::new());
    plugin.authenticate_returns(Ok(MockAuthNResolver::rejected(RejectionReason::Invalid)));
    plugin.exchange_returns(Ok(MockAuthNResolver::credentials_rejected(
        RejectionReason::InvalidClient,
    )));
    let router = enabled(&plugin).await;

    for path in [AUTHENTICATE, EXCHANGE] {
        let (status, _, _) = send(
            &router,
            post(
                path,
                "application/json",
                body_of_size(path, DEFAULT_MAX_BODY_BYTES),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{path} at the limit");

        let (status, cache, _) = send(
            &router,
            post(
                path,
                "application/json",
                body_of_size(path, DEFAULT_MAX_BODY_BYTES + 1),
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::PAYLOAD_TOO_LARGE,
            "{path} above the limit"
        );
        assert_eq!(cache.as_deref(), Some("no-store"), "{path}");
    }
}

/// At the smallest body limit REST may run with, the worst accepted bearer
/// (cap length, every byte escaped) still reaches the plugin; one byte of body
/// more is `413` before dispatch.
#[tokio::test]
async fn the_smallest_supported_body_limit_admits_every_accepted_bearer() {
    let plugin = Arc::new(MockAuthNResolver::new());
    plugin.authenticate_returns(Ok(MockAuthNResolver::authenticated(identity())));
    let (_, router, _) = serve(
        &plugin,
        json!({
            "vendor": "cf",
            "rest": { "enabled": true, "max_body_bytes": MAX_AUTHENTICATION_REQUEST_BYTES }
        }),
    )
    .await;
    let worst = serde_json::to_string(&AuthenticationRequest::new(
        "\"".repeat(MAX_PRESENTED_TOKEN_BYTES),
    ))
    .unwrap();
    assert_eq!(
        worst.len(),
        MAX_AUTHENTICATION_REQUEST_BYTES,
        "exactly the limit"
    );

    let (status, _, _) = send(&router, post(AUTHENTICATE, "application/json", worst)).await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(plugin.authenticate_call_count(), 1, "the plugin was called");

    let (status, _, _) = send(
        &router,
        post(
            AUTHENTICATE,
            "application/json",
            body_of_size(AUTHENTICATE, MAX_AUTHENTICATION_REQUEST_BYTES + 1),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(plugin.authenticate_call_count(), 1, "not dispatched");
}

#[toolkit_canonical_errors::resource_error(toolkit_gts::gts_id!("cf.test.authn.rest_backend.v1~"))]
struct Backend;

#[tokio::test]
async fn backend_failures_map_to_their_statuses_without_their_text() {
    const SENTINEL: &str = "backend-sentinel-77";
    let cases = [
        (
            Backend::unimplemented(SENTINEL).create(),
            StatusCode::NOT_IMPLEMENTED,
        ),
        (
            CanonicalError::service_unavailable()
                .with_detail(SENTINEL)
                .create(),
            StatusCode::SERVICE_UNAVAILABLE,
        ),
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
    ];
    for (error, expected) in cases {
        let plugin = Arc::new(MockAuthNResolver::new());
        plugin.exchange_returns(Err(error));
        let router = enabled(&plugin).await;

        let (status, cache, body) = send(
            &router,
            json_post(
                EXCHANGE,
                &json!({ "client_id": "svc", "client_secret": "x" }),
            ),
        )
        .await;

        assert_eq!(status, expected);
        assert_eq!(cache.as_deref(), Some("no-store"), "{expected}");
        assert!(!body.contains(SENTINEL), "{expected} leaks backend text");
    }
}

#[tokio::test]
async fn openapi_documents_the_extra_problem_statuses() {
    let plugin = Arc::new(MockAuthNResolver::new());
    let (_, _, openapi) = serve(
        &plugin,
        json!({ "vendor": "cf", "rest": { "enabled": true } }),
    )
    .await;

    let spec =
        serde_json::to_value(openapi.build_openapi(&OpenApiInfo::default()).unwrap()).unwrap();

    for path in [AUTHENTICATE, EXCHANGE] {
        let responses = &spec["paths"][path]["post"]["responses"];
        for status in ["413", "415", "422", "501", "503"] {
            assert!(responses.get(status).is_some(), "{path} documents {status}");
        }
    }
}

#[tokio::test]
async fn a_rest_wiring_of_its_own_contract_is_refused_at_boot() {
    let plugin = Arc::new(MockAuthNResolver::new());
    let hub = hub_with(&plugin);
    let section = json!({
        "config": { "vendor": "cf" },
        "clients": { "provides": { "auth_n_resolver_api": {
            "transport": "rest", "endpoint": "http://authn-resolver:8080"
        } } },
    });

    let err = AuthNResolver::default()
        .init(&ctx(section, &hub))
        .await
        .expect_err("refused");

    assert!(
        err.to_string()
            .contains("gears.authn-resolver.clients.provides.auth_n_resolver_api"),
        "{err}"
    );
}
