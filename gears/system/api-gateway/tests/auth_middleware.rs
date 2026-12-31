#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Integration tests for auth middleware
//!
//! These tests verify that:
//! 1. Auth middleware is properly attached to the router
//! 2. `SecurityContext` is always inserted by middleware
//! 3. Public routes work without authentication
//! 4. Protected routes enforce authentication when enabled

use anyhow::Result;
use async_trait::async_trait;
use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{AuthNResolverApi, RejectionReason, WireSecurityContext};
use axum::{
    Extension, Json, Router,
    body::Body,
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use secrecy::ExposeSecret as _;
use serde_json::json;
use std::sync::Arc;
use toolkit::{
    ClientHub, Gear,
    api::{
        CredentialHeader, OperationBuilder,
        operation_builder::{CORE_GLOBAL_BASE_LICENSE_FEATURE, LicenseFeature},
    },
    config::ConfigProvider,
    context::GearCtx,
    contracts::{ApiGatewayCapability, OpenApiRegistry, RestApiCapability},
};
use toolkit_canonical_errors::CanonicalError;
use toolkit_canonical_errors::Problem;
use toolkit_gts::gts_uri;
use toolkit_security::{PlatformSecurityContext, SecurityContext};
use tower::ServiceExt;
use uuid::Uuid;

const UNAUTHENTICATED_TYPE: &str =
    gts_uri!("cf.core.errors.err.v1~cf.core.err.unauthenticated.v1~");
const SERVICE_UNAVAILABLE_TYPE: &str =
    gts_uri!("cf.core.errors.err.v1~cf.core.err.service_unavailable.v1~");
const INTERNAL_TYPE: &str = gts_uri!("cf.core.errors.err.v1~cf.core.err.internal.v1~");
const PERMISSION_DENIED_TYPE: &str =
    gts_uri!("cf.core.errors.err.v1~cf.core.err.permission_denied.v1~");
const PROBLEM_JSON: &str = "application/problem+json";

async fn problem_from(response: Response) -> Problem {
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    serde_json::from_slice(&body).expect("parse Problem JSON")
}

fn content_type(response: &Response) -> &str {
    response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

/// All `WWW-Authenticate` header values, in order. Empty if none.
///
/// Returning every value (rather than the first) lets assertions also catch a
/// stacked/duplicate challenge, which RFC 7235 permits but the `Bearer` scheme
/// makes ambiguous to parse.
fn www_authenticate_all(response: &Response) -> Vec<&str> {
    response
        .headers()
        .get_all(header::WWW_AUTHENTICATE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect()
}

/// Test configuration provider
struct TestConfigProvider {
    config: serde_json::Value,
}

impl ConfigProvider for TestConfigProvider {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.config.get(gear)
    }
}

/// Create test context for `api_gateway` gear
fn create_api_gateway_ctx(config: serde_json::Value) -> GearCtx {
    let hub = Arc::new(ClientHub::new());

    GearCtx::new(
        "api-gateway",
        Uuid::new_v4(),
        Arc::new(TestConfigProvider { config }),
        hub,
        tokio_util::sync::CancellationToken::new(),
    )
}

/// Create test context for other test gears
fn create_test_gear_ctx() -> GearCtx {
    GearCtx::new(
        "test_gear",
        Uuid::new_v4(),
        Arc::new(TestConfigProvider { config: json!({}) }),
        Arc::new(ClientHub::new()),
        tokio_util::sync::CancellationToken::new(),
    )
}

/// Test response type
#[derive(Clone)]
#[toolkit_macros::api_dto(response)]
struct TestResponse {
    message: String,
    user_id: String,
}

/// Handler that requires `SecurityContext` (via Extension extractor)
async fn protected_handler(Extension(ctx): Extension<SecurityContext>) -> Json<TestResponse> {
    Json(TestResponse {
        message: "Protected resource accessed".to_owned(),
        user_id: ctx.subject_id().to_string(),
    })
}

/// Handler that reports the bearer the request's `SecurityContext` carries.
async fn bearer_handler(Extension(ctx): Extension<SecurityContext>) -> Json<TestResponse> {
    Json(TestResponse {
        message: ctx
            .bearer_token()
            .map(|bearer| bearer.expose_secret().to_owned())
            .unwrap_or_default(),
        user_id: ctx.subject_id().to_string(),
    })
}

/// Handler that doesn't require auth
async fn public_handler() -> Json<TestResponse> {
    Json(TestResponse {
        message: "Public resource accessed".to_owned(),
        user_id: "anonymous".to_owned(),
    })
}

/// Test gear with protected and public routes
pub struct TestAuthGear;

#[async_trait]
impl Gear for TestAuthGear {
    async fn init(&self, _ctx: &GearCtx) -> Result<()> {
        Ok(())
    }
}

struct License;

impl AsRef<str> for License {
    fn as_ref(&self) -> &'static str {
        CORE_GLOBAL_BASE_LICENSE_FEATURE
    }
}

impl LicenseFeature for License {}

impl RestApiCapability for TestAuthGear {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> Result<Router> {
        // Protected route with explicit auth requirement
        let router = OperationBuilder::get("/tests/v1/api/protected")
            .operation_id("test.protected")
            .authenticated()
            .require_license_features::<License>([])
            .summary("Protected endpoint")
            .handler(protected_handler)
            .json_response_with_schema::<TestResponse>(openapi, http::StatusCode::OK, "Success")
            .error_401(openapi)
            .error_403(openapi)
            .register(router, openapi);

        // Protected route with path parameter (to test pattern matching)
        let router = OperationBuilder::get("/tests/v1/api/users/{id}")
            .operation_id("test.get_user")
            .authenticated()
            .require_license_features::<License>([])
            .summary("Get user by ID")
            .path_param("id", "User ID")
            .handler(protected_handler)
            .json_response_with_schema::<TestResponse>(openapi, http::StatusCode::OK, "Success")
            .error_401(openapi)
            .error_403(openapi)
            .register(router, openapi);

        // Public route with explicit public marking
        let router = OperationBuilder::get("/tests/v1/api/public")
            .operation_id("test.public")
            .anonymous()
            .summary("Public endpoint")
            .handler(public_handler)
            .json_response_with_schema::<TestResponse>(openapi, http::StatusCode::OK, "Success")
            .register(router, openapi);

        Ok(router)
    }
}

/// An enabled reverse proxy whose kube `internal_auth` has no `present` block
/// could never authenticate its `DirectoryService` polls. It must fail `init`,
/// before the gateway reports ready, rather than start with the proxy off.
#[tokio::test]
async fn init_rejects_enabled_proxy_without_outbound_credential() {
    let config = json!({
        "api-gateway": {
            "config": {
                "bind_addr": "0.0.0.0:8080",
                "auth_disabled": true,
                "gateway_proxy": {
                    "enabled": true,
                    "directory_endpoint": "http://127.0.0.1:50051"
                },
                "internal_auth": {
                    "provider": "kube",
                    "verify": { "audiences": ["toolkit-internal"] }
                }
            }
        }
    });

    let err = api_gateway::ApiGateway::default()
        .init(&create_api_gateway_ctx(config))
        .await
        .expect_err("init must refuse a proxy with no outbound credential");
    assert!(
        err.to_string().contains("present.token_path"),
        "the error must point at the missing block: {err:#}"
    );
}

/// An empty `present.token_path` can never be read, so the proxy's credential
/// could never be built and its connect loop would retry until shutdown. It
/// must fail `init` like a missing `present` block.
#[tokio::test]
async fn init_rejects_enabled_proxy_with_empty_token_path() {
    let config = json!({
        "api-gateway": {
            "config": {
                "bind_addr": "0.0.0.0:8080",
                "auth_disabled": true,
                "gateway_proxy": {
                    "enabled": true,
                    "directory_endpoint": "http://127.0.0.1:50051"
                },
                "internal_auth": {
                    "provider": "kube",
                    "verify": { "audiences": ["toolkit-internal"] },
                    "present": { "token_path": "" }
                }
            }
        }
    });

    let err = api_gateway::ApiGateway::default()
        .init(&create_api_gateway_ctx(config))
        .await
        .expect_err("init must refuse a proxy whose token path is empty");
    assert!(
        format!("{err:#}").contains("present.token_path"),
        "the error must name the empty field: {err:#}"
    );
}

/// An enabled reverse proxy whose projected token file cannot be read fails
/// `init`, naming the file, like an `OoP` gear does, rather than starting with
/// the proxy retrying in the background.
#[tokio::test]
async fn init_rejects_enabled_proxy_with_unreadable_token() {
    let token_path = std::env::temp_dir()
        .join(format!("gw-init-missing-{}", std::process::id()))
        .join("token");
    let config = json!({
        "api-gateway": {
            "config": {
                "bind_addr": "0.0.0.0:8080",
                "auth_disabled": true,
                "gateway_proxy": {
                    "enabled": true,
                    "directory_endpoint": "http://127.0.0.1:50051"
                },
                "internal_auth": {
                    "provider": "kube",
                    "verify": { "audiences": ["toolkit-internal"] },
                    "present": { "token_path": token_path }
                }
            }
        }
    });

    let err = api_gateway::ApiGateway::default()
        .init(&create_api_gateway_ctx(config))
        .await
        .expect_err("init must refuse a proxy whose token file cannot be read");
    let message = err.to_string();
    assert!(
        message.contains("gateway_proxy") && message.contains(&token_path.display().to_string()),
        "the error must name the unreadable token file: {message}"
    );
}

#[tokio::test]
async fn missing_authn_binding_fails_post_init() {
    let ctx = create_api_gateway_ctx(json!({
        "api-gateway": {"config": {"bind_addr": "127.0.0.1:0", "auth_disabled": false}}
    }));
    let gateway = api_gateway::ApiGateway::default();
    gateway.init(&ctx).await.expect("proxy wiring follows init");
    let err = gateway.post_init(&ctx).await.expect_err("missing binding");
    assert!(err.to_string().contains("AuthNResolverApi"), "{err}");
}

#[tokio::test]
async fn test_auth_disabled_mode() {
    // Create api-gateway with auth disabled
    let config = json!({
        "api-gateway": {
            "config": {
                "bind_addr": "0.0.0.0:8080",
                "enable_docs": true,
                "cors_enabled": false,
                "auth_disabled": true,
            }
        }
    });

    let api_ctx = create_api_gateway_ctx(config);
    let test_ctx = create_test_gear_ctx();

    let api_gateway = api_gateway::ApiGateway::default();
    api_gateway.init(&api_ctx).await.expect("Failed to init");
    api_gateway.post_init(&api_ctx).await.unwrap();

    // Register test gear
    let router = Router::new();
    let test_gear = TestAuthGear;
    let router = test_gear
        .register_rest(&test_ctx, router, &api_gateway)
        .expect("Failed to register routes");

    // Finalize router (applies middleware)
    let router = api_gateway
        .rest_finalize(
            &api_ctx,
            router,
            Arc::new(toolkit::RestHealthcheckRegistry::new()),
        )
        .expect("Failed to finalize");

    // Test protected route WITHOUT token (should work because auth is disabled)
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/tests/v1/api/protected")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "Protected route should work when auth is disabled"
    );

    // Test public route
    let response = router
        .oneshot(
            Request::builder()
                .uri("/tests/v1/api/public")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "Public route should work"
    );
}

