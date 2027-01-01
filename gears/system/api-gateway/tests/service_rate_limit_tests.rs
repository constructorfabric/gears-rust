#![allow(clippy::unwrap_used, clippy::expect_used)]

//! One rate-limit budget for an operation reachable over REST and in process.
//!
//! The test gear takes a zone from the `ServiceRateLimits` the gateway publishes
//! and charges it in its service, which both the REST handler and the in-process
//! caller use. The REST side goes through the finalized gateway router,
//! authentication included.

use std::sync::Arc;

use anyhow::Result;
use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{AuthNResolverApi, RejectionReason, WireSecurityContext};
use axum::{
    Extension, Router,
    body::Body,
    http::{Request, StatusCode, header},
};
use serde_json::json;
use toolkit::{
    ClientHub, Gear,
    api::{OperationBuilder, ThrottlingSpec},
    config::ConfigProvider,
    context::GearCtx,
    contracts::ApiGatewayCapability,
};
use toolkit_canonical_errors::{CanonicalError, Problem};
use toolkit_http_middleware::throttling::{ServiceRateLimiter, ServiceRateLimits};
use toolkit_security::SecurityContext;
use tower::ServiceExt;
use uuid::Uuid;

const PATH: &str = "/tests/v1/writes";
const TENANT_A: u128 = 10;
const TENANT_B: u128 = 20;

struct TestConfigProvider(serde_json::Value);

impl ConfigProvider for TestConfigProvider {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        (gear == "api-gateway").then_some(&self.0)
    }
}

/// The gear's service layer: the only place that charges the budget.
#[derive(Clone)]
struct WriteService {
    limiter: ServiceRateLimiter,
}

impl WriteService {
    fn write(&self, ctx: &SecurityContext) -> Result<&'static str, CanonicalError> {
        self.limiter.check(ctx)?;
        Ok("written")
    }
}

/// One process: a gateway and its `ClientHub`.
struct Process {
    gateway: api_gateway::ApiGateway,
    ctx: GearCtx,
}

impl Process {
    /// A gateway with one rate-limit zone `writes`: burst 2, one token a second.
    async fn start(key_type: &str, auth_disabled: bool) -> Self {
        let config = json!({ "config": {
            "bind_addr": "127.0.0.1:0",
            "auth_disabled": auth_disabled,
            "rate_limit_zones": { "writes": {
                "rate_limit": "1/s",
                "burst_limit": 2,
                "key": { "type": key_type },
                "max_keys": 100
            }}
        }});
        let hub = Arc::new(ClientHub::new());
        hub.register::<dyn AuthNResolverApi>(Arc::new(resolver()));
        let ctx = GearCtx::new(
            "api-gateway",
            Uuid::new_v4(),
            Arc::new(TestConfigProvider(config)),
            hub,
            tokio_util::sync::CancellationToken::new(),
        );
        let gateway = api_gateway::ApiGateway::default();
        gateway.init(&ctx).await.expect("init");
        gateway.post_init(&ctx).await.expect("post_init");
        Self { gateway, ctx }
    }

    /// What a gear does in its own `init`.
    fn service(&self) -> Result<WriteService> {
        let limits = self.ctx.client_hub().get::<ServiceRateLimits>()?;
        Ok(WriteService {
            limiter: limits.limiter("writes")?,
        })
    }

    /// Mount the REST entry point and finalize the gateway.
    fn router(
        &self,
        service: Option<WriteService>,
        throttling: Option<ThrottlingSpec>,
    ) -> Result<Router> {
        let handler = move |Extension(ctx): Extension<SecurityContext>| {
            let service = service.clone();
            async move { service.map_or(Ok("written"), |service| service.write(&ctx)) }
        };
        let mut operation = OperationBuilder::post(PATH)
            .operation_id("test:writes")
            .authenticated()
            .no_license_required();
        if let Some(throttling) = throttling {
            operation = operation.with_throttling(throttling);
        }
        let router = operation
            .handler(axum::routing::post(handler))
            .text_response(StatusCode::OK, "OK", "text/plain")
            .register(Router::new(), &self.gateway);
        self.gateway.rest_finalize(
            &self.ctx,
            router,
            Arc::new(toolkit::RestHealthcheckRegistry::new()),
        )
    }
}

/// Accepts a bearer of the form `<subject>:<tenant>`.
fn resolver() -> MockAuthNResolver {
    let mock = MockAuthNResolver::new();
    mock.on_authenticate(|request| {
        let ids = request
            .bearer_token
            .expose_secret()
            .split_once(':')
            .and_then(|(s, t)| Some((s.parse::<u128>().ok()?, t.parse::<u128>().ok()?)));
        Ok(match ids {
            Some((subject, tenant)) => MockAuthNResolver::authenticated(WireSecurityContext::new(
                Uuid::from_u128(subject),
                Uuid::from_u128(tenant),
                vec![],
            )),
            None => MockAuthNResolver::rejected(RejectionReason::Invalid),
        })
    });
    mock
}

