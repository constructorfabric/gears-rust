//! The publication boundary: the runtime publishes the config-only instance
//! before `init`, and `init` binds the scoped client to the admitted
//! manifest. Nothing binds without an admitted manifest.

use std::sync::Arc;

use authn_resolver_sdk::{AuthNResolverPluginBackend, AuthNResolverPluginSpecV1};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::contracts::Gear;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability as _};
use toolkit::{ConfigProvider, GearCtx};

use super::SyntheticAuthNPlugin;

const INSTANCE: &str = "cf.builtin.synthetic_authn_resolver.plugin.v1";

struct FixedConfig(Option<Value>);

impl ConfigProvider for FixedConfig {
    fn get_gear_config(&self, _gear: &str) -> Option<&Value> {
        self.0.as_ref()
    }
}

fn config_of(config: Option<&Value>) -> FixedConfig {
    FixedConfig(config.map(|config| json!({ "config": config })))
}

fn instance_id() -> String {
    PluginV1::<AuthNResolverPluginSpecV1>::build_registration(INSTANCE, "", 0)
        .unwrap()
        .0
        .as_ref()
        .to_owned()
}

fn bound(hub: &ClientHub) -> bool {
    hub.try_get_scoped::<dyn AuthNResolverPluginBackend>(&ClientScope::gts_id(&instance_id()))
        .is_some()
}

fn manifest(config: &Value) -> GtsManifest {
    SyntheticAuthNPlugin::default()
        .descriptor()
        .build_gts_manifest(&config_of(Some(config)))
        .expect("manifest")
}

fn ctx(hub: &Arc<ClientHub>, config: Option<&Value>, admitted: Option<GtsManifest>) -> GearCtx {
    let ctx = GearCtx::new(
        "synthetic-authn-plugin",
        uuid::Uuid::new_v4(),
        Arc::new(config_of(config)),
        Arc::clone(hub),
        CancellationToken::new(),
    );
    match admitted {
        Some(manifest) => ctx.with_gts_publication_manifest_for_test(Arc::new(manifest)),
        None => ctx,
    }
}

#[test]
fn the_manifest_is_the_configured_instance() {
    let manifest = manifest(&json!({ "vendor": "cf", "priority": 7, "token_prefix": "perf" }));

    let documents = manifest.documents();
    assert_eq!(documents.len(), 1);
    assert_eq!(documents[0].0.id(), instance_id());
    assert_eq!(manifest.publisher_name(), "synthetic-authn-plugin");
}

#[tokio::test]
async fn init_binds_the_admitted_instance() {
    let config = json!({ "token_prefix": "perf" });
    let hub = Arc::new(ClientHub::new());

    SyntheticAuthNPlugin::default()
        .init(&ctx(&hub, Some(&config), Some(manifest(&config))))
        .await
        .expect("init with an admitted manifest");

    assert!(bound(&hub));
}

#[tokio::test]
async fn init_without_an_admitted_manifest_binds_nothing() {
    let config = json!({ "token_prefix": "perf" });
    let hub = Arc::new(ClientHub::new());

    let error = SyntheticAuthNPlugin::default()
        .init(&ctx(&hub, Some(&config), None))
        .await
        .unwrap_err();

    assert!(
        format!("{error:#}").contains("admitted GTS manifest"),
        "{error:#}"
    );
    assert!(!bound(&hub));
}

/// The plugin accepts nothing that nobody configured.
#[tokio::test]
async fn init_fails_without_a_prefix() {
    let admitted = manifest(&json!({ "token_prefix": "perf" }));
    for config in [None, Some(json!({})), Some(json!({ "token_prefix": "" }))] {
        let hub = Arc::new(ClientHub::new());
        SyntheticAuthNPlugin::default()
            .init(&ctx(&hub, config.as_ref(), Some(admitted.clone())))
            .await
            .expect_err("no prefix, no plugin");
        assert!(!bound(&hub));
    }
}
