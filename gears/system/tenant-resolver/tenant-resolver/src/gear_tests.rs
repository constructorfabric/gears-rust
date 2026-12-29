//! The GTS publication `gts_publication(...)` declares: exactly the SDK's declarations, under
//! this gear's name and version, independent of configuration. `init` wires
//! `PlatformTenantResolverApi` into the hub, and refuses a remote binding for it.

#![allow(clippy::expect_used)]

use serde_json::json;
use tenant_resolver_sdk::testing::TenantTree;
use tenant_resolver_sdk::{
    GetAncestorsOptions, GetDescendantsOptions, GetRootTenantOptions, GetTenantOptions,
    GetTenantsRequest, IsAncestorOptions, TenantId, TenantInfo, TenantResolverPluginBackend,
    TenantResolverPluginSpecV1, TenantStatus,
};
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientScope;
use toolkit::config::ConfigProvider;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationCapability as _;
use toolkit_security::PlatformSecurityContext;
use types_registry_sdk::testing_platform::MockTypesRegistry;
use uuid::Uuid;

use super::*;

struct NoConfig;

impl ConfigProvider for NoConfig {
    fn get_gear_config(&self, _gear: &str) -> Option<&serde_json::Value> {
        None
    }
}

#[test]
fn the_manifest_is_the_sdk_declarations() {
    let manifest = TenantResolver::default()
        .descriptor()
        .build_gts_manifest(&NoConfig)
        .expect("manifest");

    assert_eq!(manifest.publisher_name(), "tenant-resolver");
    assert_eq!(manifest.publisher_version(), env!("CARGO_PKG_VERSION"));
    let ids: Vec<&str> = manifest.documents().iter().map(|(id, _)| id.id()).collect();
    let declared: Vec<String> = tenant_resolver_sdk::gts_declarations()
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(ids, declared);
    assert!(
        ids.contains(&tenant_resolver_sdk::TenantResolverPluginSpecV1::gts_type_id().as_ref()),
        "{ids:?}"
    );
}

struct StaticConfig(serde_json::Value);

impl ConfigProvider for StaticConfig {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.0.get(gear)
    }
}

fn ctx_with(hub: &Arc<ClientHub>, config: &serde_json::Value) -> GearCtx {
    GearCtx::new(
        TenantResolver::MODULE_NAME,
        Uuid::from_u128(1),
        Arc::new(StaticConfig(json!({ "tenant-resolver": config }))),
        Arc::clone(hub),
        CancellationToken::new(),
    )
}

#[tokio::test]
async fn init_wires_the_six_operations_into_the_hub() {
    let root = TenantId(Uuid::from_u128(1));
    let child = TenantId(Uuid::from_u128(2));
    let hub = Arc::new(ClientHub::new());
    let registry = Arc::new(MockTypesRegistry::new());
    registry.install(&hub);
    let (id, content) = PluginV1::<TenantResolverPluginSpecV1>::build_registration(
        "cf.test.tree.plugin.v1",
        "acme",
        0,
    )
    .expect("plugin instance serializes");
    registry.seed(id.as_ref(), content);
    let backend: Arc<dyn TenantResolverPluginBackend> = Arc::new(TenantTree::new([
        TenantInfo::new(root, "root", TenantStatus::Active),
        TenantInfo::new(child, "child", TenantStatus::Active).with_parent_id(root),
    ]));
    hub.register_scoped::<dyn TenantResolverPluginBackend>(
        ClientScope::gts_id(id.as_ref()),
        backend,
    );

    let ctx = ctx_with(&hub, &json!({ "config": { "vendor": "acme" } }));
    TenantResolver::default().init(&ctx).await.expect("init");
    drop(ctx);
    assert!(
        hub.try_get::<TenantResolverLocalClient>().is_none(),
        "the client is held in the hub only while wiring"
    );
    let api = hub.get::<dyn PlatformTenantResolverApi>().expect("wired");
    let local = PlatformSecurityContext::outbound_marker;

    let got = api
        .get_tenant(local(), child, GetTenantOptions::new())
        .await
        .unwrap();
    assert_eq!(got.tenant.parent_id, Some(root));
    let got = api
        .get_root_tenant(local(), GetRootTenantOptions::new())
        .await
        .unwrap();
    assert_eq!(got.tenant.id, root);
    let got = api
        .get_tenants(local(), GetTenantsRequest::new(vec![root, child]))
        .await
        .unwrap();
    assert_eq!(got.tenants.len(), 2);
    let got = api
        .get_ancestors(local(), child, GetAncestorsOptions::new())
        .await
        .unwrap();
    assert_eq!(got.ancestors.len(), 1);
    let got = api
        .get_descendants(local(), root, GetDescendantsOptions::new())
        .await
        .unwrap();
    assert_eq!(got.items.len(), 1);
    let got = api
        .is_ancestor(local(), root, child, IsAncestorOptions::new())
        .await
        .unwrap();
    assert!(got.is_ancestor);
}

#[tokio::test]
async fn a_rest_binding_for_the_contract_fails_boot_naming_the_entry() {
    let hub = Arc::new(ClientHub::new());
    let ctx = ctx_with(
        &hub,
        &json!({
            "clients": { "provides": { "platform_tenant_resolver_api": {
                "transport": "rest", "endpoint": "http://tr:8080"
            } } }
        }),
    );

    let err = TenantResolver::default()
        .init(&ctx)
        .await
        .expect_err("refused")
        .to_string();

    assert!(
        err.contains("gears.tenant-resolver.clients.provides.platform_tenant_resolver_api"),
        "{err}"
    );
    assert!(hub.try_get::<dyn PlatformTenantResolverApi>().is_none());
}

#[tokio::test]
async fn a_local_binding_is_accepted() {
    let hub = Arc::new(ClientHub::new());
    let ctx = ctx_with(
        &hub,
        &json!({ "clients": { "provides": { "platform_tenant_resolver_api": { "transport": "local" } } } }),
    );

    TenantResolver::default().init(&ctx).await.expect("init");

    assert!(hub.try_get::<dyn PlatformTenantResolverApi>().is_some());
}
