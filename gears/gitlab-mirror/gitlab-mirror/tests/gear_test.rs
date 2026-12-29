#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use axum::{Extension, Router};
use gitlab_mirror::GitlabMirrorGear;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::api::OpenApiRegistryImpl;
use toolkit::contracts::RunnableCapability;
use toolkit::lifecycle::WithLifecycle;
use toolkit::{ClientHub, ConfigProvider, Gear, GearCtx, HealthcheckStatus, RestApiCapability};
use toolkit_security::SecurityContext;
use tower::ServiceExt;
use uuid::Uuid;

struct StaticConfig {
    section: Option<Value>,
}

impl ConfigProvider for StaticConfig {
    fn get_gear_config(&self, gear_name: &str) -> Option<&Value> {
        (gear_name == GitlabMirrorGear::MODULE_NAME)
            .then_some(self.section.as_ref())
            .flatten()
    }
}

fn gear_ctx(section: Option<Value>) -> GearCtx {
    GearCtx::new(
        GitlabMirrorGear::MODULE_NAME,
        Uuid::from_u128(1),
        Arc::new(StaticConfig { section }),
        Arc::new(ClientHub::new()),
        CancellationToken::new(),
    )
}

fn caller() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::from_u128(2))
        .subject_tenant_id(Uuid::from_u128(3))
        .build()
        .unwrap()
}

async fn router(section: Option<Value>) -> Router {
    let gear = GitlabMirrorGear::default();
    let ctx = gear_ctx(section);
    gear.init(&ctx).await.unwrap();
    gear.register_rest(&ctx, Router::new(), &OpenApiRegistryImpl::new())
        .unwrap()
        .layer(Extension(caller()))
}

async fn get(router: Router, uri: &str) -> Response {
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    router.oneshot(request).await.unwrap()
}

async fn body_json(response: Response) -> Value {
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn health_returns_the_gear_name_and_version() {
    let response = get(router(None).await, "/gitlab-mirror/v1/health").await;

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        body_json(response).await,
        json!({ "gear": "gitlab-mirror", "version": env!("CARGO_PKG_VERSION") })
    );
}

#[tokio::test]
async fn an_unknown_connection_returns_a_404_problem() {
    let response = get(router(None).await, "/gitlab-mirror/v1/connections/work").await;

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "application/problem+json"
    );
    let problem = body_json(response).await;
    assert_eq!(problem["status"], 404);
    assert_eq!(problem["detail"], "Connection 'work' was not found");
    assert_eq!(problem["context"]["resource_name"], "work");
}

#[tokio::test]
async fn no_route_is_served_when_rest_is_turned_off() {
    let section = json!({ "config": { "rest": { "enabled": false } } });

    let response = get(router(Some(section)).await, "/gitlab-mirror/v1/health").await;

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_gear_is_healthy_only_between_start_and_stop() {
    let gear = Arc::new(GitlabMirrorGear::default());
    let ctx = gear_ctx(None);
    gear.init(&ctx).await.unwrap();
    let healthcheck = gear.healthcheck(&ctx).unwrap();
    let lifecycle = WithLifecycle::from_arc(Arc::clone(&gear));
    assert_eq!(
        healthcheck.check().await.status,
        HealthcheckStatus::Unhealthy
    );

    lifecycle.start(CancellationToken::new()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while healthcheck.check().await.status != HealthcheckStatus::Healthy {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the gear must become healthy after start");

    lifecycle.stop(CancellationToken::new()).await.unwrap();
    assert_eq!(
        healthcheck.check().await.status,
        HealthcheckStatus::Unhealthy
    );
}
