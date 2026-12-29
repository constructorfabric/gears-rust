//! The resolver's router (tenant-resolver DESIGN §3.3, §3.8): opt-in serving,
//! every route, the problem statuses, the body limit, `Cache-Control:
//! no-store`, and the dedicated role's start-up selection. Authentication
//! (`401`) is the host's middleware and is covered by the remote tests.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use tenant_resolver_sdk::testing::TenantTree;
use tenant_resolver_sdk::{
    GetAncestorsOptions, GetAncestorsResponse, GetDescendantsOptions, GetDescendantsPage,
    GetRootTenantOptions, GetRootTenantResponse, GetTenantOptions, GetTenantResponse,
    GetTenantsRequest, GetTenantsResponse, IsAncestorOptions, IsAncestorResponse,
    MAX_GET_TENANTS_BODY_BYTES, TenantId, TenantInfo, TenantResolverPluginBackend,
    TenantResolverPluginSpecV1, TenantStatus,
};
use tokio_util::sync::CancellationToken;
use toolkit::api::{OpenApiInfo, OpenApiRegistryImpl};
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::config::ConfigProvider;
use toolkit::context::GearCtx;
use toolkit::gts::PluginV1;
use toolkit::{Gear as _, RestApiCapability as _};
use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;
use tower::ServiceExt as _;
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry};
use uuid::Uuid;

use super::TenantResolver;

const BASE: &str = "/tenant-resolver/v1/platform";

/// Text a plugin might put in an error: must never reach a response.
const SECRET: &str = "plugin-secret-detail";

fn tid(n: u128) -> TenantId {
    TenantId(Uuid::from_u128(n))
}

fn tree() -> TenantTree {
    TenantTree::new([
        TenantInfo::new(tid(1), "root", TenantStatus::Active),
        TenantInfo::new(tid(2), "child", TenantStatus::Active).with_parent_id(tid(1)),
    ])
}

struct GearConfig(Value);

impl ConfigProvider for GearConfig {
    fn get_gear_config(&self, _gear: &str) -> Option<&Value> {
        Some(&self.0)
    }
}

fn ctx(config: &Value, hub: &Arc<ClientHub>, cancel: CancellationToken) -> GearCtx {
    GearCtx::new(
        "tenant-resolver",
        Uuid::new_v4(),
        Arc::new(GearConfig(json!({ "config": config.clone() }))),
        Arc::clone(hub),
        cancel,
    )
}

/// A Hub with the registry and one bound plugin of vendor `acme`.
fn hub_with(
    backend: Arc<dyn TenantResolverPluginBackend>,
) -> (Arc<ClientHub>, Arc<MockTypesRegistry>) {
    let hub = Arc::new(ClientHub::new());
    let registry = Arc::new(MockTypesRegistry::new());
    registry.install(&hub);
    let (id, content) = PluginV1::<TenantResolverPluginSpecV1>::build_registration(
        "cf.test.tree.plugin.v1",
        "acme",
        0,
    )
    .unwrap();
    registry.seed(id.as_ref(), content);
    hub.register_scoped::<dyn TenantResolverPluginBackend>(
        ClientScope::gts_id(id.as_ref()),
        backend,
    );
    (hub, registry)
}

/// The resolver initialised with `rest`, and what its `register_rest` mounts,
/// with the platform context the internal-token middleware would insert.
async fn serve(
    backend: Arc<dyn TenantResolverPluginBackend>,
    rest: Value,
) -> (TenantResolver, axum::Router, OpenApiRegistryImpl) {
    let (hub, _registry) = hub_with(backend);
    let ctx = ctx(
        &json!({ "vendor": "acme", "rest": rest }),
        &hub,
        CancellationToken::new(),
    );
    let gear = TenantResolver::default();
    gear.init(&ctx).await.expect("init");
    let openapi = OpenApiRegistryImpl::new();
    let router = gear
        .register_rest(&ctx, axum::Router::new(), &openapi)
        .expect("register_rest")
        .layer(axum::Extension(PlatformSecurityContext::outbound_marker()));
    (gear, router, openapi)
}

async fn enabled() -> axum::Router {
    serve(Arc::new(tree()), json!({ "enabled": true })).await.1
}

fn get(path: &str) -> Request<Body> {
    Request::get(format!("{BASE}{path}"))
        .body(Body::empty())
        .unwrap()
}

fn lookup(content_type: Option<&str>, body: impl Into<Body>) -> Request<Body> {
    let mut request = Request::post(format!("{BASE}/tenants/lookup"));
    if let Some(content_type) = content_type {
        request = request.header(header::CONTENT_TYPE, content_type);
    }
    request.body(body.into()).unwrap()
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
    (status, cache, String::from_utf8(bytes.to_vec()).unwrap())
}