fn caller(subject: u128, tenant: u128) -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::from_u128(subject))
        .subject_tenant_id(Uuid::from_u128(tenant))
        .build()
        .unwrap()
}

async fn post(router: &Router, subject: u128, tenant: u128) -> axum::response::Response {
    router
        .clone()
        .oneshot(
            Request::post(PATH)
                .header(header::AUTHORIZATION, format!("Bearer {subject}:{tenant}"))
                // A caller-selected tenant must not change the budget.
                .header("x-tenant-id", Uuid::new_v4().to_string())
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

fn http_binding() -> ThrottlingSpec {
    ThrottlingSpec {
        rate_limit_zone: Some("writes".to_owned()),
        in_flight_limit_zone: None,
        require_security_context: true,
        dry_run: false,
    }
}

#[tokio::test]
async fn rest_and_in_process_calls_spend_one_tenant_budget_once_each() {
    let process = Process::start("tenant", false).await;
    let service = process.service().unwrap();
    let router = process.router(Some(service.clone()), None).unwrap();

    // Burst 2: one REST call and one in-process call by another subject fit
    // exactly, so the REST call cost one token, not two.
    assert_eq!(post(&router, 1, TENANT_A).await.status(), StatusCode::OK);
    service.write(&caller(2, TENANT_A)).unwrap();

    // Both entry points now refuse a third subject of the tenant.
    service.write(&caller(3, TENANT_A)).unwrap_err();
    let refused = post(&router, 3, TENANT_A).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(refused.headers()[header::RETRY_AFTER], "1");
    let body = axum::body::to_bytes(refused.into_body(), usize::MAX)
        .await
        .unwrap();
    let problem: Problem = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        problem.context["violations"][0]["description"],
        "rate_limit limit exceeded"
    );

    // Another tenant has its own budget.
    assert_eq!(post(&router, 1, TENANT_B).await.status(), StatusCode::OK);
    service.write(&caller(1, TENANT_B)).unwrap();
}

#[tokio::test]
async fn an_instance_budget_covers_one_process_and_both_entry_points() {
    let first = Process::start("instance", false).await;
    let service = first.service().unwrap();
    let router = first.router(Some(service.clone()), None).unwrap();
    assert_eq!(post(&router, 1, TENANT_A).await.status(), StatusCode::OK);
    service.write(&caller(2, TENANT_B)).unwrap();
    assert_eq!(
        post(&router, 3, TENANT_B).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    // A second replica with the same configuration does not coordinate.
    let second = Process::start("instance", false).await;
    let service = second.service().unwrap();
    let router = second.router(Some(service.clone()), None).unwrap();
    assert_eq!(post(&router, 1, TENANT_A).await.status(), StatusCode::OK);
    service.write(&caller(2, TENANT_B)).unwrap();
    service.write(&caller(2, TENANT_B)).unwrap_err();
}

#[tokio::test]
async fn binding_a_service_zone_over_http_fails_startup() {
    let process = Process::start("tenant", false).await;
    let service = process.service().unwrap();
    let err = process
        .router(Some(service), Some(http_binding()))
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(&format!("POST {PATH}")) && err.contains("counted twice"),
        "{err}"
    );
}

#[tokio::test]
async fn taking_an_http_zone_for_the_service_layer_fails() {
    let process = Process::start("tenant", false).await;
    let _router = process.router(None, Some(http_binding())).unwrap();
    let err = process
        .service()
        .err()
        .expect("the zone is enforced over HTTP")
        .to_string();
    assert!(err.contains("counted twice"), "{err}");
}

/// A second registry would forget which zones the first one handed out.
#[tokio::test]
async fn a_second_gateway_init_keeps_the_published_registry() {
    let process = Process::start("tenant", false).await;
    let published = process.ctx.client_hub().get::<ServiceRateLimits>().unwrap();
    process.gateway.init(&process.ctx).await.unwrap_err();
    let current = process.ctx.client_hub().get::<ServiceRateLimits>().unwrap();
    assert!(Arc::ptr_eq(&published, &current));
}

#[tokio::test]
async fn an_http_tenant_zone_is_shared_by_the_subjects_of_a_tenant() {
    let process = Process::start("tenant", false).await;
    let router = process.router(None, Some(http_binding())).unwrap();
    assert_eq!(post(&router, 1, TENANT_A).await.status(), StatusCode::OK);
    assert_eq!(post(&router, 2, TENANT_A).await.status(), StatusCode::OK);
    assert_eq!(
        post(&router, 3, TENANT_A).await.status(),
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(post(&router, 3, TENANT_B).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn auth_disabled_refuses_a_tenant_zone_on_both_paths() {
    let process = Process::start("tenant", true).await;
    let err = process.service().err().expect("service claim").to_string();
    assert!(err.contains("auth_disabled=true"), "{err}");
    let err = process
        .router(None, Some(http_binding()))
        .unwrap_err()
        .to_string();
    assert!(err.contains("auth_disabled=true"), "{err}");
}