#[tokio::test]
async fn test_public_routes_accessible() {
    // Create api-gateway with auth enabled but test public routes
    let config = json!({
        "api-gateway": {
            "config": {
                "bind_addr": "0.0.0.0:8080",
                "enable_docs": true,
                "cors_enabled": false,
                "auth_disabled": true, // Using disabled for simplicity in test
            }
        }
    });

    let api_ctx = create_api_gateway_ctx(config);
    let test_ctx = create_test_gear_ctx();

    let api_gateway = api_gateway::ApiGateway::default();
    api_gateway.init(&api_ctx).await.expect("Failed to init");

    // First call rest_prepare to add built-in routes
    let router = Router::new();
    let router = api_gateway
        .rest_prepare(
            &api_ctx,
            router,
            Arc::new(toolkit::RestHealthcheckRegistry::new()),
        )
        .expect("Failed to prepare");

    // Then register test gear routes
    let test_gear = TestAuthGear;
    let router = test_gear
        .register_rest(&test_ctx, router, &api_gateway)
        .expect("Failed to register routes");

    // Finally finalize
    let router = api_gateway
        .rest_finalize(
            &api_ctx,
            router,
            Arc::new(toolkit::RestHealthcheckRegistry::new()),
        )
        .expect("Failed to finalize");

    // Test OpenAPI endpoint (health probes are not served on the main gateway)
    let response = router
        .oneshot(
            Request::builder()
                .uri("/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "OpenAPI endpoint should be accessible"
    );
}

#[tokio::test]
async fn test_public_routes_with_prefix_accessible() {
    // Create api-gateway with auth disabled and test prefixed public routes
    let config = json!({
        "api-gateway": {
            "config": {
                "bind_addr": "0.0.0.0:8080",
                "enable_docs": true,
                "cors_enabled": false,
                "auth_disabled": true, // Using disabled for simplicity in test
                "prefix_path": "/cf",
            }
        }
    });

    let api_ctx = create_api_gateway_ctx(config);
    let test_ctx = create_test_gear_ctx();

    let api_gateway = api_gateway::ApiGateway::default();
    api_gateway.init(&api_ctx).await.expect("Failed to init");

    // First call rest_prepare to add built-in routes
    let router = Router::new();
    let router = api_gateway
        .rest_prepare(
            &api_ctx,
            router,
            Arc::new(toolkit::RestHealthcheckRegistry::new()),
        )
        .expect("Failed to prepare");

    // Then register test gear routes
    let test_gear = TestAuthGear;
    let router = test_gear
        .register_rest(&test_ctx, router, &api_gateway)
        .expect("Failed to register routes");

    // Finally finalize
    let router = api_gateway
        .rest_finalize(
            &api_ctx,
            router,
            Arc::new(toolkit::RestHealthcheckRegistry::new()),
        )
        .expect("Failed to finalize");

    // Test OpenAPI endpoint (health probes are not served on the main gateway)
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/cf/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "OpenAPI endpoint should be accessible"
    );

    // Test OpenAPI endpoint
    let response = router
        .oneshot(
            Request::builder()
                .uri("/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "OpenAPI endpoint should be inaccessible without prefix"
    );
}

#[tokio::test]
async fn test_middleware_always_inserts_security_ctx() {
    // This test verifies that SecurityContext is always available in handlers
    let config = json!({
        "api-gateway": {
            "config": {
                "bind_addr": "0.0.0.0:8080",
                "enable_docs": false,
                "cors_enabled": false,
                "auth_disabled": true,
            }
        }
    });

    let api_ctx = create_api_gateway_ctx(config);
    let test_ctx = create_test_gear_ctx();

    let api_gateway = api_gateway::ApiGateway::default();
    api_gateway.init(&api_ctx).await.expect("Failed to init");

    let mut router: Router = Router::new();
    let test_gear = TestAuthGear;
    router = test_gear
        .register_rest(&test_ctx, router, &api_gateway)
        .expect("Failed to register routes");

    let router = api_gateway
        .rest_finalize(
            &api_ctx,
            router,
            Arc::new(toolkit::RestHealthcheckRegistry::new()),
        )
        .expect("Failed to finalize");

    // Make request to protected handler that extracts SecurityContext
    let response = router
        .oneshot(
            Request::builder()
                .uri("/tests/v1/api/protected")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    // Should NOT get 500 error about missing SecurityContext
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "Handler should receive SecurityContext from middleware"
    );
}

#[tokio::test]
async fn test_openapi_includes_security_metadata() {
    let config = json!({
        "api-gateway": {
            "config": {
                "bind_addr": "0.0.0.0:8080",
                "enable_docs": true,
                "cors_enabled": false,
                "auth_disabled": true,
                "require_auth_by_default": true,
            }
        }
    });

    let api_ctx = create_api_gateway_ctx(config);
    let test_ctx = create_test_gear_ctx();

    let api_gateway = api_gateway::ApiGateway::default();
    api_gateway.init(&api_ctx).await.expect("Failed to init");

    let router = Router::new();
    let test_gear = TestAuthGear;
    let _router = test_gear
        .register_rest(&test_ctx, router, &api_gateway)
        .expect("Failed to register routes");

    // Build OpenAPI spec
    let openapi = api_gateway
        .build_openapi()
        .expect("Failed to build OpenAPI");
    let spec = serde_json::to_value(&openapi).expect("Failed to serialize");

    // Verify security scheme exists
    let security_schemes = spec
        .pointer("/components/securitySchemes")
        .expect("Security schemes should exist");
    assert!(
        security_schemes.get("bearerAuth").is_some(),
        "bearerAuth scheme should be registered"
    );

    // Verify protected route has security requirement
    // Path is /tests/v1/api/protected, JSON pointer escapes / as ~1
    let protected_security = spec.pointer("/paths/~1tests~1v1~1api~1protected/get/security");
    assert!(
        protected_security.is_some(),
        "Protected route should have security requirement in OpenAPI"
    );

    // Verify public route does NOT have security requirement
    let public_security = spec.pointer("/paths/~1tests~1v1~1api~1public/get/security");
    assert!(
        public_security.is_none()
            || public_security
                .unwrap()
                .as_array()
                .is_some_and(Vec::is_empty),
        "Public route should NOT have security requirement in OpenAPI"
    );
}

#[tokio::test]
async fn test_route_pattern_matching_with_path_params() {
    // This test verifies that routes with path parameters (e.g., /users/{id})
    // are properly matched under a configured prefix (auth disabled in this test)
    let config = json!({
        "api-gateway": {
            "config": {
                "bind_addr": "0.0.0.0:8080",
                "enable_docs": false,
                "cors_enabled": false,
                "auth_disabled": true, // Disabled for test simplicity
            }
        }
    });

    let api_ctx = create_api_gateway_ctx(config);
    let test_ctx = create_test_gear_ctx();

    let api_gateway = api_gateway::ApiGateway::default();
    api_gateway.init(&api_ctx).await.expect("Failed to init");

    let mut router = Router::new();
    let test_gear = TestAuthGear;
    router = test_gear
        .register_rest(&test_ctx, router, &api_gateway)
        .expect("Failed to register routes");

    let router = api_gateway
        .rest_finalize(
            &api_ctx,
            router,
            Arc::new(toolkit::RestHealthcheckRegistry::new()),
        )
        .expect("Failed to finalize");

    // Test that /tests/v1/api/users/123 is accessible (matches /tests/v1/api/users/{id})
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/tests/v1/api/users/123")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "Route with path parameter should be accessible and matched correctly"
    );

    // Test that /tests/v1/api/users/abc-def-456 is also accessible
    let response = router
        .oneshot(
            Request::builder()
                .uri("/tests/v1/api/users/abc-def-456")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "Route with different path parameter value should also be accessible"
    );
}

#[tokio::test]
async fn test_route_pattern_matching_with_prefix_path_params() {
    // This test verifies that routes with path parameters (e.g., /users/{id})
    // are properly matched and authorization is enforced
    let config = json!({
        "api-gateway": {
            "config": {
                "bind_addr": "0.0.0.0:8080",
                "enable_docs": false,
                "cors_enabled": false,
                "auth_disabled": true, // Disabled for test simplicity
                "prefix_path": "/cf",
            }
        }
    });

    let api_ctx = create_api_gateway_ctx(config);
    let test_ctx = create_test_gear_ctx();

    let api_gateway = api_gateway::ApiGateway::default();
    api_gateway.init(&api_ctx).await.expect("Failed to init");

    let mut router = Router::new();
    let test_gear = TestAuthGear;
    router = test_gear
        .register_rest(&test_ctx, router, &api_gateway)
        .expect("Failed to register routes");

    let router = api_gateway
        .rest_finalize(
            &api_ctx,
            router,
            Arc::new(toolkit::RestHealthcheckRegistry::new()),
        )
        .expect("Failed to finalize");

    // Test that /tests/v1/api/users/123 is accessible (matches /tests/v1/api/users/{id})
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/cf/tests/v1/api/users/123")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "Route with path parameter should be accessible and matched correctly"
    );

    // Test that /tests/v1/api/users/abc-def-456 is also accessible
    let response = router
        .oneshot(
            Request::builder()
                .uri("/cf/tests/v1/api/users/abc-def-456")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "Route with different path parameter value should also be accessible"
    );
}

// ---------------------------------------------------------------------------
// Auth-enabled tests: verify the actual authn_middleware with a mock AuthN client
// ---------------------------------------------------------------------------

/// Test gear for auth-enabled tests.
///
/// Registers both a protected and a public route.
/// The public route also extracts `SecurityContext` so tests can verify
/// that anonymous context is injected for public endpoints.
pub struct TestAuthEnabledGear;

#[async_trait]
impl Gear for TestAuthEnabledGear {
    async fn init(&self, _ctx: &GearCtx) -> Result<()> {
        Ok(())
    }
}

impl RestApiCapability for TestAuthEnabledGear {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> Result<Router> {
        let router = OperationBuilder::get("/tests/v1/api/protected")
            .operation_id("test_auth.protected")
            .authenticated()
            .require_license_features::<License>([])
            .summary("Protected endpoint")
            .handler(protected_handler)
            .json_response_with_schema::<TestResponse>(openapi, http::StatusCode::OK, "Success")
            .error_401(openapi)
            .error_403(openapi)
            .register(router, openapi);

        let router = OperationBuilder::get("/tests/v1/api/bearer")
            .operation_id("test_auth.bearer")
            .authenticated()
            .require_license_features::<License>([])
            .summary("Reports the effective bearer")
            .handler(bearer_handler)
            .json_response_with_schema::<TestResponse>(openapi, http::StatusCode::OK, "Success")
            .error_401(openapi)
            .register(router, openapi);

        // Public route that extracts SecurityContext so tests can verify anonymous ctx
        let router = OperationBuilder::get("/tests/v1/api/public-ctx")
            .operation_id("test_auth.public_ctx")
            .anonymous()
            .summary("Public endpoint with security context")
            .handler(protected_handler) // reuse: extracts SecurityContext
            .json_response_with_schema::<TestResponse>(openapi, http::StatusCode::OK, "Success")
            .register(router, openapi);

        Ok(router)
    }
}

async fn create_router(config: serde_json::Value, mock: MockAuthNResolver) -> Router {
    create_router_sharing(config, Arc::new(mock)).await
}

/// Like [`create_router`], keeping a handle on the mock for call assertions.
async fn create_router_sharing(config: serde_json::Value, mock: Arc<MockAuthNResolver>) -> Router {
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn AuthNResolverApi>(mock);

    let api_ctx = GearCtx::new(
        "api-gateway",
        Uuid::new_v4(),
        Arc::new(TestConfigProvider { config }),
        hub,
        tokio_util::sync::CancellationToken::new(),
    );
    let test_ctx = create_test_gear_ctx();

    let api_gateway = api_gateway::ApiGateway::default();
    api_gateway.init(&api_ctx).await.expect("Failed to init");
    api_gateway
        .post_init(&api_ctx)
        .await
        .expect("AuthN binding");

    let mut router = Router::new();
    let test_gear = TestAuthEnabledGear;
    router = test_gear
        .register_rest(&test_ctx, router, &api_gateway)
        .expect("Failed to register routes");

    api_gateway
        .rest_finalize(
            &api_ctx,
            router,
            Arc::new(toolkit::RestHealthcheckRegistry::new()),
        )
        .expect("Failed to finalize")
}

/// Create a finalized router with auth **enabled** and the given mock `AuthN` client.
async fn create_auth_enabled_router(mock: MockAuthNResolver, cors_enabled: bool) -> Router {
    let config = json!({
        "api-gateway": {
            "config": {
                "bind_addr": "0.0.0.0:8080",
                "enable_docs": false,
                "cors_enabled": cors_enabled,
                "auth_disabled": false,
            }
        }
    });

    create_router(config, mock).await
}

async fn create_auth_enabled_with_prefix_router(
    mock: MockAuthNResolver,
    cors_enabled: bool,
) -> Router {
    let config = json!({
        "api-gateway": {
            "config": {
                "bind_addr": "0.0.0.0:8080",
                "enable_docs": false,
                "cors_enabled": cors_enabled,
                "auth_disabled": false,
                "prefix_path": "/cf",
            }
        }
    });

    create_router(config, mock).await
}

/// Build a mock that accepts a specific token and returns a `SecurityContext` with known IDs.
fn mock_accepting_token(
    valid_token: &'static str,
    subject_id: Uuid,
    tenant_id: Uuid,
) -> MockAuthNResolver {
    mock_accepting(
        valid_token,
        WireSecurityContext::new(subject_id, tenant_id, vec![]),
    )
}

/// Accept `valid_token` as `identity`; reject any other token as invalid.
fn mock_accepting(valid_token: &'static str, identity: WireSecurityContext) -> MockAuthNResolver {
    let mock = MockAuthNResolver::new();
    mock.on_authenticate(move |request| {
        Ok(if request.bearer_token.expose_secret() == valid_token {
            MockAuthNResolver::authenticated(identity.clone())
        } else {
            MockAuthNResolver::rejected(RejectionReason::Invalid)
        })
    });
    mock
}

/// Build a mock that always returns the given error.
fn mock_returning_error(err_fn: fn() -> CanonicalError) -> MockAuthNResolver {
    let mock = MockAuthNResolver::new();
    mock.on_authenticate(move |_| Err(err_fn()));
    mock
}

/// Build a mock that accepts a specific token and returns a `SecurityContext`
/// carrying the given token scopes (for scope-enforcement tests).
fn mock_accepting_token_with_scopes(
    valid_token: &'static str,
    scopes: Vec<String>,
) -> MockAuthNResolver {
    mock_accepting(
        valid_token,
        WireSecurityContext::new(Uuid::new_v4(), Uuid::new_v4(), scopes),
    )
}

/// Create a finalized router with auth **enabled** and route-policy scope
/// enforcement covering `/tests/v1/api/**` with the given required scopes.
async fn create_scope_enforced_router(mock: MockAuthNResolver, required_scopes: &[&str]) -> Router {
    let config = json!({
        "api-gateway": {
            "config": {
                "bind_addr": "0.0.0.0:8080",
                // Scope enforcement requires auth to be enabled (gear rejects the
                // combination otherwise); stated explicitly as test precondition.
                "auth_disabled": false,
                "route_policies": {
                    "enabled": true,
                    "rules": [
                        { "path": "/tests/v1/api/**", "required_scopes": required_scopes }
                    ]
                }
            }
        }
    });

    create_router(config, mock).await
}

// --- Auth-enabled integration tests ---

