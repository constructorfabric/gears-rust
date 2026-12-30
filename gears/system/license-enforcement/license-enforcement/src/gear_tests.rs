use std::sync::Arc;

use authz_resolver_sdk::AuthZResolverApi;
use gts::GtsSchema;
use license_enforcement_sdk::RecipientProjectionV1;
use license_resolver_sdk::{LicenseResolverPluginClient, LicenseResolverPluginSpecV1};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientScope;
use toolkit::config::ConfigProvider;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationCapability as _;
use toolkit::{ClientHub, Gear, GearCtx};
use toolkit_db::{ConnectOpts, connect_db, legacy::DBProvider};
use uuid::Uuid;

use super::{INSTANCE_SUFFIX, LicenseEnforcement};

struct StaticConfigProvider {
    root: serde_json::Value,
}

impl ConfigProvider for StaticConfigProvider {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.root.get(gear)
    }
}

fn config() -> StaticConfigProvider {
    StaticConfigProvider {
        root: json!({ "license-enforcement": { "config": { "vendor": "acme", "priority": 7 } } }),
    }
}

/// The runtime publishes the SDK's types and the configured plugin instance.
#[test]
fn the_manifest_publishes_the_sdk_types_and_the_resolver_plugin_instance() {
    let manifest = LicenseEnforcement::default()
        .descriptor()
        .build_gts_manifest(&config())
        .expect("manifest");
    let (id, document) =
        PluginV1::<LicenseResolverPluginSpecV1>::build_registration(INSTANCE_SUFFIX, "acme", 7)
            .expect("instance");
    let documents = manifest.documents();
    assert!(
        documents
            .iter()
            .any(|(gts_id, d)| gts_id.as_ref() == id.as_ref() && *d == document),
        "{documents:?}"
    );
    assert!(
        documents
            .iter()
            .any(|(gts_id, _)| gts_id.as_ref() == RecipientProjectionV1::TYPE_ID),
        "{documents:?}"
    );
}

/// `init` binds the backend client to the admitted instance; the hub holds no
/// registry client.
#[tokio::test]
async fn init_binds_the_admitted_resolver_plugin_instance() {
    let manifest = LicenseEnforcement::default()
        .descriptor()
        .build_gts_manifest(&config())
        .expect("manifest");
    let hub = Arc::new(ClientHub::new());
    hub.register::<dyn AuthZResolverApi>(Arc::new(crate::test_support::AllowAuthZ));
    let db = connect_db(
        "sqlite::memory:",
        ConnectOpts {
            max_conns: Some(1),
            min_conns: Some(1),
            ..ConnectOpts::default()
        },
    )
    .await
    .expect("in-memory sqlite");
    hub.for_gear(LicenseEnforcement::MODULE_NAME)
        .install_binding::<dyn tenant_resolver_sdk::PlatformTenantResolverApi>("tenant-resolver")
        .expect("tenant resolver binding");
    let ctx = GearCtx::new(
        LicenseEnforcement::MODULE_NAME,
        Uuid::from_u128(1),
        Arc::new(config()),
        Arc::clone(&hub),
        CancellationToken::new(),
    )
    .with_gts_publication_manifest_for_test(Arc::new(manifest))
    .with_db(DBProvider::new(db));

    LicenseEnforcement::default()
        .init(&ctx)
        .await
        .expect("init with no registry client in the hub");

    let (id, _) =
        PluginV1::<LicenseResolverPluginSpecV1>::build_registration(INSTANCE_SUFFIX, "acme", 7)
            .expect("instance");
    assert!(
        hub.try_get_scoped::<dyn LicenseResolverPluginClient>(&ClientScope::gts_id(id.as_ref()))
            .is_some()
    );
}