#[tokio::test]
async fn a_disabled_surface_mounts_nothing_and_is_not_advertised() {
    let (gear, router, openapi) = serve(Arc::new(tree()), json!({})).await;

    assert!(!gear.advertised_in_directory());
    let (status, _, _) = send(&router, get("/root-tenant")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let api =
        serde_json::to_value(openapi.build_openapi(&OpenApiInfo::default()).unwrap()).unwrap();
    assert!(
        api["paths"]
            .as_object()
            .is_none_or(serde_json::Map::is_empty),
        "{}",
        api["paths"]
    );
}

#[tokio::test]
async fn every_route_answers_and_is_not_cacheable() {
    let (gear, router, _) = serve(Arc::new(tree()), json!({ "enabled": true })).await;
    assert!(gear.advertised_in_directory());

    let ids = json!({ "ids": [tid(1), tid(2)] }).to_string();
    let requests = [
        get(&format!("/tenants/{}", tid(2))),
        get("/root-tenant"),
        lookup(Some("application/json"), ids),
        get(&format!(
            "/tenants/{}/ancestors?barrier_mode=ignore",
            tid(2)
        )),
        get(&format!("/tenants/{}/descendants?limit=1", tid(1))),
        get(&format!("/tenants/{}/descendants/{}", tid(1), tid(2))),
    ];
    for request in requests {
        let path = request.uri().to_string();
        let (status, cache, body) = send(&router, request).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(cache.as_deref(), Some("no-store"), "{path}");
    }
}

#[tokio::test]
async fn refusals_are_problems_with_the_documented_statuses() {
    let router = enabled().await;
    let cases = [
        (get(&format!("/tenants/{}", tid(9))), StatusCode::NOT_FOUND),
        (
            get(&format!("/tenants/{}/descendants/{}", tid(1), tid(9))),
            StatusCode::NOT_FOUND,
        ),
        (
            get(&format!("/tenants/{}/descendants?limit=0", tid(1))),
            StatusCode::BAD_REQUEST,
        ),
        (
            get(&format!("/tenants/{}/descendants?cursor=garbage", tid(1))),
            StatusCode::BAD_REQUEST,
        ),
        (get("/tenants/not-a-uuid"), StatusCode::BAD_REQUEST),
    ];
    for (request, expected) in cases {
        let path = request.uri().to_string();
        let (status, cache, body) = send(&router, request).await;
        assert_eq!(status, expected, "{path}: {body}");
        assert_eq!(cache.as_deref(), Some("no-store"), "{path}");
    }
}

#[tokio::test]
async fn a_lookup_over_its_bounds_is_400() {
    let router = enabled().await;
    let too_many: Vec<TenantId> = (0..=1000).map(tid).collect();
    let (status, _, body) = send(
        &router,
        lookup(
            Some("application/json"),
            json!({ "ids": too_many }).to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

/// A body of exactly the limit is read; one byte more is `413`. JSON that does
/// not parse is `400`, the wrong shape `422`, a missing content type `415`.
#[tokio::test]
async fn the_lookup_body_is_bounded_and_checked() {
    let limit = MAX_GET_TENANTS_BODY_BYTES;
    let router = serve(
        Arc::new(tree()),
        json!({ "enabled": true, "max_body_bytes": limit }),
    )
    .await
    .1;
    let padded = |len: usize| {
        let body = json!({ "ids": [tid(1)] }).to_string();
        format!("{body}{}", " ".repeat(len - body.len()))
    };

    let (status, _, body) = send(&router, lookup(Some("application/json"), padded(limit))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _, _) = send(&router, lookup(Some("application/json"), padded(limit + 1))).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    let (status, _, _) = send(&router, lookup(Some("application/json"), "{")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _, _) = send(&router, lookup(Some("application/json"), r#"{"ids":"x"}"#)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _, _) = send(&router, lookup(None, json!({ "ids": [] }).to_string())).await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

/// A plugin that answers every read with `error`.
struct Failing(CanonicalError);

#[async_trait]
impl TenantResolverPluginBackend for Failing {
    async fn get_tenant(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: GetTenantOptions,
    ) -> Result<GetTenantResponse, CanonicalError> {
        Err(self.0.clone())
    }
    async fn get_root_tenant(
        &self,
        _: PlatformSecurityContext,
        _: GetRootTenantOptions,
    ) -> Result<GetRootTenantResponse, CanonicalError> {
        Err(self.0.clone())
    }
    async fn get_tenants(
        &self,
        _: PlatformSecurityContext,
        _: GetTenantsRequest,
    ) -> Result<GetTenantsResponse, CanonicalError> {
        Err(self.0.clone())
    }
    async fn get_ancestors(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: GetAncestorsOptions,
    ) -> Result<GetAncestorsResponse, CanonicalError> {
        Err(self.0.clone())
    }
    async fn get_descendants(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: GetDescendantsOptions,
    ) -> Result<GetDescendantsPage, CanonicalError> {
        Err(self.0.clone())
    }
    async fn is_ancestor(
        &self,
        _: PlatformSecurityContext,
        _: TenantId,
        _: TenantId,
        _: IsAncestorOptions,
    ) -> Result<IsAncestorResponse, CanonicalError> {
        Err(self.0.clone())
    }
}

#[tokio::test]
async fn an_unavailable_plugin_is_503_and_its_text_stays_inside() {
    let failure = CanonicalError::service_unavailable()
        .with_detail(SECRET)
        .with_retry_after_seconds(5)
        .create();
    let router = serve(Arc::new(Failing(failure)), json!({ "enabled": true }))
        .await
        .1;

    let (status, cache, body) = send(&router, get(&format!("/tenants/{}", tid(1)))).await;

    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(cache.as_deref(), Some("no-store"));
    assert!(!body.contains(SECRET), "{body}");
}

/// `post_init` of the dedicated role, on a fresh resolver over `hub`.
async fn post_init(
    hub: &Arc<ClientHub>,
    vendor: &str,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let ctx = ctx(
        &json!({ "vendor": vendor, "rest": { "enabled": true } }),
        hub,
        cancel,
    );
    let gear = TenantResolver::default();
    gear.init(&ctx).await.expect("init");
    gear.post_init(&ctx).await
}

#[tokio::test]
async fn the_dedicated_role_selects_its_plugin_before_serving() {
    let (hub, _registry) = hub_with(Arc::new(tree()));
    post_init(&hub, "acme", CancellationToken::new())
        .await
        .expect("selected");
}

#[tokio::test]
async fn a_vendor_without_a_plugin_fails_start_up_by_reason_and_vendor() {
    let (hub, _registry) = hub_with(Arc::new(tree()));
    let err = post_init(&hub, "nobody", CancellationToken::new())
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("plugin_not_found"), "{err}");
    assert!(err.contains("'nobody'"), "{err}");
}

#[tokio::test(start_paused = true)]
async fn a_registry_outage_is_retried_until_the_plugin_is_selected() {
    let (hub, registry) = hub_with(Arc::new(tree()));
    registry.inject(
        Fault::on(Call::List)
            .first(2)
            .fail(CanonicalError::service_unavailable().create()),
    );

    post_init(&hub, "acme", CancellationToken::new())
        .await
        .expect("selected after the outage");
    assert!(
        registry.calls(Call::List) >= 3,
        "{}",
        registry.calls(Call::List)
    );
}

#[tokio::test(start_paused = true)]
async fn stopping_during_the_wait_is_an_error_not_a_selection() {
    let (hub, registry) = hub_with(Arc::new(tree()));
    registry.inject(Fault::on(Call::List).fail(CanonicalError::service_unavailable().create()));
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        stop.cancel();
    });

    let err = post_init(&hub, "acme", cancel)
        .await
        .unwrap_err()
        .to_string();

    assert!(
        err.contains("stopped before a plugin was selected"),
        "{err}"
    );
}

#[tokio::test]
async fn an_embedded_resolver_keeps_the_lazy_selection() {
    let (hub, _registry) = hub_with(Arc::new(tree()));
    let ctx = ctx(
        &json!({ "vendor": "nobody" }),
        &hub,
        CancellationToken::new(),
    );
    let gear = TenantResolver::default();
    gear.init(&ctx).await.expect("init");
    gear.post_init(&ctx)
        .await
        .expect("no selection at start-up");
}

/// Stopping wins over a plugin that is ready: start-up does not go on.
#[tokio::test]
async fn a_stopped_start_up_is_not_a_selection_even_with_a_ready_plugin() {
    let (hub, _registry) = hub_with(Arc::new(tree()));
    for _ in 0..32 {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = post_init(&hub, "acme", cancel)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("stopped before a plugin was selected"),
            "{err}"
        );
    }
}

/// Plugins bind in `init`, before the check: a selected instance whose client
/// is not bound fails start-up by reason and vendor instead of waiting forever.
/// Only a registry outage is retried.
#[tokio::test(start_paused = true)]
async fn a_selected_plugin_without_a_client_fails_start_up() {
    let (hub, _registry) = hub_with(Arc::new(tree()));
    let ctx = ctx(
        &json!({ "vendor": "acme", "rest": { "enabled": true } }),
        &hub,
        CancellationToken::new(),
    );
    let gear = TenantResolver::default();
    gear.init(&ctx).await.expect("init");
    // A first read selects and caches the instance; then its client goes.
    hub.get::<dyn tenant_resolver_sdk::PlatformTenantResolverApi>()
        .unwrap()
        .get_root_tenant(
            PlatformSecurityContext::outbound_marker(),
            GetRootTenantOptions::new(),
        )
        .await
        .expect("selected");
    let (id, _) = PluginV1::<TenantResolverPluginSpecV1>::build_registration(
        "cf.test.tree.plugin.v1",
        "acme",
        0,
    )
    .unwrap();
    hub.remove_scoped::<dyn TenantResolverPluginBackend>(&ClientScope::gts_id(id.as_ref()))
        .expect("the client was bound");

    let outcome = tokio::time::timeout(std::time::Duration::from_secs(600), gear.post_init(&ctx))
        .await
        .expect("start-up fails instead of retrying");

    let err = outcome.unwrap_err().to_string();
    assert!(err.contains("plugin_unavailable"), "{err}");
    assert!(err.contains("'acme'"), "{err}");
}
