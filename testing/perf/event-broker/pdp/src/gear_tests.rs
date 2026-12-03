// Derived from PR #6172 (eb-oop-showcase); keep on merge: the trimmed perf-pdp is the deliverable.
//! The publication boundary: the runtime publishes the configured instance
//! before `init`; `init` binds the scoped client to the admitted manifest.

use std::sync::Arc;

use authz_resolver_sdk::{AuthZResolverPluginClient, AuthZResolverPluginSpecV1};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use toolkit::Gear;
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::config::ConfigProvider;
use toolkit::context::GearCtx;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationCapability;
use uuid::{Uuid, uuid};

use super::PerfPdpGear;

const SEGMENT: &str = "cf.perf.pdp.plugin.v1";

const INSTANCE_ID: Uuid = uuid!("5e1f0c3a-7b2d-4e8f-9a6c-0d4b2e7f1a93");

/// The gear configuration the runtime hands over, by gear name.
struct GearConfigs(serde_json::Value);

impl ConfigProvider for GearConfigs {
    fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
        self.0.get(gear)
    }
}

fn config(priority: i16) -> GearConfigs {
    GearConfigs(json!({
        PerfPdpGear::MODULE_NAME: {
            "config": { "vendor": "eb-perf", "priority": priority }
        }
    }))
}

fn ctx(hub: &Arc<ClientHub>, priority: i16) -> GearCtx {
    GearCtx::new(
        PerfPdpGear::MODULE_NAME,
        INSTANCE_ID,
        Arc::new(config(priority)),
        Arc::clone(hub),
        CancellationToken::new(),
    )
}

fn instance(priority: i16) -> (String, serde_json::Value) {
    let (id, content) =
        PluginV1::<AuthZResolverPluginSpecV1>::build_registration(SEGMENT, "eb-perf", priority)
            .expect("plugin instance serializes");
    (id.as_ref().to_owned(), content)
}

fn bound(hub: &ClientHub, id: &str) -> bool {
    hub.try_get_scoped::<dyn AuthZResolverPluginClient>(&ClientScope::gts_id(id))
        .is_some()
}

/// Without an admitted manifest (outside the runtime) `init` fails and binds
/// nothing.
#[tokio::test]
async fn test_init_without_an_admitted_manifest_binds_nothing() {
    let hub = Arc::new(ClientHub::new());

    let err = PerfPdpGear::default()
        .init(&ctx(&hub, 7))
        .await
        .unwrap_err();

    assert!(
        format!("{err:#}").contains("admitted GTS manifest"),
        "{err:#}"
    );
    assert!(!bound(&hub, &instance(7).0));
}

/// The manifest is the configured instance, without `init`.
#[test]
fn test_the_manifest_is_the_configured_instance() {
    let gear = PerfPdpGear::default();
    let manifest = gear.descriptor().build_gts_manifest(&config(7)).unwrap();

    let id =
        "gts.cf.toolkit.plugins.plugin.v1~cf.core.authz_resolver.plugin.v1~cf.perf.pdp.plugin.v1";
    assert_eq!(
        manifest.documents(),
        [(
            types_registry_sdk::GtsId::try_new(id).unwrap(),
            json!({
                "id": id,
                "vendor": "eb-perf",
                "priority": 7,
                "properties": {},
            })
        )]
    );
    assert_eq!(manifest.publisher_name(), "perf-pdp");
    assert_eq!(manifest.publisher_version(), env!("CARGO_PKG_VERSION"));
}

/// A host that gives the gear no configuration publishes vendor `eb-perf` at
/// priority 100.
#[test]
fn test_the_manifest_without_a_gear_config_is_the_default_instance() {
    let gear = PerfPdpGear::default();
    let manifest = gear
        .descriptor()
        .build_gts_manifest(&GearConfigs(json!({})))
        .unwrap();

    let id =
        "gts.cf.toolkit.plugins.plugin.v1~cf.core.authz_resolver.plugin.v1~cf.perf.pdp.plugin.v1";
    assert_eq!(
        manifest.documents(),
        [(
            types_registry_sdk::GtsId::try_new(id).unwrap(),
            json!({
                "id": id,
                "vendor": "eb-perf",
                "priority": 100,
                "properties": {},
            })
        )]
    );
}

#[tokio::test]
async fn test_init_binds_the_admitted_instance() {
    let hub = Arc::new(ClientHub::new());
    let gear = PerfPdpGear::default();
    let manifest = Arc::new(gear.descriptor().build_gts_manifest(&config(7)).unwrap());

    gear.init(&ctx(&hub, 7).with_gts_publication_manifest_for_test(manifest))
        .await
        .expect("init with an admitted manifest");

    assert!(bound(&hub, &instance(7).0));
}