#[tokio::test]
async fn test_valid_token_returns_200() {
    let subject_id = Uuid::new_v4();
    let tenant_id = Uuid::new_v4();
    let mock = mock_accepting_token("valid-test-token", subject_id, tenant_id);

    let router = create_auth_enabled_router(mock, false).await;

    let response = router
        .oneshot(
            Request::builder()
                .uri("/tests/v1/api/protected")
                .header(header::AUTHORIZATION, "Bearer valid-test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(response.status(), StatusCode::OK);

    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["user_id"], subject_id.to_string());
}

#[tokio::test]
async fn test_missing_token_returns_401() {
    let mock = mock_accepting_token("any", Uuid::new_v4(), Uuid::new_v4());
    let router = create_auth_enabled_router(mock, false).await;

    let response = router
        .oneshot(
            Request::builder()
                .uri("/tests/v1/api/protected")
                // No Authorization header
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "Missing token should yield 401"
    );
    assert_eq!(content_type(&response), PROBLEM_JSON);
    // RFC 6750 §3: no credentials were presented, so the challenge carries a
    // `realm` auth-param but no `error` code. Exactly one challenge — no dup.
    assert_eq!(
        www_authenticate_all(&response),
        [r#"Bearer realm="api""#],
        "Missing token should emit a single WWW-Authenticate challenge"
    );
    let problem = problem_from(response).await;
    assert_eq!(problem.problem_type, UNAUTHENTICATED_TYPE);
    assert_eq!(problem.context["reason"], "MISSING_BEARER");
}

#[tokio::test]
async fn test_invalid_token_returns_401() {
    let mock = mock_accepting_token("good-token", Uuid::new_v4(), Uuid::new_v4());
    let router = create_auth_enabled_router(mock, false).await;

    let response = router
        .oneshot(
            Request::builder()
                .uri("/tests/v1/api/protected")
                .header(header::AUTHORIZATION, "Bearer bad-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "Invalid token should yield 401"
    );
    assert_eq!(content_type(&response), PROBLEM_JSON);
    // RFC 6750 §3.1: a token was presented but rejected, so the challenge
    // carries the `invalid_token` error code. Exactly one challenge — no dup.
    assert_eq!(
        www_authenticate_all(&response),
        [r#"Bearer error="invalid_token""#],
        "Invalid token should emit a single WWW-Authenticate challenge"
    );
    let problem = problem_from(response).await;
    assert_eq!(problem.problem_type, UNAUTHENTICATED_TYPE);
    assert_eq!(problem.context["reason"], "AUTHN_FAILED");
}

/// A malformed `Authorization` input is refused at the gateway by the receiving hop's rule:
/// `401 INVALID_BEARER`, with neither the resolver nor the handler (or proxy) reached.
#[tokio::test]
async fn a_malformed_authorization_is_refused_before_the_resolver() {
    let cases: [(&str, &[&str]); 5] = [
        (
            "duplicate fields",
            &["Bearer good-token", "Bearer other-token"],
        ),
        (
            "duplicate identical fields",
            &["Bearer good-token", "Bearer good-token"],
        ),
        ("empty token", &["Bearer "]),
        ("embedded whitespace", &["Bearer good token"]),
        ("another scheme", &["Basic Z29vZC10b2tlbg=="]),
    ];
    for (case, values) in cases {
        let mock = Arc::new(mock_accepting_token(
            "good-token",
            Uuid::new_v4(),
            Uuid::new_v4(),
        ));
        let config = json!({
            "api-gateway": {
                "config": {
                    "bind_addr": "0.0.0.0:8080",
                    "enable_docs": false,
                    "cors_enabled": false,
                    "auth_disabled": false,
                }
            }
        });
        let router = create_router_sharing(config, Arc::clone(&mock)).await;
        let mut request = Request::builder().uri("/tests/v1/api/protected");
        for value in values {
            request = request.header(header::AUTHORIZATION, *value);
        }

        let response = router
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .expect("Request failed");

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{case}");
        assert_eq!(
            www_authenticate_all(&response),
            [r#"Bearer error="invalid_token""#],
            "{case}"
        );
        let problem = problem_from(response).await;
        assert_eq!(problem.context["reason"], "INVALID_BEARER", "{case}");
        assert_eq!(
            mock.authenticate_call_count(),
            0,
            "{case}: no resolver call"
        );
    }
}

async fn get_with_bearer(router: Router, uri: &str, bearer: &str) -> Response {
    router
        .oneshot(
            Request::builder()
                .uri(uri)
                .header(header::AUTHORIZATION, format!("Bearer {bearer}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed")
}

#[tokio::test]
async fn an_expired_token_is_401_with_an_invalid_token_challenge() {
    let mock = MockAuthNResolver::new();
    mock.authenticate_returns(Ok(MockAuthNResolver::rejected(RejectionReason::Expired)));
    let router = create_auth_enabled_router(mock, false).await;

    let response = get_with_bearer(router, "/tests/v1/api/protected", "expired").await;

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        www_authenticate_all(&response),
        [r#"Bearer error="invalid_token""#]
    );
}

/// A workload rejection of the gateway itself is an infrastructure failure:
/// never a 401 for the user's token.
#[tokio::test]
#[tracing_test::traced_test]
async fn a_resolver_unauthenticated_error_is_500_not_401() {
    let mock = mock_returning_error(|| {
        CanonicalError::unauthenticated()
            .with_reason("MISSING_INTERNAL_TOKEN")
            .create()
    });
    let router = create_auth_enabled_router(mock, false).await;

    let response = get_with_bearer(router, "/tests/v1/api/protected", "some-token").await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(www_authenticate_all(&response).is_empty());
    let problem = problem_from(response).await;
    assert!(!problem.detail.contains("MISSING_INTERNAL_TOKEN"));
    assert!(logs_contain("workload_authentication_failed"));
    assert!(!logs_contain("MISSING_INTERNAL_TOKEN"));
}

#[tokio::test]
async fn the_context_carries_the_presented_token_or_the_exchanged_one() {
    let identity = WireSecurityContext::new(Uuid::from_u128(1), Uuid::from_u128(2), vec![]);
    let plain = mock_accepting("presented", identity.clone());
    let router = create_auth_enabled_router(plain, false).await;
    let response = get_with_bearer(router, "/tests/v1/api/bearer", "presented").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["message"], "presented");

    let exchanging = MockAuthNResolver::new();
    exchanging.authenticate_returns(Ok(
        authn_resolver_sdk::AuthenticationOutcome::Authenticated(
            authn_resolver_sdk::AuthenticationResult::new(
                identity,
                authn_resolver_sdk::CachePolicy::NoStore,
            )
            .with_access_token("exchanged-access-token"),
        ),
    ));
    let router = create_auth_enabled_router(exchanging, false).await;
    let response = get_with_bearer(router, "/tests/v1/api/bearer", "long-lived-api-key").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: serde_json::Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(body["message"], "exchanged-access-token");
}

/// A success the gateway cannot use (nil subject) never admits the request.
#[tokio::test]
#[tracing_test::traced_test]
async fn an_unusable_identity_is_500() {
    let mock = mock_accepting(
        "token",
        WireSecurityContext::new(Uuid::nil(), Uuid::from_u128(2), vec![]),
    );
    let router = create_auth_enabled_router(mock, false).await;

    let response = get_with_bearer(router, "/tests/v1/api/protected", "token").await;

    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(www_authenticate_all(&response).is_empty());
    assert!(logs_contain("AuthN returned an unusable identity"));
}

#[tokio::test]
async fn test_service_unavailable_returns_503() {
    let mock = mock_returning_error(|| CanonicalError::service_unavailable().create());
    let router = create_auth_enabled_router(mock, false).await;

    let response = router
        .oneshot(
            Request::builder()
                .uri("/tests/v1/api/protected")
                .header(header::AUTHORIZATION, "Bearer some-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "ServiceUnavailable should yield 503"
    );
    assert_eq!(content_type(&response), PROBLEM_JSON);
    // A 503 is an infrastructure failure, not a credential rejection, so it
    // must not carry a bearer challenge.
    assert!(www_authenticate_all(&response).is_empty());
    let problem = problem_from(response).await;
    assert_eq!(problem.problem_type, SERVICE_UNAVAILABLE_TYPE);
    assert_eq!(problem.context["retry_after_seconds"], 5);
}

/// The resolver as a resource, so its builder yields a `DeadlineExceeded`.
#[toolkit_canonical_errors::resource_error(toolkit_gts::gts_id!("cf.test.gateway.authn_resolver.v1~"))]
struct ResolverResource;

/// A resolver that gave up in time (`DeadlineExceeded`) is an outage like
/// `ServiceUnavailable`: `503` with a retry hint, never a bearer challenge.
#[tokio::test]
async fn test_resolver_deadline_returns_503() {
    let mock = mock_returning_error(|| {
        ResolverResource::deadline_exceeded("the resolver gave up").create()
    });
    let router = create_auth_enabled_router(mock, false).await;

    let response = router
        .oneshot(
            Request::builder()
                .uri("/tests/v1/api/protected")
                .header(header::AUTHORIZATION, "Bearer some-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::SERVICE_UNAVAILABLE,
        "DeadlineExceeded should yield 503"
    );
    assert_eq!(content_type(&response), PROBLEM_JSON);
    // A 503 is an infrastructure failure, not a credential rejection, so it
    // must not carry a bearer challenge.
    assert!(www_authenticate_all(&response).is_empty());
    let problem = problem_from(response).await;
    assert_eq!(problem.problem_type, SERVICE_UNAVAILABLE_TYPE);
    assert_eq!(problem.context["retry_after_seconds"], 5);
}

#[tokio::test]
async fn test_internal_error_returns_500() {
    let mock = mock_returning_error(|| CanonicalError::internal("boom").create());
    let router = create_auth_enabled_router(mock, false).await;

    let response = router
        .oneshot(
            Request::builder()
                .uri("/tests/v1/api/protected")
                .header(header::AUTHORIZATION, "Bearer some-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "Internal error should yield 500"
    );
    assert_eq!(content_type(&response), PROBLEM_JSON);
    // A 500 is an infrastructure failure, not a credential rejection, so it
    // must not carry a bearer challenge.
    assert!(www_authenticate_all(&response).is_empty());
    let problem = problem_from(response).await;
    assert_eq!(problem.problem_type, INTERNAL_TYPE);
}

#[tokio::test]
async fn test_public_route_with_auth_enabled() {
    // Mock that would reject any token — proves it is never called for public routes
    let mock = mock_returning_error(|| CanonicalError::internal("should not be called").create());
    let router = create_auth_enabled_router(mock, false).await;

    // No Authorization header on a public route
    let response = router
        .oneshot(
            Request::builder()
                .uri("/tests/v1/api/public-ctx")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "Public route should return 200 even with auth enabled and no token"
    );

    // Verify the handler received an anonymous SecurityContext (subject_id = Uuid::default)
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["user_id"],
        Uuid::default().to_string(),
        "Public route should receive anonymous SecurityContext"
    );
}

#[tokio::test]
async fn test_public_route_with_prefix_auth_enabled() {
    // Mock that would reject any token — proves it is never called for public routes
    let mock = mock_returning_error(|| CanonicalError::internal("should not be called").create());
    let router = create_auth_enabled_with_prefix_router(mock, false).await;

    // No Authorization header on a public route
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .uri("/cf/tests/v1/api/public-ctx")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "Public route should return 200 even with auth enabled and no token"
    );

    // Verify the handler received an anonymous SecurityContext (subject_id = Uuid::default)
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        json["user_id"],
        Uuid::default().to_string(),
        "Public route should receive anonymous SecurityContext"
    );

    let response = router
        .oneshot(
            Request::builder()
                .uri("/tests/v1/api/public-ctx")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "Public route should return 404 for unknown paths"
    );
}

#[tokio::test]
async fn test_cors_preflight_skips_auth() {
    // Mock that rejects everything — proves auth is skipped for preflight
    let mock = mock_returning_error(|| CanonicalError::internal("should not be called").create());
    let router = create_auth_enabled_router(mock, true).await;

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::OPTIONS)
                .uri("/tests/v1/api/protected")
                .header(header::ORIGIN, "https://example.com")
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    // With CORS enabled, a preflight should NOT be rejected by auth.
    // The exact status depends on the CORS layer (usually 200),
    // but it must NOT be 401/403.
    assert_ne!(
        response.status(),
        StatusCode::UNAUTHORIZED,
        "CORS preflight must not be blocked by auth"
    );
    assert_ne!(
        response.status(),
        StatusCode::FORBIDDEN,
        "CORS preflight must not be blocked by auth"
    );
}

#[tokio::test]
async fn test_insufficient_scope_returns_403_with_challenge() {
    // Valid token, but its scopes do not satisfy the route policy.
    let mock = mock_accepting_token_with_scopes("valid-test-token", vec!["read:other".to_owned()]);
    let router = create_scope_enforced_router(mock, &["admin"]).await;

    let response = router
        .oneshot(
            Request::builder()
                .uri("/tests/v1/api/protected")
                .header(header::AUTHORIZATION, "Bearer valid-test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::FORBIDDEN,
        "Insufficient scope should yield 403"
    );
    assert_eq!(content_type(&response), PROBLEM_JSON);
    // RFC 6750 §3.1: a valid token lacked the required scope, so the challenge
    // carries the `insufficient_scope` error code. Exactly one challenge — no dup.
    assert_eq!(
        www_authenticate_all(&response),
        [r#"Bearer error="insufficient_scope""#],
        "Insufficient scope should emit a single WWW-Authenticate challenge"
    );
    let problem = problem_from(response).await;
    assert_eq!(problem.problem_type, PERMISSION_DENIED_TYPE);
    assert_eq!(problem.context["reason"], "INSUFFICIENT_SCOPES");
}

#[tokio::test]
async fn test_wildcard_scope_passes_enforcement() {
    // First-party apps carry the `["*"]` scope and bypass route-policy checks.
    let mock = mock_accepting_token_with_scopes("valid-test-token", vec!["*".to_owned()]);
    let router = create_scope_enforced_router(mock, &["admin"]).await;

    let response = router
        .oneshot(
            Request::builder()
                .uri("/tests/v1/api/protected")
                .header(header::AUTHORIZATION, "Bearer valid-test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("Request failed");

    assert_eq!(
        response.status(),
        StatusCode::OK,
        "Wildcard scope should satisfy any route policy"
    );
    // A successful response must not carry a bearer challenge.
    assert!(www_authenticate_all(&response).is_empty());
}

// Tenant/platform authentication through the embedded gateway (T25).

/// `GET` tenant-authenticated (echo), `POST` platform (context-free).
const AXIS_PATH: &str = "/tests/v1/api/axis";
/// `GET` platform (context-free), so `HEAD` inheritance can be tested.
const AXIS_PLATFORM_PATH: &str = "/tests/v1/api/axis-platform";
/// `POST` platform (echo), to see which planes reach an admitted handler.
const AXIS_ECHO_PATH: &str = "/tests/v1/api/axis-echo";
/// `GET` platform (context-free) on a parameterized template.
const AXIS_ITEM_PATH: &str = "/tests/v1/api/axis-items/{id}";
/// `GET` anonymous (context-free).
const AXIS_PUBLIC_PATH: &str = "/tests/v1/api/axis-public";
const AXIS_INTERNAL_SECRET: &str = "axis-internal-secret";
const AXIS_INTERNAL_HEADER: &str = "x-toolkit-internal-token";
const AXIS_BEARER: &str = "valid-test-token";

/// A tenant route's handler: reports which validated planes, and whether the internal
/// token header, reached it.
async fn tenant_handler(
    Extension(_ctx): Extension<SecurityContext>,
    platform: Option<Extension<PlatformSecurityContext>>,
    headers: http::HeaderMap,
) -> String {
    format!(
        "tenant=true platform={} token_header={}",
        platform.is_some(),
        headers.contains_key(AXIS_INTERNAL_HEADER)
    )
}

/// A platform route's handler: reports which validated planes reached it.
async fn platform_handler(
    Extension(_ctx): Extension<PlatformSecurityContext>,
    tenant: Option<Extension<SecurityContext>>,
) -> String {
    format!("tenant={} platform=true", tenant.is_some())
}

/// Reads no context, so only the gateway's own layers can refuse a request.
async fn context_free_handler() -> &'static str {
    "ok"
}

/// An anonymous route's handler: whether its context is the anonymous one.
async fn axis_public_handler(Extension(ctx): Extension<SecurityContext>) -> &'static str {
    if ctx.is_anonymous() {
        "anonymous"
    } else {
        "subject"
    }
}

pub struct TestAxisGear;

#[async_trait]
impl Gear for TestAxisGear {
    async fn init(&self, _ctx: &GearCtx) -> Result<()> {
        Ok(())
    }
}

impl RestApiCapability for TestAxisGear {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> Result<Router> {
        let router = OperationBuilder::get(AXIS_PATH)
            .operation_id("test_axis.tenant")
            .authenticated()
            .require_license_features::<License>([])
            .handler(tenant_handler)
            .text_response(http::StatusCode::OK, "OK", "text/plain")
            .register(router, openapi);
        let router = OperationBuilder::post(AXIS_PATH)
            .operation_id("test_axis.platform")
            .platform_authenticated()
            .require_license_features::<License>([])
            .handler(context_free_handler)
            .text_response(http::StatusCode::OK, "OK", "text/plain")
            .register(router, openapi);
        let router = OperationBuilder::get(AXIS_PLATFORM_PATH)
            .operation_id("test_axis.platform_get")
            .platform_authenticated()
            .require_license_features::<License>([])
            .handler(context_free_handler)
            .text_response(http::StatusCode::OK, "OK", "text/plain")
            .register(router, openapi);
        let router = OperationBuilder::get(AXIS_ITEM_PATH)
            .operation_id("test_axis.platform_item")
            .platform_authenticated()
            .require_license_features::<License>([])
            .handler(context_free_handler)
            .text_response(http::StatusCode::OK, "OK", "text/plain")
            .register(router, openapi);
        let router = OperationBuilder::get(AXIS_PUBLIC_PATH)
            .operation_id("test_axis.public")
            .anonymous()
            .handler(axis_public_handler)
            .text_response(http::StatusCode::OK, "OK", "text/plain")
            .register(router, openapi);
        Ok(OperationBuilder::post(AXIS_ECHO_PATH)
            .operation_id("test_axis.platform_echo")
            .platform_authenticated()
            .require_license_features::<License>([])
            .handler(platform_handler)
            .text_response(http::StatusCode::OK, "OK", "text/plain")
            .register(router, openapi))
    }
}

/// Disable default auth to test declared route policy, with or without an internal authenticator.
fn axis_config(internal_auth: bool) -> serde_json::Value {
    let mut config = json!({
        "bind_addr": "0.0.0.0:8080",
        "enable_docs": false,
        "auth_disabled": false,
        "require_auth_by_default": false,
    });
    if internal_auth {
        config["internal_auth"] = json!({
            "provider": "shared_secret",
            "secret": AXIS_INTERNAL_SECRET,
        });
    }
    config
}

/// A finalized gateway serving [`TestAxisGear`] under `config`.
async fn create_axis_router(config: serde_json::Value) -> Router {
    create_router_serving(config, &TestAxisGear).await
}

/// A finalized gateway serving `gear`'s routes under `config`.
async fn create_router_serving(config: serde_json::Value, gear: &dyn RestApiCapability) -> Router {
    let mock = mock_accepting_token(AXIS_BEARER, Uuid::new_v4(), Uuid::new_v4());
    create_router_serving_with(config, gear, Arc::new(mock)).await
}

/// Like [`create_router_serving`], authenticating with `mock`.
async fn create_router_serving_with(
    config: serde_json::Value,
    gear: &dyn RestApiCapability,
    mock: Arc<MockAuthNResolver>,
) -> Router {
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn AuthNResolverApi>(mock);
    let api_ctx = GearCtx::new(
        "api-gateway",
        Uuid::new_v4(),
        Arc::new(TestConfigProvider {
            config: json!({ "api-gateway": { "config": config } }),
        }),
        hub,
        tokio_util::sync::CancellationToken::new(),
    );
    let api_gateway = api_gateway::ApiGateway::default();
    api_gateway.init(&api_ctx).await.expect("Failed to init");
    api_gateway
        .post_init(&api_ctx)
        .await
        .expect("AuthN binding");
    let router = gear
        .register_rest(&create_test_gear_ctx(), Router::new(), &api_gateway)
        .expect("Failed to register routes");
    api_gateway
        .rest_finalize(
            &api_ctx,
            router,
            Arc::new(toolkit::RestHealthcheckRegistry::new()),
        )
        .expect("Failed to finalize")
}

/// Returns status, body, and whether the gateway issued the RFC 6750 bearer challenge.
/// The challenge distinguishes gateway refusal from a handler extractor’s refusal.
async fn axis_call(
    router: Router,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    token: Option<&str>,
) -> (StatusCode, String, bool) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(value) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {value}"));
    }
    if let Some(value) = token {
        builder = builder.header(AXIS_INTERNAL_HEADER, value);
    }
    let response = router
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .expect("Request failed");
    let status = response.status();
    let challenged = !www_authenticate_all(&response).is_empty();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        String::from_utf8_lossy(&body).into_owned(),
        challenged,
    )
}

type AxisCase<'a> = (Option<&'a str>, Option<&'a str>, StatusCode, &'a str);

/// Every `(bearer, token, expected status, case)` against `method uri`.
async fn assert_axis_cases(
    config: &serde_json::Value,
    method: &Method,
    uri: &str,
    cases: &[AxisCase<'_>],
) {
    for (bearer, token, want, case) in cases {
        let router = create_axis_router(config.clone()).await;
        let (status, body, _) = axis_call(router, method.clone(), uri, *bearer, *token).await;
        assert_eq!(status, *want, "{method} {uri}: {case}: {body}");
    }
}

#[tokio::test]
async fn tenant_routes_require_a_bearer_at_the_gateway() {
    for internal_auth in [false, true] {
        for method in [Method::GET, Method::HEAD] {
            let router = create_axis_router(axis_config(internal_auth)).await;
            let (status, _, challenged) = axis_call(
                router,
                method.clone(),
                AXIS_PATH,
                None,
                Some(AXIS_INTERNAL_SECRET),
            )
            .await;
            assert_eq!(
                (status, challenged),
                (StatusCode::UNAUTHORIZED, true),
                "{method} on an internal token alone, internal_auth={internal_auth}"
            );
            let router = create_axis_router(axis_config(internal_auth)).await;
            let (status, _, challenged) =
                axis_call(router, method.clone(), AXIS_PATH, None, None).await;
            assert_eq!(
                (status, challenged),
                (StatusCode::UNAUTHORIZED, true),
                "{method} without credentials, internal_auth={internal_auth}"
            );
            let router = create_axis_router(axis_config(internal_auth)).await;
            let (status, _, _) =
                axis_call(router, method.clone(), AXIS_PATH, Some(AXIS_BEARER), None).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "{method} on a bearer, internal_auth={internal_auth}"
            );
        }
    }
}

const PLATFORM_CASES: &[AxisCase<'static>] = &[
    (
        None,
        Some(AXIS_INTERNAL_SECRET),
        StatusCode::OK,
        "valid token",
    ),
    (
        Some(AXIS_BEARER),
        Some(AXIS_INTERNAL_SECRET),
        StatusCode::UNAUTHORIZED,
        "valid bearer and token",
    ),
    (None, None, StatusCode::UNAUTHORIZED, "neither"),
    (
        Some(AXIS_BEARER),
        None,
        StatusCode::UNAUTHORIZED,
        "valid bearer alone",
    ),
    (
        None,
        Some("forged"),
        StatusCode::UNAUTHORIZED,
        "forged token",
    ),
    (
        Some("forged"),
        Some(AXIS_INTERNAL_SECRET),
        StatusCode::UNAUTHORIZED,
        "forged bearer beside valid token",
    ),
    (
        Some(AXIS_BEARER),
        Some("forged"),
        StatusCode::UNAUTHORIZED,
        "valid bearer beside forged token",
    ),
];

#[tokio::test]
async fn platform_routes_require_a_validated_internal_token_at_the_gateway() {
    let config = axis_config(true);
    assert_axis_cases(&config, &Method::POST, AXIS_PATH, PLATFORM_CASES).await;
    assert_axis_cases(&config, &Method::GET, AXIS_PLATFORM_PATH, PLATFORM_CASES).await;
    assert_axis_cases(&config, &Method::HEAD, AXIS_PLATFORM_PATH, PLATFORM_CASES).await;
}

#[tokio::test]
async fn platform_routes_are_refused_without_a_gateway_internal_authenticator() {
    let cases: &[AxisCase<'_>] = &[
        (
            None,
            Some(AXIS_INTERNAL_SECRET),
            StatusCode::UNAUTHORIZED,
            "token, nothing to validate it",
        ),
        (
            Some(AXIS_BEARER),
            Some(AXIS_INTERNAL_SECRET),
            StatusCode::UNAUTHORIZED,
            "bearer and token",
        ),
        (
            Some(AXIS_BEARER),
            None,
            StatusCode::UNAUTHORIZED,
            "bearer alone",
        ),
    ];
    assert_axis_cases(&axis_config(false), &Method::POST, AXIS_PATH, cases).await;
}

#[tokio::test]
async fn platform_handlers_see_only_the_platform_plane() {
    let router = create_axis_router(axis_config(true)).await;
    let (status, body, _) = axis_call(
        router,
        Method::POST,
        AXIS_ECHO_PATH,
        None,
        Some(AXIS_INTERNAL_SECRET),
    )
    .await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::OK, "tenant=false platform=true")
    );
}

#[tokio::test]
async fn parameterized_platform_routes_resolve_by_template() {
    // Platform routes are looked up by matched template, not by the concrete request path.
    for prefix in ["", "/cf"] {
        let mut config = axis_config(true);
        if !prefix.is_empty() {
            config["prefix_path"] = json!(prefix);
        }
        let cases: &[AxisCase<'_>] = &[
            (
                None,
                Some(AXIS_INTERNAL_SECRET),
                StatusCode::OK,
                "valid token",
            ),
            (None, None, StatusCode::UNAUTHORIZED, "neither"),
            (
                Some(AXIS_BEARER),
                None,
                StatusCode::UNAUTHORIZED,
                "valid bearer alone",
            ),
        ];
        let uri = format!("{prefix}/tests/v1/api/axis-items/42");
        assert_axis_cases(&config, &Method::GET, &uri, cases).await;
    }
}

/// Status and body of `method uri` carrying every `authorizations` value and `token`.
async fn axis_call_raw(
    config: &serde_json::Value,
    method: &Method,
    uri: &str,
    authorizations: &[&str],
    token: Option<&str>,
) -> (StatusCode, String) {
    let mut builder = Request::builder().method(method.clone()).uri(uri);
    for value in authorizations {
        builder = builder.header(header::AUTHORIZATION, *value);
    }
    if let Some(value) = token {
        builder = builder.header(AXIS_INTERNAL_HEADER, value);
    }
    let response = create_axis_router(config.clone())
        .await
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .expect("Request failed");
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn both_credentials_are_refused_on_every_route() {
    // Refused before either authenticator runs, so validity and form do not matter.
    let bearer = format!("Bearer {AXIS_BEARER}");
    let authorizations: [&[&str]; 5] = [
        &[bearer.as_str()],
        &["Bearer forged"],
        &["Basic dXNlcjpwYXNz"],
        &["Bearer "],
        &[bearer.as_str(), bearer.as_str()],
    ];
    let mut auth_disabled = axis_config(true);
    auth_disabled["auth_disabled"] = json!(true);
    let mut prefixed = axis_config(true);
    prefixed["prefix_path"] = json!("/cf");
    let routes = [
        (Method::POST, AXIS_ECHO_PATH),
        (Method::HEAD, AXIS_PLATFORM_PATH),
        (Method::GET, AXIS_PATH),
        (Method::HEAD, AXIS_PATH),
        (Method::GET, AXIS_PUBLIC_PATH),
    ];
    for (config, prefix) in [
        (axis_config(true), ""),
        (axis_config(false), ""),
        (auth_disabled, ""),
        (prefixed, "/cf"),
    ] {
        for (method, path) in &routes {
            let uri = format!("{prefix}{path}");
            for authorization in authorizations {
                for token in [AXIS_INTERNAL_SECRET, "forged"] {
                    let (status, body) =
                        axis_call_raw(&config, method, &uri, authorization, Some(token)).await;
                    let case = format!("{method} {uri} {authorization:?} token={token}");
                    assert_eq!(status, StatusCode::UNAUTHORIZED, "{case}: {body}");
                    // HEAD responses carry no body.
                    if *method != Method::HEAD {
                        assert!(body.contains("MIXED_CREDENTIALS"), "{case}: {body}");
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn a_lone_credential_of_the_other_plane_is_dropped_unvalidated() {
    let mut auth_disabled = axis_config(true);
    auth_disabled["auth_disabled"] = json!(true);
    for config in [axis_config(true), auth_disabled.clone()] {
        // A forged bearer would fail validation; dropped, the route only misses its token.
        let (status, body) = axis_call_raw(
            &config,
            &Method::POST,
            AXIS_ECHO_PATH,
            &["Bearer forged"],
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert!(body.contains("MISSING_INTERNAL_TOKEN"), "{body}");
    }
    // A forged token would fail validation; dropped, the route only misses its bearer.
    let (status, body) = axis_call_raw(
        &axis_config(true),
        &Method::GET,
        AXIS_PATH,
        &[],
        Some("forged"),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("MISSING_BEARER"), "{body}");
    // Without a bearer requirement the tenant handler runs, without the token or its context.
    for token in [AXIS_INTERNAL_SECRET, "forged"] {
        let (status, body) =
            axis_call_raw(&auth_disabled, &Method::GET, AXIS_PATH, &[], Some(token)).await;
        assert_eq!(
            (status, body.as_str()),
            (
                StatusCode::OK,
                "tenant=true platform=false token_header=false"
            ),
            "token={token}"
        );
    }
}

#[tokio::test]
async fn platform_routes_under_a_prefix_path() {
    // Policies must resolve unprefixed templates after gateway nesting under `prefix_path`.
    let mut config = axis_config(true);
    config["prefix_path"] = json!("/cf");
    let cases: &[AxisCase<'_>] = &[
        (
            None,
            Some(AXIS_INTERNAL_SECRET),
            StatusCode::OK,
            "valid token",
        ),
        (None, None, StatusCode::UNAUTHORIZED, "neither"),
        (
            Some(AXIS_BEARER),
            None,
            StatusCode::UNAUTHORIZED,
            "valid bearer alone",
        ),
    ];
    assert_axis_cases(&config, &Method::POST, &format!("/cf{AXIS_PATH}"), cases).await;
    assert_axis_cases(
        &config,
        &Method::HEAD,
        &format!("/cf{AXIS_PLATFORM_PATH}"),
        cases,
    )
    .await;
}

#[tokio::test]
async fn platform_routes_with_auth_disabled() {
    // `auth_disabled` must not synthesize a tenant context on platform routes.
    let mut config = axis_config(true);
    config["auth_disabled"] = json!(true);
    let cases: &[AxisCase<'_>] = &[
        (
            None,
            Some(AXIS_INTERNAL_SECRET),
            StatusCode::OK,
            "valid token",
        ),
        (None, None, StatusCode::UNAUTHORIZED, "neither"),
        (
            Some(AXIS_BEARER),
            None,
            StatusCode::UNAUTHORIZED,
            "bearer alone",
        ),
        (
            Some("forged"),
            Some(AXIS_INTERNAL_SECRET),
            StatusCode::UNAUTHORIZED,
            "unvalidated bearer beside valid token",
        ),
    ];
    assert_axis_cases(&config, &Method::POST, AXIS_PATH, cases).await;
    let router = create_axis_router(config).await;
    let (status, body, _) = axis_call(
        router,
        Method::POST,
        AXIS_ECHO_PATH,
        None,
        Some(AXIS_INTERNAL_SECRET),
    )
    .await;
    assert_eq!(
        (status, body.as_str()),
        (StatusCode::OK, "tenant=false platform=true"),
        "no synthetic tenant context on a platform route"
    );
}

#[tokio::test]
async fn tenant_scope_rules_do_not_apply_to_platform_routes() {
    let mut config = axis_config(true);
    config["route_policies"] = json!({
        "enabled": true,
        "rules": [{ "path": "/tests/v1/api/**", "required_scopes": ["axis.write"] }]
    });
    // The mock bearer carries no scopes.
    let cases: &[AxisCase<'_>] = &[
        (
            None,
            Some(AXIS_INTERNAL_SECRET),
            StatusCode::OK,
            "valid token",
        ),
        (
            Some(AXIS_BEARER),
            None,
            StatusCode::UNAUTHORIZED,
            "bearer alone",
        ),
    ];
    assert_axis_cases(&config, &Method::POST, AXIS_PATH, cases).await;
    let router = create_axis_router(config).await;
    let (status, _, _) = axis_call(router, Method::GET, AXIS_PATH, Some(AXIS_BEARER), None).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the rule still binds the tenant route"
    );
}

#[tokio::test]
async fn tenant_handlers_see_only_the_tenant_plane() {
    for internal_auth in [false, true] {
        let router = create_axis_router(axis_config(internal_auth)).await;
        let (status, body, _) =
            axis_call(router, Method::GET, AXIS_PATH, Some(AXIS_BEARER), None).await;
        assert_eq!(
            (status, body.as_str()),
            (
                StatusCode::OK,
                "tenant=true platform=false token_header=false"
            ),
            "internal_auth={internal_auth}"
        );
    }
}

/// Profile 3 derives proxy auth from `OpenAPI` security; platform routes are excluded because the
/// edge strips their token.
#[tokio::test]
async fn discovered_axis_routes() {
    use toolkit::api::{OpenApiInfo, OpenApiRegistryImpl};
    use toolkit_gateway::{
        Endpoint, GatewayProvider, GearName, OpenApiSpec, ProxyRegistry, ToolKitGatewayProvider,
    };

    let openapi = OpenApiRegistryImpl::new();
    let router = OperationBuilder::get(AXIS_PATH)
        .operation_id("test_axis.tenant")
        .authenticated()
        .no_license_required()
        .exposed()
        .handler(tenant_handler)
        .text_response(http::StatusCode::OK, "OK", "text/plain")
        .register(Router::<()>::new(), &openapi);
    let router = OperationBuilder::post(AXIS_PATH)
        .operation_id("test_axis.platform_shared_path")
        .platform_authenticated()
        .no_license_required()
        .exposed()
        .handler(platform_handler)
        .text_response(http::StatusCode::OK, "OK", "text/plain")
        .register(router, &openapi);
    let _router = OperationBuilder::post(AXIS_PLATFORM_PATH)
        .operation_id("test_axis.platform")
        .platform_authenticated()
        .no_license_required()
        .exposed()
        .handler(platform_handler)
        .text_response(http::StatusCode::OK, "OK", "text/plain")
        .register(router, &openapi);
    let document = openapi
        .build_openapi(&OpenApiInfo {
            title: "axis".to_owned(),
            version: "1.0.0".to_owned(),
            description: None,
            servers: vec![],
        })
        .expect("build OpenAPI");
    let published = serde_json::to_vec(&document).expect("serialize OpenAPI");

    let registry = Arc::new(ProxyRegistry::new());
    ToolKitGatewayProvider::new(Arc::clone(&registry))
        .register_routes(
            &GearName::from("axis"),
            "axis-1",
            OpenApiSpec::SerializedJson(published.into()),
            &Endpoint::parse("http://axis:8080").unwrap(),
        )
        .await
        .expect("register discovered routes");

    assert_eq!(registry.requires_auth(&Method::GET, AXIS_PATH), Some(true));
    // Path-only proxying can forward the excluded platform POST via a tenant GET’s path;
    // the gear refuses it without the stripped token. Method-aware routing is outside T25.
    assert_eq!(registry.requires_auth(&Method::POST, AXIS_PATH), Some(true));
    // A path that is platform on every method is not routed at all.
    assert_eq!(
        registry.requires_auth(&Method::POST, AXIS_PLATFORM_PATH),
        None,
        "a platform route is not published as a proxied route"
    );

    // No default bearer requirement: discovered GET/HEAD routes must enforce their own auth.
    let policy = api_gateway::middleware::auth::GatewayRoutePolicy::new(
        Arc::new(std::collections::HashMap::new()),
        Arc::new(std::collections::HashMap::new()),
        false,
        Some(registry),
    );
    for method in [Method::GET, Method::HEAD] {
        assert_eq!(
            policy.resolve(&method, AXIS_PATH),
            api_gateway::middleware::auth::AuthRequirement::Required,
            "{method}"
        );
    }
}

/// `POST` platform, bound to the identity-keyed `rl_platform` zone.
const THROTTLED_PLATFORM_PATH: &str = "/tests/v1/api/throttled-platform";

pub struct TestThrottledPlatformGear;

impl RestApiCapability for TestThrottledPlatformGear {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> Result<Router> {
        Ok(OperationBuilder::post(THROTTLED_PLATFORM_PATH)
            .operation_id("test_throttled.platform")
            .platform_authenticated()
            .require_license_features::<License>([])
            .with_throttling(toolkit::api::ThrottlingSpec {
                rate_limit_zone: Some("rl_platform".to_owned()),
                require_security_context: true,
                ..Default::default()
            })
            .handler(context_free_handler)
            .text_response(http::StatusCode::OK, "OK", "text/plain")
            .register(router, openapi))
    }
}

#[tokio::test]
async fn platform_identity_throttling_with_auth_disabled() {
    // The platform plane still validates callers with `auth_disabled`, so an
    // identity zone keys on the validated caller after the platform gate.
    let mut config = axis_config(true);
    config["auth_disabled"] = json!(true);
    config["rate_limit_zones"] = json!({
        "rl_platform": {
            "rate_limit": "1/s",
            "burst_limit": 1,
            "key": { "type": "identity" },
            "max_keys": 10,
        }
    });
    let router = create_router_serving(config, &TestThrottledPlatformGear).await;
    let call = |token| {
        axis_call(
            router.clone(),
            Method::POST,
            THROTTLED_PLATFORM_PATH,
            None,
            token,
        )
    };

    // Refused by the gate before throttling, so they spend no budget.
    let (status, body, _) = call(None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert!(body.contains("MISSING_INTERNAL_TOKEN"), "{body}");
    let (status, body, _) = call(Some("forged")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    let (status, body, _) = call(Some(AXIS_INTERNAL_SECRET)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body, _) = call(Some(AXIS_INTERNAL_SECRET)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
}

/// As on an out-of-process listener: a bearer on an anonymous route is ignored,
/// valid or forged, and the handler gets the anonymous context.
#[tokio::test]
async fn a_bearer_on_an_anonymous_route_is_ignored_at_the_gateway() {
    for bearer in [None, Some(AXIS_BEARER), Some("forged")] {
        let router = create_axis_router(axis_config(true)).await;
        let (status, body, _) =
            axis_call(router, Method::GET, AXIS_PUBLIC_PATH, bearer, None).await;
        assert_eq!(
            (status, body.as_str()),
            (StatusCode::OK, "anonymous"),
            "bearer {bearer:?}"
        );
    }
}

/// A raw HTTP/1.1 GET with `headers`, returning the complete response.
async fn listener_response(endpoint: &str, path: &str, headers: &[(&str, &str)]) -> String {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    let uri: http::Uri = endpoint.parse().expect("advertised endpoint URI");
    let addr = uri.authority().expect("endpoint authority").as_str();
    let mut stream = tokio::net::TcpStream::connect(addr)
        .await
        .expect("connects");
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n");
    for (name, value) in headers {
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }
    request.push_str("Connection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    stream.read_to_end(&mut response).await.unwrap();
    String::from_utf8(response).expect("an HTTP response")
}

/// A raw HTTP/1.1 GET with `headers`, returning the status code.
async fn listener_status(endpoint: &str, path: &str, headers: &[(&str, &str)]) -> u16 {
    listener_response(endpoint, path, headers)
        .await
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .expect("a status line")
}

/// The application gateway starts once with its complete, prefixed surface.
/// A healthy listener already serves tenant, platform and `OpenAPI` routes.
#[tokio::test]
async fn the_gateway_starts_with_the_complete_prefixed_surface() {
    use toolkit::contracts::RunnableCapability as _;

    let mut config = axis_config(true);
    config["bind_addr"] = json!("127.0.0.1:0");
    config["prefix_path"] = json!("/cf");
    config["enable_docs"] = json!(true);
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn AuthNResolverApi>(Arc::new(mock_accepting_token(
        AXIS_BEARER,
        Uuid::new_v4(),
        Uuid::new_v4(),
    )));
    let ctx = GearCtx::new(
        "api-gateway",
        Uuid::new_v4(),
        Arc::new(TestConfigProvider {
            config: json!({ "api-gateway": { "config": config } }),
        }),
        hub,
        tokio_util::sync::CancellationToken::new(),
    );
    let gateway = api_gateway::ApiGateway::default();
    gateway.init(&ctx).await.unwrap();
    gateway.post_init(&ctx).await.unwrap();
    let health = Arc::new(toolkit::RestHealthcheckRegistry::new());
    let base = gateway
        .rest_prepare(&ctx, Router::new(), Arc::clone(&health))
        .unwrap();
    let routes = TestAxisGear
        .register_rest(&create_test_gear_ctx(), base, &gateway)
        .unwrap();
    let _router = gateway.rest_finalize(&ctx, routes, health).unwrap();
    assert!(
        gateway.bound_endpoint().is_none(),
        "no listener during init"
    );

    let gear = gateway.into_gear();
    gear.start(tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
    // `start` schedules the lifecycle task; the endpoint is published when
    // that task binds the socket, before it signals readiness.
    let endpoint = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some(endpoint) = gear.inner().bound_endpoint() {
                break endpoint;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("listener bound");
    let bearer = format!("Bearer {AXIS_BEARER}");
    let tenant = [("authorization", bearer.as_str())];
    let platform = [(AXIS_INTERNAL_HEADER, AXIS_INTERNAL_SECRET)];

    assert_eq!(listener_status(&endpoint, "/cf/healthz", &[]).await, 200);
    assert_eq!(listener_status(&endpoint, "/cf/readyz", &[]).await, 200);
    assert_eq!(
        listener_status(&endpoint, "/cf/openapi.json", &[]).await,
        200
    );
    assert_eq!(
        listener_status(&endpoint, &format!("/cf{AXIS_PATH}"), &tenant).await,
        200,
        "tenant routes are available on the first serving router"
    );
    assert_eq!(
        listener_status(&endpoint, &format!("/cf{AXIS_PLATFORM_PATH}"), &platform).await,
        200
    );
    assert_eq!(
        listener_status(&endpoint, &format!("/cf{AXIS_PATH}"), &[]).await,
        401,
        "the complete surface enforces authentication"
    );
    assert_eq!(listener_status(&endpoint, "/readyz", &[]).await, 404);

    gear.stop(tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
}

/// Platform calls work before `AuthN` init; tenant calls wait for the final router.
#[tokio::test]
async fn bootstrap_listener_serves_probes_and_platform_then_switches_to_tenant_routes() {
    use toolkit::contracts::RunnableCapability as _;
    let mut config = axis_config(true);
    config["bind_addr"] = json!("127.0.0.1:0");
    config["prefix_path"] = json!("/cf");
    let hub = Arc::new(ClientHub::new());
    let cancel = tokio_util::sync::CancellationToken::new();
    let ctx = GearCtx::new(
        "api-gateway",
        Uuid::new_v4(),
        Arc::new(TestConfigProvider {
            config: json!({"api-gateway": {"config": config}}),
        }),
        Arc::clone(&hub),
        cancel.clone(),
    );
    let checker = Arc::new(toolkit::DependencyChecker::new());
    checker.register_dep(toolkit::runtime::PREPARATION_GATE);
    let health = Arc::new(toolkit::RestHealthcheckRegistry::new());
    health.register(
        "readiness",
        Arc::new(toolkit::runtime::ReadinessHealthcheck::new(Arc::clone(
            &checker,
        ))),
    );
    let gateway = api_gateway::ApiGateway::default();
    let base = gateway
        .rest_bootstrap(&ctx, Arc::clone(&health), cancel.clone())
        .await
        .unwrap()
        .expect("the gateway binds before application init");
    let endpoint = gateway.bound_endpoint().expect("listener already bound");
    assert_eq!(listener_status(&endpoint, "/cf/healthz", &[]).await, 200);
    assert_eq!(listener_status(&endpoint, "/cf/readyz", &[]).await, 503);
    let routes = TestAxisGear
        .register_rest(&create_test_gear_ctx(), base, &gateway)
        .unwrap();
    let routes = OperationBuilder::get("/missing-system-object")
        .anonymous()
        .summary("A system handler returning not found")
        .handler(|| async { StatusCode::NOT_FOUND })
        .no_content_response(StatusCode::NOT_FOUND, "System object not found")
        .register(routes, &gateway);
    gateway
        .rest_finalize_bootstrap(&ctx, routes.clone(), Arc::clone(&health))
        .unwrap();
    let platform = [(AXIS_INTERNAL_HEADER, AXIS_INTERNAL_SECRET)];
    let pending = listener_response(&endpoint, "/cf/pending-application", &[]).await;
    assert!(pending.starts_with("HTTP/1.1 503"), "{pending}");
    assert!(
        pending
            .to_ascii_lowercase()
            .contains("\r\nretry-after: 1\r\n"),
        "{pending}"
    );
    assert!(pending.contains("application preparation has not completed"));
    assert_eq!(
        listener_status(&endpoint, "/cf/missing-system-object", &[]).await,
        404
    );
    assert_eq!(
        listener_status(&endpoint, &format!("/cf{AXIS_PLATFORM_PATH}"), &platform).await,
        200
    );
    assert_eq!(
        listener_status(&endpoint, &format!("/cf{AXIS_PLATFORM_PATH}"), &[]).await,
        401
    );
    assert_eq!(
        listener_status(&endpoint, &format!("/cf{AXIS_PATH}"), &[]).await,
        503
    );

    gateway.init(&ctx).await.unwrap();
    hub.register::<dyn AuthNResolverApi>(Arc::new(mock_accepting_token(
        AXIS_BEARER,
        Uuid::new_v4(),
        Uuid::new_v4(),
    )));
    gateway.post_init(&ctx).await.unwrap();
    let routes = OperationBuilder::get("/pending-application")
        .anonymous()
        .summary("An application route attached after preparation")
        .handler(public_handler)
        .json_response_with_schema::<TestResponse>(&gateway, StatusCode::OK, "Application ready")
        .register(routes, &gateway);
    drop(gateway.rest_finalize(&ctx, routes, health).unwrap());
    let gear = gateway.into_gear();
    gear.start(cancel.clone()).await.unwrap();
    checker.mark_resolved(toolkit::runtime::PREPARATION_GATE);
    let bearer = format!("Bearer {AXIS_BEARER}");
    assert_eq!(
        listener_status(&endpoint, "/cf/pending-application", &[]).await,
        200
    );
    assert_eq!(
        listener_status(&endpoint, "/cf/not-a-route", &[("authorization", &bearer)]).await,
        404
    );
    assert_eq!(
        listener_status(
            &endpoint,
            &format!("/cf{AXIS_PATH}"),
            &[("authorization", &bearer)]
        )
        .await,
        200
    );
    assert_eq!(
        listener_status(&endpoint, &format!("/cf{AXIS_PATH}"), &[]).await,
        401
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while listener_status(&endpoint, "/cf/readyz", &[]).await != 200 {
            // The framework caches health reports for two seconds.
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("readiness converges after the cached report expires");
    assert_eq!(gear.inner().bound_endpoint().as_ref(), Some(&endpoint));
    cancel.cancel();
    gear.stop(tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
}

/// A system-provided fallback takes precedence over the bootstrap starting response.
#[tokio::test]
async fn bootstrap_listener_preserves_a_custom_system_fallback() {
    let mut config = axis_config(true);
    config["bind_addr"] = json!("127.0.0.1:0");
    config["prefix_path"] = json!("/cf");
    config["require_auth_by_default"] = json!(false);
    let cancel = tokio_util::sync::CancellationToken::new();
    let ctx = GearCtx::new(
        "api-gateway",
        Uuid::new_v4(),
        Arc::new(TestConfigProvider {
            config: json!({"api-gateway": {"config": config}}),
        }),
        Arc::new(ClientHub::new()),
        cancel.clone(),
    );
    let health = Arc::new(toolkit::RestHealthcheckRegistry::new());
    let gateway = api_gateway::ApiGateway::default();
    let base = gateway
        .rest_bootstrap(&ctx, Arc::clone(&health), cancel)
        .await
        .unwrap()
        .unwrap();
    let routes = base.fallback(|| async { StatusCode::IM_A_TEAPOT });
    gateway
        .rest_finalize_bootstrap(&ctx, routes, health)
        .unwrap();
    let endpoint = gateway.bound_endpoint().unwrap();
    assert_eq!(
        listener_status(&endpoint, "/cf/system-fallback", &[]).await,
        418
    );
    gateway.rest_shutdown_bootstrap().await.unwrap();
}

/// Counts how often its layer is applied to a route.
#[derive(Clone)]
struct CountingLayer(Arc<std::sync::atomic::AtomicUsize>);

impl CountingLayer {
    fn applied(&self) -> usize {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl<S> tower::Layer<S> for CountingLayer {
    type Service = S;

    fn layer(&self, inner: S) -> S {
        self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        inner
    }
}

/// Publishing builds route layers once, rather than on every request.
#[tokio::test]
async fn bootstrap_listener_builds_each_published_router_once() {
    use toolkit::contracts::RunnableCapability as _;
    let mut config = axis_config(true);
    config["bind_addr"] = json!("127.0.0.1:0");
    config["prefix_path"] = json!("/cf");
    let hub = Arc::new(ClientHub::new());
    let cancel = tokio_util::sync::CancellationToken::new();
    let ctx = GearCtx::new(
        "api-gateway",
        Uuid::new_v4(),
        Arc::new(TestConfigProvider {
            config: json!({"api-gateway": {"config": config}}),
        }),
        Arc::clone(&hub),
        cancel.clone(),
    );
    let health = Arc::new(toolkit::RestHealthcheckRegistry::new());
    let gateway = api_gateway::ApiGateway::default();
    let base = gateway
        .rest_bootstrap(&ctx, Arc::clone(&health), cancel.clone())
        .await
        .unwrap()
        .expect("the gateway binds before application init");
    let endpoint = gateway.bound_endpoint().expect("listener already bound");
    let counter = CountingLayer(Arc::default());
    let routes = TestAxisGear
        .register_rest(&create_test_gear_ctx(), base, &gateway)
        .unwrap()
        .layer(counter.clone());

    // System stage.
    gateway
        .rest_finalize_bootstrap(&ctx, routes.clone(), Arc::clone(&health))
        .unwrap();
    let platform = [(AXIS_INTERNAL_HEADER, AXIS_INTERNAL_SECRET)];
    let platform_path = format!("/cf{AXIS_PLATFORM_PATH}");
    assert_eq!(
        listener_status(&endpoint, &platform_path, &platform).await,
        200
    );
    let built = counter.applied();
    assert!(built > 0, "the counting layer wraps the platform route");
    for _ in 0..3 {
        assert_eq!(
            listener_status(&endpoint, &platform_path, &platform).await,
            200
        );
    }
    assert_eq!(counter.applied(), built, "system stage: built per request");

    // Final stage.
    gateway.init(&ctx).await.unwrap();
    hub.register::<dyn AuthNResolverApi>(Arc::new(mock_accepting_token(
        AXIS_BEARER,
        Uuid::new_v4(),
        Uuid::new_v4(),
    )));
    gateway.post_init(&ctx).await.unwrap();
    drop(gateway.rest_finalize(&ctx, routes, health).unwrap());
    let gear = gateway.into_gear();
    gear.start(cancel.clone()).await.unwrap();
    let bearer = format!("Bearer {AXIS_BEARER}");
    let tenant = [("authorization", bearer.as_str())];
    let tenant_path = format!("/cf{AXIS_PATH}");
    assert_eq!(listener_status(&endpoint, &tenant_path, &tenant).await, 200);
    let built = counter.applied();
    for _ in 0..3 {
        assert_eq!(listener_status(&endpoint, &tenant_path, &tenant).await, 200);
    }
    assert_eq!(counter.applied(), built, "final stage: built per request");

    cancel.cancel();
    gear.stop(tokio_util::sync::CancellationToken::new())
        .await
        .unwrap();
}

// The credential from `x-api-key` on routes that declare it.

const KEY_HEADER: &str = "x-api-key";
/// `GET` accepts `x-api-key`, `PUT` is bearer-only, `POST` is platform.
const KEYED_PATH: &str = "/tests/v1/api/keyed";
/// `GET` accepts `x-api-key` on a parameterized template.
const KEYED_ITEM_PATH: &str = "/tests/v1/api/keyed-items/{id}";
/// `GET`, bearer-only: a literal sibling the template above would also match.
const KEYED_ITEM_SIBLING_PATH: &str = "/tests/v1/api/keyed-items/special";
/// `GET` accepts `x-api-key`, an explicitly declared `HEAD` is bearer-only.
const KEYED_HEAD_PATH: &str = "/tests/v1/api/keyed-head";
/// `GET` accepts `x-api-key`, and its handler answers a bare `404`.
const KEYED_MISSING_PATH: &str = "/tests/v1/api/keyed-missing";
/// `GET`, bearer-only.
const UNKEYED_PATH: &str = "/tests/v1/api/unkeyed";
/// `GET`, anonymous.
const KEYLESS_PUBLIC_PATH: &str = "/tests/v1/api/keyless-public";

/// Reports the credential the context carries and the credential headers that reached the
/// handler.
async fn credential_handler(
    Extension(ctx): Extension<SecurityContext>,
    headers: http::HeaderMap,
) -> String {
    let values = |name: &str| {
        headers
            .get_all(name)
            .iter()
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .collect::<Vec<_>>()
    };
    format!(
        "bearer={:?} authorization={:?} key={:?}",
        ctx.bearer_token().map(|b| b.expose_secret().to_owned()),
        values("authorization"),
        values(KEY_HEADER),
    )
}

pub struct TestKeyedGear;

impl RestApiCapability for TestKeyedGear {
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        mut router: Router,
        openapi: &dyn OpenApiRegistry,
    ) -> Result<Router> {
        for path in [KEYED_PATH, KEYED_ITEM_PATH, KEYED_HEAD_PATH] {
            router = OperationBuilder::get(path)
                .authenticated_accepting(CredentialHeader::XApiKey)
                .no_license_required()
                .handler(credential_handler)
                .text_response(http::StatusCode::OK, "OK", "text/plain")
                .register(router, openapi);
        }
        router = OperationBuilder::get(KEYED_MISSING_PATH)
            .authenticated_accepting(CredentialHeader::XApiKey)
            .no_license_required()
            .handler(|| async { StatusCode::NOT_FOUND })
            .text_response(http::StatusCode::OK, "OK", "text/plain")
            .register(router, openapi);
        for (method, path) in [
            (Method::GET, UNKEYED_PATH),
            (Method::GET, KEYED_ITEM_SIBLING_PATH),
            (Method::PUT, KEYED_PATH),
        ] {
            router = OperationBuilder::new(method, path)
                .authenticated()
                .no_license_required()
                .handler(credential_handler)
                .text_response(http::StatusCode::OK, "OK", "text/plain")
                .register(router, openapi);
        }
        // Declared only: axum answers HEAD with the GET handler above.
        let head = OperationBuilder::<_, _, ()>::new(Method::HEAD, KEYED_HEAD_PATH).authenticated();
        openapi.register_operation(head.spec());
        let router = OperationBuilder::post(KEYED_PATH)
            .platform_authenticated()
            .no_license_required()
            .handler(platform_handler)
            .text_response(http::StatusCode::OK, "OK", "text/plain")
            .register(router, openapi);
        Ok(OperationBuilder::get(KEYLESS_PUBLIC_PATH)
            .anonymous()
            .handler(credential_handler)
            .text_response(http::StatusCode::OK, "OK", "text/plain")
            .register(router, openapi))
    }
}

type RawHeader<'a> = (&'a str, &'a [u8]);
type KeyedCase<'a> = (MockAuthNResolver, &'a str, Vec<RawHeader<'a>>, StatusCode);

struct KeyedAnswer {
    status: StatusCode,
    body: String,
    challenges: Vec<String>,
    /// Tokens the resolver was asked to authenticate.
    resolved: Vec<String>,
}

/// `method uri` with `headers` against `router`, whose resolver is `mock`.
async fn keyed_send(
    router: Router,
    mock: &MockAuthNResolver,
    method: &Method,
    uri: &str,
    headers: &[RawHeader<'_>],
) -> KeyedAnswer {
    let mut builder = Request::builder().method(method.clone()).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, http::HeaderValue::from_bytes(value).unwrap());
    }
    let response = router
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .expect("Request failed");
    let status = response.status();
    let challenges = www_authenticate_all(&response)
        .into_iter()
        .map(str::to_owned)
        .collect();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    KeyedAnswer {
        status,
        body: String::from_utf8_lossy(&body).into_owned(),
        challenges,
        resolved: mock
            .authenticate_calls()
            .iter()
            .map(|call| call.bearer_token.expose_secret().to_owned())
            .collect(),
    }
}

/// `method path` of [`TestKeyedGear`] under `config`, with a resolver accepting only
/// [`AXIS_BEARER`].
async fn keyed_call(
    config: &serde_json::Value,
    method: &Method,
    path: &str,
    headers: &[RawHeader<'_>],
) -> KeyedAnswer {
    let mock = Arc::new(mock_accepting_token(
        AXIS_BEARER,
        Uuid::new_v4(),
        Uuid::new_v4(),
    ));
    let router = create_router_serving_with(config.clone(), &TestKeyedGear, mock.clone()).await;
    let prefix = config["prefix_path"].as_str().unwrap_or_default();
    keyed_send(router, &mock, method, &format!("{prefix}{path}"), headers).await
}

/// The authenticating configurations: both defaults for undeclared routes, and a prefix.
fn keyed_configs() -> Vec<serde_json::Value> {
    let mut by_default = axis_config(true);
    by_default["require_auth_by_default"] = json!(true);
    let mut prefixed = axis_config(true);
    prefixed["prefix_path"] = json!("/cf");
    vec![axis_config(true), by_default, prefixed]
}

fn auth_disabled_config() -> serde_json::Value {
    let mut config = axis_config(true);
    config["auth_disabled"] = json!(true);
    config
}

const INVALID_TOKEN_CHALLENGE: &str = r#"Bearer error="invalid_token""#;

#[track_caller]
fn assert_refused(answer: &KeyedAnswer, reason: &str, challenge: Option<&str>, case: &str) {
    assert_eq!(
        answer.status,
        StatusCode::UNAUTHORIZED,
        "{case}: {}",
        answer.body
    );
    assert!(answer.body.contains(reason), "{case}: {}", answer.body);
    assert_eq!(answer.challenges, Vec::from_iter(challenge), "{case}");
}

#[tokio::test]
async fn declared_route_authenticates_by_x_api_key_alone() {
    let key: &[RawHeader<'_>] = &[(KEY_HEADER, AXIS_BEARER.as_bytes())];
    // One ordinary bearer reaches the handler, and never the key's own header.
    let normalized =
        format!("bearer=Some({AXIS_BEARER:?}) authorization=[\"Bearer {AXIS_BEARER}\"] key=[]");
    for config in keyed_configs() {
        for path in [KEYED_PATH, "/tests/v1/api/keyed-items/42"] {
            let answer = keyed_call(&config, &Method::GET, path, key).await;
            assert_eq!(
                (answer.status, answer.body.as_str()),
                (StatusCode::OK, normalized.as_str()),
                "{config} {path}"
            );
            assert_eq!(answer.resolved, [AXIS_BEARER], "{config} {path}");

            // An undeclared HEAD answers as its GET.
            let head = keyed_call(&config, &Method::HEAD, path, key).await;
            assert_eq!(head.status, StatusCode::OK, "{config} HEAD {path}");
        }
        // The bearer still works, alone and beside an equal key.
        let bearer = format!("Bearer {AXIS_BEARER}");
        let alone: &[RawHeader<'_>] = &[("authorization", bearer.as_bytes())];
        let equal: &[RawHeader<'_>] = &[
            ("authorization", bearer.as_bytes()),
            (KEY_HEADER, AXIS_BEARER.as_bytes()),
        ];
        for headers in [alone, equal] {
            let answer = keyed_call(&config, &Method::GET, KEYED_PATH, headers).await;
            assert_eq!(
                (answer.status, answer.body.as_str()),
                (StatusCode::OK, normalized.as_str()),
                "{config}"
            );
        }
    }
}

#[tokio::test]
async fn undeclared_route_ignores_x_api_key() {
    let bearer = format!("Bearer {AXIS_BEARER}");
    for config in keyed_configs() {
        for (method, path) in [(Method::GET, UNKEYED_PATH), (Method::PUT, KEYED_PATH)] {
            for key in [AXIS_BEARER.as_bytes(), b"", b"two words", b"\xff"] {
                let answer = keyed_call(&config, &method, path, &[(KEY_HEADER, key)]).await;
                let case = format!("{config} {method} {path} {key:?}");
                let challenge = Some(r#"Bearer realm="api""#);
                assert_refused(&answer, "MISSING_BEARER", challenge, &case);
                assert!(answer.resolved.is_empty(), "{case}");
            }
            // Beside a bearer it is an ordinary header: no conflict, handed on as sent.
            let headers: &[RawHeader<'_>] = &[
                ("authorization", bearer.as_bytes()),
                (KEY_HEADER, b"for-the-handler"),
            ];
            let answer = keyed_call(&config, &method, path, headers).await;
            assert_eq!(answer.status, StatusCode::OK, "{method} {path}");
            assert!(
                answer.body.ends_with(r#"key=["for-the-handler"]"#),
                "{method} {path}: {}",
                answer.body
            );
        }
    }
}

#[tokio::test]
async fn credential_header_does_not_leak_to_sibling_templates() {
    let key: &[RawHeader<'_>] = &[(KEY_HEADER, AXIS_BEARER.as_bytes())];
    for config in keyed_configs() {
        for (method, path) in [
            // `/keyed-items/{id}` accepts the key and also matches this path.
            (Method::GET, KEYED_ITEM_SIBLING_PATH),
            (Method::HEAD, KEYED_ITEM_SIBLING_PATH),
            // Its GET accepts the key.
            (Method::HEAD, KEYED_HEAD_PATH),
        ] {
            let answer = keyed_call(&config, &method, path, key).await;
            let case = format!("{config} {method} {path}");
            assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "{case}");
            assert!(answer.resolved.is_empty(), "{case}");
        }
        let answer = keyed_call(&config, &Method::GET, KEYED_HEAD_PATH, key).await;
        assert_eq!(answer.status, StatusCode::OK, "{config}: {}", answer.body);
    }
}

#[tokio::test]
async fn public_route_ignores_x_api_key() {
    let mut configs = keyed_configs();
    configs.push(auth_disabled_config());
    for config in configs {
        for key in [AXIS_BEARER.as_bytes(), b"", b"two words", b"\xff"] {
            let headers: &[RawHeader<'_>] = &[
                ("authorization", b"Bearer forged"),
                (KEY_HEADER, key),
                (KEY_HEADER, b"second"),
            ];
            let answer = keyed_call(&config, &Method::GET, KEYLESS_PUBLIC_PATH, headers).await;
            assert_eq!(answer.status, StatusCode::OK, "{config} {key:?}");
            assert!(
                answer.body.contains(r#""second"]"#),
                "the header reaches the handler as sent: {}",
                answer.body
            );
            assert!(answer.resolved.is_empty(), "{config} {key:?}");
        }
    }
}

#[tokio::test]
async fn platform_route_ignores_x_api_key() {
    let mut configs = keyed_configs();
    configs.push(auth_disabled_config());
    for config in configs {
        // Alone it admits nobody, and beside the internal token it changes nothing.
        let key = (KEY_HEADER, AXIS_BEARER.as_bytes());
        let alone = keyed_call(&config, &Method::POST, KEYED_PATH, &[key]).await;
        assert_refused(&alone, "MISSING_INTERNAL_TOKEN", None, &config.to_string());
        let token = (AXIS_INTERNAL_HEADER, AXIS_INTERNAL_SECRET.as_bytes());
        let both = keyed_call(&config, &Method::POST, KEYED_PATH, &[key, token]).await;
        assert_eq!(both.status, StatusCode::OK, "{config}: {}", both.body);
        assert!(alone.resolved.is_empty() && both.resolved.is_empty());
    }
}

#[tokio::test]
async fn declared_route_fails_closed() {
    let invalid = Some(INVALID_TOKEN_CHALLENGE);
    for config in keyed_configs() {
        let missing = keyed_call(&config, &Method::GET, KEYED_PATH, &[]).await;
        let no_credentials = Some(r#"Bearer realm="api""#);
        assert_refused(&missing, "MISSING_BEARER", no_credentials, "missing");
        assert!(missing.resolved.is_empty());

        let key = AXIS_BEARER.as_bytes();
        let refused: [&[&[u8]]; 7] = [
            &[b""],
            &[b"   "],
            &[b"two words"],
            &[b"tab\tinside"],
            &[b"Bearer valid-test-token"],
            &[b"n\xf6n-ascii"],
            &[key, key],
        ];
        for values in refused {
            let headers: Vec<_> = values.iter().map(|value| (KEY_HEADER, *value)).collect();
            let answer = keyed_call(&config, &Method::GET, KEYED_PATH, &headers).await;
            let case = format!("{config} {values:?}");
            assert_refused(&answer, "INVALID_CREDENTIAL", invalid, &case);
            assert!(answer.resolved.is_empty(), "{case}");
        }

        // A malformed key is refused beside a good bearer too: no fallback to it.
        let bearer = format!("Bearer {AXIS_BEARER}");
        let headers: &[RawHeader<'_>] = &[("authorization", bearer.as_bytes()), (KEY_HEADER, b"")];
        let answer = keyed_call(&config, &Method::GET, KEYED_PATH, headers).await;
        assert_refused(&answer, "INVALID_CREDENTIAL", invalid, "beside a bearer");
        assert!(answer.resolved.is_empty());

        // A key the resolver rejects, of any size, is checked once.
        let oversized = "k".repeat(16 * 1024);
        for key in ["forged", oversized.as_str()] {
            let headers: &[RawHeader<'_>] = &[(KEY_HEADER, key.as_bytes())];
            let answer = keyed_call(&config, &Method::GET, KEYED_PATH, headers).await;
            assert_refused(&answer, "AUTHN_FAILED", invalid, &config.to_string());
            assert_eq!(answer.resolved, [key]);
        }
    }
}

#[tokio::test]
async fn conflicting_credentials_refused() {
    let bearer = format!("Bearer {AXIS_BEARER}");
    let good = bearer.as_bytes();
    let mut configs = keyed_configs();
    configs.push(auth_disabled_config());
    for config in configs {
        // Whichever of the two would pass alone, neither is tried.
        let cases: [(&[&[u8]], &str); 7] = [
            (&[good], "other-key"),
            (&[b"Bearer forged"], AXIS_BEARER),
            (&[b"Bearer forged"], "other-key"),
            (&[b"Basic dXNlcjpwYXNz"], AXIS_BEARER),
            (&[b"Bearer "], AXIS_BEARER),
            (&[b""], AXIS_BEARER),
            (&[good, good], AXIS_BEARER),
        ];
        for (authorizations, key) in cases {
            let mut headers: Vec<RawHeader<'_>> = authorizations
                .iter()
                .map(|value| ("authorization", *value))
                .collect();
            headers.push((KEY_HEADER, key.as_bytes()));
            let answer = keyed_call(&config, &Method::GET, KEYED_PATH, &headers).await;
            let case = format!("{config} {authorizations:?} {key}");
            let challenge = Some(INVALID_TOKEN_CHALLENGE);
            assert_refused(&answer, "CONFLICTING_CREDENTIALS", challenge, &case);
            assert!(answer.resolved.is_empty(), "{case}");
        }
    }
}

#[tokio::test]
async fn x_api_key_with_auth_disabled_is_normalized_and_never_authenticated() {
    let config = auth_disabled_config();
    let answer = keyed_call(&config, &Method::GET, KEYED_PATH, &[(KEY_HEADER, b"any")]).await;
    assert_eq!(
        (answer.status, answer.body.as_str()),
        (
            StatusCode::OK,
            r#"bearer=None authorization=["Bearer any"] key=[]"#
        )
    );
    assert!(answer.resolved.is_empty());
    let none = keyed_call(&config, &Method::GET, KEYED_PATH, &[]).await;
    assert_eq!(none.status, StatusCode::OK, "{}", none.body);
}

#[tokio::test]
async fn x_api_key_beside_an_internal_token_is_mixed_credentials() {
    let mut configs = keyed_configs();
    configs.push(auth_disabled_config());
    for config in configs {
        for token in [AXIS_INTERNAL_SECRET, "forged"] {
            // The form of the key and a bearer beside it do not matter.
            let key = (KEY_HEADER, AXIS_BEARER.as_bytes());
            let credentials: [&[RawHeader<'_>]; 4] = [
                &[key],
                &[(KEY_HEADER, b"")],
                &[key, key],
                &[key, ("authorization", b"Bearer other")],
            ];
            for credential in credentials {
                let mut headers = credential.to_vec();
                headers.push((AXIS_INTERNAL_HEADER, token.as_bytes()));
                let answer = keyed_call(&config, &Method::GET, KEYED_PATH, &headers).await;
                let case = format!("{config} {credential:?}");
                assert_refused(&answer, "MIXED_CREDENTIALS", None, &case);
                assert!(answer.resolved.is_empty(), "{case}");
            }
        }
    }
}

/// Every string a subscriber can see: names and field values of all spans and events.
#[derive(Clone, Default)]
struct RecordEverything(Arc<std::sync::Mutex<String>>);

impl tracing::field::Visit for RecordEverything {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        let line = format!("{field}={value:?}\n");
        self.0.lock().unwrap().push_str(&line);
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RecordEverything {
    fn on_new_span(
        &self,
        attrs: &tracing::span::Attributes<'_>,
        _id: &tracing::span::Id,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        attrs.record(&mut self.clone());
    }

    fn on_record(
        &self,
        _span: &tracing::span::Id,
        values: &tracing::span::Record<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        values.record(&mut self.clone());
    }

    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        event.record(&mut self.clone());
    }
}

/// The key stays out of logs, spans (at every level) and problem bodies, whatever the
/// outcome.
#[tokio::test]
async fn x_api_key_never_logged() {
    use tracing_subscriber::layer::SubscriberExt as _;

    // A second registered dispatcher makes callsite interest shared across test threads;
    // see `keep_interest_shared` in `access_log_tests.rs`.
    let _shared = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
    let recorded = RecordEverything::default();
    let subscriber = tracing_subscriber::registry().with(recorded.clone());
    let _guard = tracing::subscriber::set_default(subscriber);

    let key = "sk-never-log-this";
    let spaced = format!("{key} {key}");
    let header = (KEY_HEADER, key.as_bytes());
    let bearer = |value: &'static [u8]| ("authorization", value);
    let accepted = || mock_accepting_token("sk-never-log-this", Uuid::new_v4(), Uuid::new_v4());
    let rejecting = || mock_accepting_token("another", Uuid::new_v4(), Uuid::new_v4());
    let failing = || mock_returning_error(|| CanonicalError::internal("down").create());
    let unavailable = || mock_returning_error(|| CanonicalError::service_unavailable().create());
    let cases: Vec<KeyedCase<'_>> = vec![
        (accepted(), KEYED_PATH, vec![header], StatusCode::OK),
        (
            accepted(),
            KEYED_PATH,
            vec![header, header],
            StatusCode::UNAUTHORIZED,
        ),
        (
            accepted(),
            KEYED_PATH,
            vec![(KEY_HEADER, spaced.as_bytes())],
            StatusCode::UNAUTHORIZED,
        ),
        (
            accepted(),
            KEYED_PATH,
            vec![header, bearer(b"Bearer other")],
            StatusCode::UNAUTHORIZED,
        ),
        (
            accepted(),
            KEYED_PATH,
            vec![
                header,
                (AXIS_INTERNAL_HEADER, AXIS_INTERNAL_SECRET.as_bytes()),
            ],
            StatusCode::UNAUTHORIZED,
        ),
        (
            rejecting(),
            KEYED_PATH,
            vec![header],
            StatusCode::UNAUTHORIZED,
        ),
        (
            failing(),
            KEYED_PATH,
            vec![header],
            StatusCode::INTERNAL_SERVER_ERROR,
        ),
        (
            unavailable(),
            KEYED_PATH,
            vec![header],
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            accepted(),
            UNKEYED_PATH,
            vec![header],
            StatusCode::UNAUTHORIZED,
        ),
    ];
    for (mock, path, headers, want) in cases {
        let mock = Arc::new(mock);
        let router =
            create_router_serving_with(axis_config(true), &TestKeyedGear, mock.clone()).await;
        let answer = keyed_send(router, &mock, &Method::GET, path, &headers).await;
        assert_eq!(answer.status, want, "{path}: {}", answer.body);
        if want != StatusCode::OK {
            assert!(!answer.body.contains(key), "{path}: {}", answer.body);
        }
    }

    let recorded = recorded.0.lock().unwrap().clone();
    for expected in [
        "malformed credential header",
        "conflicting credentials",
        "authentication succeeded",
        "http.target",
    ] {
        assert!(recorded.contains(expected), "not captured: {expected}");
    }
    assert!(!recorded.contains(key), "{recorded}");
}

/// The gateway's layers over a local route and the reverse proxy, with `registry` pinning a
/// selection on every request as the timeout layer does.
fn proxying_router(
    registry: &Arc<toolkit_gateway::ProxyRegistry>,
    mock: Arc<MockAuthNResolver>,
) -> Router {
    use api_gateway::middleware::{auth, request_timeout};

    let policy = auth::build_route_policy(
        &api_gateway::ApiGatewayConfig::default(),
        [(
            Method::GET,
            UNKEYED_PATH.to_owned(),
            toolkit::api::RouteAuth::Authenticated,
        )],
        Some(Arc::clone(registry)),
    )
    .expect("route policy")
    .with_credential_headers([(Method::GET, UNKEYED_PATH.to_owned(), None)]);
    let timeout = std::time::Duration::from_secs(5);
    let client = toolkit_http::HttpClient::new().expect("client");
    Router::new()
        .route(UNKEYED_PATH, axum::routing::get(credential_handler))
        .fallback(toolkit_gateway::proxy_fallback)
        .with_state(toolkit_gateway::Forwarder::new(
            Arc::clone(registry),
            client,
        ))
        .layer(axum::middleware::from_fn_with_state(
            auth::AuthState {
                authn_client: mock,
                route_policy: policy.clone(),
            },
            auth::authn_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            policy,
            auth::route_plane_middleware,
        ))
        .layer(axum::middleware::from_fn_with_state(
            request_timeout::build_request_timeout_state(
                &[],
                timeout,
                None,
                Some(Arc::clone(registry)),
            ),
            request_timeout::request_timeout_middleware,
        ))
}

/// An out-of-process gear serving [`credential_handler`]'s report of what reached it, and a
/// registry that learned `declare`'s routes from the gear's own `OpenAPI` document.
async fn discovered_gear(
    declare: impl FnOnce(&dyn OpenApiRegistry),
) -> Arc<toolkit_gateway::ProxyRegistry> {
    use toolkit::api::{OpenApiInfo, OpenApiRegistryImpl};
    use toolkit_gateway::{
        Endpoint, GatewayProvider, GearName, OpenApiSpec, ToolKitGatewayProvider,
    };

    let upstream = Router::new()
        .fallback(credential_handler)
        .layer(Extension(SecurityContext::anonymous()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, upstream).await });

    let openapi = OpenApiRegistryImpl::new();
    declare(&openapi);
    let document = openapi.build_openapi(&OpenApiInfo::default()).unwrap();
    let registry = Arc::new(toolkit_gateway::ProxyRegistry::new());
    ToolKitGatewayProvider::new(Arc::clone(&registry))
        .register_routes(
            &GearName::from("keyed"),
            "keyed-1",
            OpenApiSpec::SerializedJson(serde_json::to_vec(&document).unwrap().into()),
            &Endpoint::parse(&endpoint).unwrap(),
        )
        .await
        .expect("register discovered routes");
    registry
}

#[tokio::test]
async fn proxied_route_accepts_x_api_key_only_when_its_document_declares_it() {
    let registry = discovered_gear(|openapi| {
        for (method, path) in [
            (Method::GET, KEYED_PATH),
            (Method::GET, KEYED_ITEM_PATH),
            (Method::GET, KEYED_HEAD_PATH),
        ] {
            let operation = OperationBuilder::<_, _, ()>::new(method, path)
                .exposed()
                .authenticated_accepting(CredentialHeader::XApiKey);
            openapi.register_operation(operation.spec());
        }
        for (method, path) in [
            (Method::GET, KEYED_ITEM_SIBLING_PATH),
            (Method::GET, "/tests/v1/api/other"),
            (Method::HEAD, KEYED_HEAD_PATH),
        ] {
            let operation = OperationBuilder::<_, _, ()>::new(method, path)
                .exposed()
                .authenticated();
            openapi.register_operation(operation.spec());
        }
        let public = OperationBuilder::<_, _, ()>::get(KEYLESS_PUBLIC_PATH)
            .exposed()
            .anonymous();
        openapi.register_operation(public.spec());
    })
    .await;
    let call = |method: Method, path: &'static str| {
        let mock = Arc::new(mock_accepting_token(
            AXIS_BEARER,
            Uuid::new_v4(),
            Uuid::new_v4(),
        ));
        let router = proxying_router(&registry, mock.clone());
        async move {
            let headers: &[RawHeader<'_>] = &[(KEY_HEADER, AXIS_BEARER.as_bytes())];
            keyed_send(router, &mock, &method, path, headers).await
        }
    };

    for path in [KEYED_PATH, KEYED_HEAD_PATH, "/tests/v1/api/keyed-items/42"] {
        let answer = call(Method::GET, path).await;
        assert_eq!(
            (answer.status, answer.body.as_str()),
            (
                StatusCode::OK,
                r#"bearer=None authorization=["Bearer valid-test-token"] key=[]"#
            ),
            "the upstream sees one bearer and no key: {path}"
        );
    }
    let head = call(Method::HEAD, KEYED_HEAD_PATH).await;
    assert_eq!(
        head.status,
        StatusCode::UNAUTHORIZED,
        "an explicit HEAD is bearer-only"
    );
    assert!(head.resolved.is_empty());
    for (method, path) in [
        (Method::GET, KEYED_ITEM_SIBLING_PATH),
        (Method::GET, "/tests/v1/api/other"),
        (Method::POST, KEYED_PATH),
        (Method::GET, "/tests/v1/api/unknown"),
    ] {
        let answer = call(method.clone(), path).await;
        assert_refused(
            &answer,
            "MISSING_BEARER",
            Some(r#"Bearer realm="api""#),
            &format!("{method} {path}"),
        );
        assert!(answer.resolved.is_empty(), "{method} {path}");
    }
    let public = call(Method::GET, KEYLESS_PUBLIC_PATH).await;
    assert_eq!(public.status, StatusCode::OK, "{}", public.body);
    assert!(public.resolved.is_empty());
}

#[tokio::test]
async fn proxy_declaration_does_not_apply_to_local_route() {
    // The gear's document claims a path the gateway serves itself, with the key.
    let registry = discovered_gear(|openapi| {
        let operation = OperationBuilder::<_, _, ()>::get(UNKEYED_PATH)
            .exposed()
            .authenticated_accepting(CredentialHeader::XApiKey);
        openapi.register_operation(operation.spec());
    })
    .await;
    assert_eq!(
        registry
            .select_request(&Method::GET, UNKEYED_PATH)
            .credential_header(),
        Some(CredentialHeader::XApiKey),
        "the proxy table does carry the declaration"
    );
    let mock = Arc::new(mock_accepting_token(
        AXIS_BEARER,
        Uuid::new_v4(),
        Uuid::new_v4(),
    ));
    let headers: &[RawHeader<'_>] = &[(KEY_HEADER, AXIS_BEARER.as_bytes())];
    let answer = keyed_send(
        proxying_router(&registry, mock.clone()),
        &mock,
        &Method::GET,
        UNKEYED_PATH,
        headers,
    )
    .await;
    assert_refused(
        &answer,
        "MISSING_BEARER",
        Some(r#"Bearer realm="api""#),
        "local route",
    );
    assert!(answer.resolved.is_empty());
}

/// A shared cache does not store the answer to a request with `Authorization` (RFC 9111
/// section 3.5). It does not know `x-api-key`, so the answer itself has to say it.
#[tokio::test]
async fn an_answer_to_x_api_key_is_kept_from_shared_caches() {
    let bearer = format!("Bearer {AXIS_BEARER}");
    let key = (KEY_HEADER, AXIS_BEARER);
    let bearer = ("authorization", bearer.as_str());
    let (ok, missing) = (StatusCode::OK, StatusCode::NOT_FOUND);
    for (method, path, (header, value), status, expected) in [
        (Method::GET, KEYED_PATH, key, ok, Some("private")),
        (Method::HEAD, KEYED_PATH, key, ok, Some("private")),
        (Method::GET, KEYED_PATH, bearer, ok, None),
        // The gateway replaces a bare error with a problem document.
        (
            Method::GET,
            KEYED_MISSING_PATH,
            key,
            missing,
            Some("private"),
        ),
        (Method::GET, KEYED_MISSING_PATH, bearer, missing, None),
    ] {
        let mock = Arc::new(mock_accepting_token(
            AXIS_BEARER,
            Uuid::new_v4(),
            Uuid::new_v4(),
        ));
        let router = create_router_serving_with(axis_config(true), &TestKeyedGear, mock).await;
        let request = Request::builder()
            .method(method.clone())
            .uri(path)
            .header(header, value)
            .body(Body::empty())
            .unwrap();
        let response = router.oneshot(request).await.unwrap();
        assert_eq!(response.status(), status, "{method} {path} {header}");
        let cache_control = response
            .headers()
            .get(http::header::CACHE_CONTROL)
            .map(|value| value.to_str().unwrap());
        assert_eq!(cache_control, expected, "{method} {path} {header}");
    }
}
