use std::sync::Arc;

use license_resolver_sdk::{LicenseResolverPluginClient, LicenseResolverPluginSpecV1};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientScope;
use toolkit::config::ConfigProvider;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationCapability;
use toolkit::{ClientHub, Gear, GearCtx};
use uuid::Uuid;

use super::{INSTANCE_SUFFIX, StaticLicensePlugin};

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
        root: json!({ "static-license-plugin": { "config": { "vendor": "acme", "priority": 7 } } }),
    }
}

/// A context as the runtime hands it to `init`: the admitted manifest attached.
fn make_ctx(hub: Arc<ClientHub>) -> GearCtx {
    let manifest = StaticLicensePlugin::default()
        .descriptor()
        .build_gts_manifest(&config())
        .expect("manifest");
    GearCtx::new(
        StaticLicensePlugin::MODULE_NAME,
        Uuid::from_u128(1),
        Arc::new(config()),
        hub,
        CancellationToken::new(),
    )
    .with_gts_publication_manifest_for_test(Arc::new(manifest))
}

fn instance_id() -> String {
    PluginV1::<LicenseResolverPluginSpecV1>::build_registration(INSTANCE_SUFFIX, "acme", 7)
        .expect("instance")
        .0
        .to_string()
}

/// The runtime publishes exactly the configured instance, before `init`.
#[test]
fn the_manifest_is_the_configured_instance() {
    let manifest = StaticLicensePlugin::default()
        .descriptor()
        .build_gts_manifest(&config())
        .expect("manifest");
    let (_, expected) =
        PluginV1::<LicenseResolverPluginSpecV1>::build_registration(INSTANCE_SUFFIX, "acme", 7)
            .expect("instance");
    assert_eq!(
        manifest.documents(),
        [(
            types_registry_sdk::GtsId::try_new(&instance_id()).expect("id"),
            expected
        )]
    );
}

#[tokio::test]
async fn init_binds_the_admitted_instance_without_a_registry_client() {
    let hub = Arc::new(ClientHub::new());
    StaticLicensePlugin::default()
        .init(&make_ctx(Arc::clone(&hub)))
        .await
        .expect("init with no registry client in the hub");

    assert!(
        hub.try_get_scoped::<dyn LicenseResolverPluginClient>(&ClientScope::gts_id(&instance_id()))
            .is_some(),
        "the scoped client is bound under the instance"
    );
}

#[tokio::test]
async fn init_fails_without_an_admitted_manifest() {
    let ctx = GearCtx::new(
        StaticLicensePlugin::MODULE_NAME,
        Uuid::from_u128(1),
        Arc::new(config()),
        Arc::new(ClientHub::new()),
        CancellationToken::new(),
    );
    StaticLicensePlugin::default()
        .init(&ctx)
        .await
        .expect_err("nothing to bind before publication");
}

/// An invalid rule set fails the publication, so nothing reaches the registry.
#[test]
fn an_invalid_rule_fails_the_manifest() {
    let config = StaticConfigProvider {
        root: json!({ "static-license-plugin": { "config": { "grants": [{
            "resource_type": "not-a-gts-id",
            "subject_type": "gts.cf.core.lic.subj.v1~acme.app.lic.user.v1~"
        }] } } }),
    };
    StaticLicensePlugin::default()
        .descriptor()
        .build_gts_manifest(&config)
        .expect_err("an invalid rule must not be published");
}
