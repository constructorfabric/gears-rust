#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use credstore_sdk::CredStoreClientV2;
use credstore_sdk::test_util::MockCredStoreClient;
use github_mirror::GithubMirrorGear;
use github_mirror::domain::error::DomainError;
use github_mirror::domain::ports::github::RateLimitQuota;
use github_mirror::domain::service::{CredentialRef, Service};
use httpmock::MockServer;
use toolkit::api::OpenApiRegistryImpl;
use toolkit::{ClientHub, Gear, RestApiCapability};
use toolkit_security::SecurityContext;
use tower::ServiceExt;

#[tokio::test]
async fn init_then_register_rest_serves_health_without_the_upstream_url() {
    let gear = GithubMirrorGear::default();
    let ctx = common::gear_ctx(
        Arc::new(ClientHub::new()),
        Some(serde_json::json!({
            "config": { "api_base_url": "https://ghe.corp/api/v3" }
        })),
    )
    .await;

    gear.init(&ctx).await.expect("init must succeed");

    let openapi = OpenApiRegistryImpl::new();
    let router = gear
        .register_rest(&ctx, Router::new(), &openapi)
        .expect("register_rest must succeed after init");

    let request = Request::builder()
        .uri("/github-mirror/v1/health")
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(request).await.unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(json["gear"], "github-mirror");
    assert!(json.get("api_base_url").is_none());
}

#[tokio::test]
async fn init_without_config_section_uses_defaults() {
    let gear = GithubMirrorGear::default();
    let ctx = common::gear_ctx(Arc::new(ClientHub::new()), None).await;

    let result = gear.init(&ctx).await;

    assert!(result.is_ok());
}

#[tokio::test]
async fn second_init_fails_with_already_initialized() {
    let gear = GithubMirrorGear::default();
    let ctx = common::gear_ctx(Arc::new(ClientHub::new()), None).await;

    gear.init(&ctx).await.expect("first init must succeed");
    let second = gear.init(&ctx).await;

    let message = second.expect_err("second init must fail").to_string();
    assert!(message.contains("already initialized"));
}

#[tokio::test]
async fn register_rest_before_init_fails() {
    let gear = GithubMirrorGear::default();
    let ctx = common::gear_ctx(Arc::new(ClientHub::new()), None).await;

    let openapi = OpenApiRegistryImpl::new();
    let result = gear.register_rest(&ctx, Router::new(), &openapi);

    let message = result
        .expect_err("register_rest before init must fail")
        .to_string();
    assert!(message.contains("Service not initialized"));
}

fn base_url_config(api_base_url: &str) -> serde_json::Value {
    serde_json::json!({
        "config": { "api_base_url": api_base_url }
    })
}

fn credential(caller: &SecurityContext) -> CredentialRef {
    CredentialRef {
        tenant_id: caller.subject_tenant_id(),
        key: "github-token".to_owned(),
    }
}

fn hub_with(credstore: MockCredStoreClient) -> Arc<ClientHub> {
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn CredStoreClientV2>(Arc::new(credstore));
    hub
}

async fn first_github_request(
    credstore: MockCredStoreClient,
    server: &MockServer,
) -> Result<Vec<RateLimitQuota>, DomainError> {
    let gear = GithubMirrorGear::default();
    let hub = hub_with(credstore);
    let ctx = common::gear_ctx(Arc::clone(&hub), Some(base_url_config(&server.base_url()))).await;
    gear.init(&ctx).await.expect("init must succeed");
    let service = hub.get::<Service>().expect("init registers the service");
    let caller = common::caller();
    service.rate_limit(&caller, Some(credential(&caller))).await
}

fn rate_limit_body() -> serde_json::Value {
    serde_json::json!({
        "resources": {
            "core": {"limit": 5000, "used": 1, "remaining": 4999, "reset": 1_700_003_600}
        }
    })
}

#[tokio::test]
async fn the_first_github_request_reads_the_token_from_the_credential_store() {
    let server = MockServer::start_async().await;
    let rate_limit = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/rate_limit")
                .header("authorization", "Bearer ghp_from_credstore");
            then.status(200).json_body(rate_limit_body());
        })
        .await;
    let credstore = MockCredStoreClient::with_secrets(vec![(
        "github-token".to_owned(),
        "ghp_from_credstore".to_owned(),
    )]);

    first_github_request(credstore, &server)
        .await
        .expect("the request must carry the token from the credential store");
    rate_limit.assert_async().await;
}

#[tokio::test]
async fn the_first_github_request_fails_when_the_named_secret_is_missing() {
    let server = MockServer::start_async().await;

    let message = first_github_request(MockCredStoreClient::empty(), &server)
        .await
        .expect_err("a named secret that is not there must fail the request")
        .to_string();
    assert!(message.contains("github-token"), "{message}");
}

#[tokio::test]
async fn the_first_github_request_fails_when_the_credential_store_cannot_be_read() {
    let server = MockServer::start_async().await;

    let message = first_github_request(MockCredStoreClient::always_failing(), &server)
        .await
        .expect_err("a failing credential store must fail the request")
        .to_string();
    assert!(message.contains("credential store"), "{message}");
}

#[tokio::test]
async fn a_request_with_a_secret_fails_when_no_credential_store_is_there() {
    let gear = GithubMirrorGear::default();
    let hub = Arc::new(ClientHub::new());
    let ctx = common::gear_ctx(Arc::clone(&hub), None).await;
    gear.init(&ctx).await.expect("init must succeed");
    let service = hub.get::<Service>().expect("init registers the service");
    let caller = common::caller();

    let message = service
        .rate_limit(&caller, Some(credential(&caller)))
        .await
        .expect_err("a secret without a credential store must fail the request")
        .to_string();
    assert!(message.contains("credential store"), "{message}");
}

#[tokio::test]
async fn an_empty_token_secret_fails_the_request() {
    let server = MockServer::start_async().await;
    let credstore =
        MockCredStoreClient::with_secrets(vec![("github-token".to_owned(), String::new())]);

    let message = first_github_request(credstore, &server)
        .await
        .expect_err("an empty secret holds no token, so the request must fail")
        .to_string();
    assert!(message.contains("github-token"), "{message}");
}

#[tokio::test]
async fn with_rest_off_no_route_is_registered_and_the_sdk_still_serves() {
    let hub = Arc::new(ClientHub::new());
    let gear = GithubMirrorGear::default();
    let ctx = common::gear_ctx(
        Arc::clone(&hub),
        Some(serde_json::json!({ "config": { "rest": { "enabled": false } } })),
    )
    .await;
    gear.init(&ctx).await.expect("init must succeed");

    let openapi = OpenApiRegistryImpl::new();
    let router = gear
        .register_rest(&ctx, Router::new(), &openapi)
        .expect("register_rest must succeed with REST off");

    for uri in [
        "/github-mirror/v1/health",
        "/github-mirror/v1/repos",
        "/repos/rust-lang/rust",
        "/user/repos",
    ] {
        let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
        let response = router.clone().oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "{uri} must not be served with REST off"
        );
    }
    assert!(
        openapi.operation_specs.is_empty(),
        "no operation may be published with REST off"
    );

    let client = hub
        .get::<dyn github_mirror_sdk::GithubMirrorClientV1>()
        .expect("the SDK client must still be registered");
    let status = client
        .status(&common::caller())
        .await
        .expect("the SDK must still serve");
    assert_eq!(status.gear, "github-mirror");
    let repos = client
        .list_repos(&common::caller(), toolkit_odata::ODataQuery::default())
        .await
        .expect("the SDK must still read the mirror");
    assert!(repos.items.is_empty());
}
