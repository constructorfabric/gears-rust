//! The routes on the host with an API gateway. It has one listener for everybody, so
//! what counts is which credential opens which route (identity-resolver DESIGN 4.2).
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::collections::HashMap;
use std::sync::Arc;

use authn_resolver_sdk::testing::MockAuthNResolver;
use authn_resolver_sdk::{AuthNResolverApi, RejectionReason, WireSecurityContext};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, header};
use identity_resolver::gear::IdentityResolver;
use identity_resolver_sdk::testing::{
    MockIdentityDirectory, MockIdentityResolver, TestDirectory, TestGroup, TestUser, TestViewer,
};
use identity_resolver_sdk::{
    IdentityDirectoryPluginBackend, IdentityDirectoryPluginSpecV1, IdentityResolverPluginBackend,
    IdentityResolverPluginSpecV1, TenantId, UserGroupId, UserId, UserInfo,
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
const GROUP: UserGroupId = UserGroupId(Uuid::from_u128(0x6e0_0001));

/// The subject of both bearers.
const SUBJECT: Uuid = Uuid::from_u128(0x51ee);

const WORKLOAD: &str = "the-secret-of-the-workloads";
/// The bearer of somebody of [`TENANT`].
const VIEWER: &str = "bearer-of-a-viewer";
/// The bearer of somebody of [`ANOTHER_TENANT`].
const STRANGER: &str = "bearer-of-a-stranger";

const USERS: &str = "/identity-resolver/v1/directory/users/lookup";
const DIRECT_GROUPS: &str = "/identity-resolver/v1/direct-groups/lookup";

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

/// The gateway with the resolver and both plugins in its process.
async fn gateway(records: &Arc<MockIdentityDirectory>, directory_enabled: bool) -> Router {
    gateway_with(records, directory_enabled, false).await
}

async fn gateway_with(
    records: &Arc<MockIdentityDirectory>,
    directory_enabled: bool,
    auth_disabled: bool,
) -> Router {
    let registry = Arc::new(MockTypesRegistry::new());
    let hub = Arc::new(ClientHub::new());
    registry.install(&hub);
    hub.register::<dyn AuthNResolverApi>(authn());

    let segment = "cf.test.gateway.plugin.v1";
    let group = TestGroup::new(TENANT, GROUP, [USER]);
    let (id, content) =
        PluginV1::<IdentityResolverPluginSpecV1>::build_registration(segment, "acme", 0).unwrap();
    registry.seed(id.as_ref(), content);
    hub.register_scoped::<dyn IdentityResolverPluginBackend>(
        ClientScope::gts_id(id.as_ref()),
        Arc::new(MockIdentityResolver::new([group])),
    );
    let (id, content) =
        PluginV1::<IdentityDirectoryPluginSpecV1>::build_registration(segment, "acme", 0).unwrap();
    registry.seed(id.as_ref(), content);
    hub.register_scoped::<dyn IdentityDirectoryPluginBackend>(
        ClientScope::gts_id(id.as_ref()),
        records.clone(),
    );

    let rest = json!({ "enabled": true, "directory_enabled": directory_enabled });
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
            json!({ "config": { "vendor": "acme", "rest": rest } }),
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

fn records() -> Arc<MockIdentityDirectory> {
    let user = |id, name| UserInfo::new(id, TENANT).with_display_name(name);
    let hidden = TestUser::new(user(HIDDEN, "Hidden"));
    let hidden = hidden.hidden_from([&TestViewer::new(SUBJECT, TENANT)]);
    let users = [user(USER, "Ann Lee").into(), hidden];
    let holds = TestDirectory::new().with_users(users);
    Arc::new(MockIdentityDirectory::new(holds))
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

/// Everybody with a valid token reaches the directory here. Each of them gets what the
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

#[tokio::test]
async fn each_plane_opens_its_own_routes_only() {
    let records = records();
    let router = gateway(&records, true).await;
    let direct = json!({ "user": { "tenant_id": TENANT, "user_id": USER } });

    for (bearer, workload) in [
        (None, None),
        (None, Some(WORKLOAD)),
        (Some("of-nobody"), None),
        (Some(VIEWER), Some(WORKLOAD)),
    ] {
        let (status, body) = post(&router, USERS, bearer, workload, &users()).await;
        assert_eq!(status, 401, "{body}");
    }
    assert_eq!(records.call_count(), 0);

    let (status, body) = post(&router, DIRECT_GROUPS, Some(VIEWER), None, &direct).await;
    assert_eq!(status, 401, "{body}");
    let (status, body) = post(&router, DIRECT_GROUPS, None, Some(WORKLOAD), &direct).await;
    assert_eq!(status, 200, "{body}");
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

    // The routes of the complete facts still want the token of a workload.
    let direct = json!({ "user": { "tenant_id": TENANT, "user_id": USER } });
    let (status, _) = post(&router, DIRECT_GROUPS, None, None, &direct).await;
    assert_eq!(status, 401);
}

/// How an operator keeps the directory off this listener: the setting is off by default.
/// The gears of the process use the client in process and need no routes.
#[tokio::test]
async fn without_the_setting_nobody_reaches_the_directory() {
    let records = records();
    let router = gateway(&records, false).await;
    let (status, _) = post(&router, USERS, Some(VIEWER), None, &users()).await;
    assert_eq!(status, 404);
    assert_eq!(records.call_count(), 0);
}
