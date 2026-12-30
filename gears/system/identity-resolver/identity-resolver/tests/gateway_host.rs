//! The routes on the host with an API gateway. It has one listener for everybody, so
//! what counts is which credential opens the routes (identity-resolver DESIGN 4.2).
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::Arc;

use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{AuthNResolverApi, RejectionReason, WireSecurityContext};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use identity_resolver::gear::IdentityResolver;
use identity_resolver_sdk::testing::{MockIdentityResolver, TestRecords, TestUser, TestViewer};
use identity_resolver_sdk::{
    IdentityResolverPluginBackend, IdentityResolverPluginSpecV1, TenantId, UserId, UserInfo,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::contracts::{ApiGatewayCapability as _, Gear as _, RestApiCapability as _};
use toolkit::gts::PluginV1;
use toolkit::{ConfigProvider, GearCtx, RestHealthcheckRegistry};
use toolkit_security::constants::{DEFAULT_SUBJECT_ID, DEFAULT_TENANT_ID, INTERNAL_TOKEN_HEADER};
use tower::ServiceExt as _;
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

const TENANT: TenantId = TenantId(Uuid::from_u128(0x7e4a_0001));
const ANOTHER_TENANT: TenantId = TenantId(Uuid::from_u128(0x7e4a_0002));
const USER: UserId = UserId(Uuid::from_u128(0x000a_11ce_0001));
const HIDDEN: UserId = UserId(Uuid::from_u128(0x000a_11ce_0002));

/// The subject of both bearers.
const SUBJECT: Uuid = Uuid::from_u128(0x51ee);

const WORKLOAD: &str = "the-secret-of-the-workloads";
/// The bearer of somebody of [`TENANT`].
const VIEWER: &str = "bearer-of-a-viewer";
/// The bearer of somebody of [`ANOTHER_TENANT`].
const STRANGER: &str = "bearer-of-a-stranger";

const USERS: &str = "/identity-resolver/v1/users/lookup";
const IN_TENANT: &str = "/identity-resolver/v1/user-in-tenant/lookup";

struct Config(HashMap<&'static str, Value>);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        self.0.get(gear)
    }
}

fn authn() -> Arc<MockAuthNResolver> {
    let authn = MockAuthNResolver::new();
    authn.on_authenticate(|request| {
        let tenant = match request.bearer_token.expose_secret() {
            VIEWER => TENANT,
            STRANGER => ANOTHER_TENANT,
            _ => return Ok(MockAuthNResolver::rejected(RejectionReason::Invalid)),
        };
        let viewer = WireSecurityContext::new(SUBJECT, tenant.0, vec![]);
        Ok(MockAuthNResolver::authenticated(viewer))
    });
    Arc::new(authn)
}

/// The gateway with the resolver and its plugin in its process.
async fn gateway(plugin: &Arc<MockIdentityResolver>, enabled: bool) -> Router {
    gateway_with(plugin, enabled, false).await
}

async fn gateway_with(
    plugin: &Arc<MockIdentityResolver>,
    enabled: bool,
    auth_disabled: bool,
) -> Router {
    let registry = Arc::new(MockTypesRegistry::new());
    let hub = Arc::new(ClientHub::new());
    registry.install(&hub);
    hub.register::<dyn AuthNResolverApi>(authn());

    let segment = "cf.test.gateway.plugin.v1";
    let (id, content) =
        PluginV1::<IdentityResolverPluginSpecV1>::build_registration(segment, "acme", 0).unwrap();
    registry.seed(id.as_ref(), content);
    hub.register_scoped::<dyn IdentityResolverPluginBackend>(
        ClientScope::gts_id(id.as_ref()),
        plugin.clone(),
    );

    let config = Arc::new(Config(HashMap::from([
        (
            "api-gateway",
            json!({ "config": {
                "bind_addr": "127.0.0.1:0",
                "enable_docs": false,
                "auth_disabled": auth_disabled,
                "internal_auth": { "provider": "shared_secret", "secret": WORKLOAD },
            } }),
        ),
        (
            "identity-resolver",
            json!({ "config": { "vendor": "acme", "rest": { "enabled": enabled } } }),
        ),
    ])));
    let ctx = |gear: &str| {
        let config = Arc::clone(&config) as Arc<dyn ConfigProvider>;
        let hub = Arc::clone(&hub);
        GearCtx::new(
            gear,
            Uuid::from_u128(1),
            config,
            hub,
            CancellationToken::new(),
        )
    };
    let (host_ctx, gear_ctx) = (ctx("api-gateway"), ctx("identity-resolver"));
    let host = api_gateway::ApiGateway::default();
    let gear = IdentityResolver::default();
    host.init(&host_ctx).await.expect("init of the gateway");
    gear.init(&gear_ctx).await.expect("init of the resolver");
    host.post_init(&host_ctx).await.expect("post_init");
    gear.post_init(&gear_ctx).await.expect("post_init");
    let router = gear.register_rest(&gear_ctx, Router::new(), &host);
    let health = Arc::new(RestHealthcheckRegistry::new());
    host.rest_finalize(&host_ctx, router.expect("the routes"), health)
        .expect("the gateway")
}

fn records() -> Arc<MockIdentityResolver> {
    let viewer = TestViewer::new(SUBJECT, TENANT);
    let default = TestViewer::new(DEFAULT_SUBJECT_ID, TenantId(DEFAULT_TENANT_ID));
    let user = |id, name| UserInfo::new(id, TENANT).with_display_name(name);
    let hidden = TestUser::new(user(HIDDEN, "Hidden")).hidden_from([&viewer]);
    let users = [user(USER, "Ann Lee").into(), hidden];
    let holds = TestRecords::new().with_users(users);
    let holds = holds.with_viewers([viewer, default]);
    Arc::new(MockIdentityResolver::new(holds))
}

/// Posts `body` with a bearer, or with the token of a workload, or with both.
async fn post(
    router: &Router,
    path: &str,
    bearer: Option<&str>,
    workload: Option<&str>,
    body: &Value,
) -> (u16, String) {
    let mut request = Request::post(path).header(header::CONTENT_TYPE, "application/json");
    if let Some(bearer) = bearer {
        request = request.header(header::AUTHORIZATION, format!("Bearer {bearer}"));
    }
    if let Some(workload) = workload {
        request = request.header(INTERNAL_TOKEN_HEADER, workload);
    }
    let request = request.body(Body::from(body.to_string())).unwrap();
    let response = router.clone().oneshot(request).await.expect("a response");
    let status = response.status().as_u16();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await;
    (status, String::from_utf8(body.unwrap().to_vec()).unwrap())
}

fn users() -> Value {
    json!({ "tenant_id": TENANT, "user_ids": [USER, HIDDEN] })
}

fn in_tenant() -> Value {
    json!({ "tenant_id": TENANT, "user_id": USER })
}

/// Everybody with a valid token reaches the routes here. Each of them gets what the
/// plugin shows this viewer, and nothing more.
#[tokio::test]
async fn a_user_gets_the_records_that_the_plugin_shows_them() {
    let records = records();
    let router = gateway(&records, true).await;

    let (status, body) = post(&router, USERS, Some(VIEWER), None, &users()).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("Ann Lee"), "{body}");
    assert!(!body.contains("Hidden"), "{body}");
    assert!(!body.contains(&HIDDEN.0.to_string()), "{body}");
    let (status, body) = post(&router, USERS, Some(STRANGER), None, &users()).await;
    assert_eq!(status, 403, "{body}");
    assert!(!body.contains("Ann Lee"), "{body}");
}

/// The credential of a workload does not stand in for a viewer, and both together are
/// refused.
#[tokio::test]
async fn only_the_bearer_of_a_viewer_opens_the_routes() {
    let records = records();
    let router = gateway(&records, true).await;

    for (path, body) in [(USERS, users()), (IN_TENANT, in_tenant())] {
        for (bearer, workload) in [
            (None, None),
            (None, Some(WORKLOAD)),
            (Some("of-nobody"), None),
            (Some(VIEWER), Some(WORKLOAD)),
        ] {
            let (status, body) = post(&router, path, bearer, workload, &body).await;
            assert_eq!(status, 401, "{path}: {body}");
        }
    }
    assert_eq!(records.call_count(), 0);
}

/// For development. The gateway checks no bearer, so the default subject of the platform
/// is the viewer of every request.
#[tokio::test]
async fn with_auth_disabled_the_default_subject_is_the_viewer() {
    let records = records();
    let router = gateway_with(&records, true, true).await;
    let own = json!({ "tenant_id": DEFAULT_TENANT_ID, "user_ids": [USER] });

    for (bearer, workload) in [(None, None), (Some(VIEWER), None), (None, Some(WORKLOAD))] {
        let (status, body) = post(&router, USERS, bearer, workload, &own).await;
        assert_eq!((status, body.as_str()), (200, r#"{"users":[]}"#));
    }
    for seen in records.viewers() {
        assert_eq!(seen.subject_id(), DEFAULT_SUBJECT_ID);
        assert_eq!(seen.subject_tenant_id(), DEFAULT_TENANT_ID);
        assert!(seen.bearer_token().is_none(), "also when one was sent");
    }
    assert_eq!(records.call_count(), 3);
    let (status, _) = post(&router, USERS, Some(VIEWER), Some(WORKLOAD), &own).await;
    assert_eq!(status, 401, "both credentials");
}

/// How an operator keeps the routes off this listener: the setting is off by default.
/// The gears of the process use the client in process and need no routes.
#[tokio::test]
async fn without_the_setting_nobody_reaches_the_routes() {
    let records = records();
    let router = gateway(&records, false).await;
    for (path, body) in [(USERS, users()), (IN_TENANT, in_tenant())] {
        let (status, _) = post(&router, path, Some(VIEWER), None, &body).await;
        assert_eq!(status, 404, "{path}");
    }
    assert_eq!(records.call_count(), 0);
}
