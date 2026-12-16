//! Publication and binding: the runtime publishes the configured instance
//! before `init`, and `init` binds the backend to it without a registry client.

#![allow(clippy::expect_used)]

use std::sync::Arc;

use serde_json::json;
use tokio_util::sync::CancellationToken;
use toolkit::client_hub::ClientScope;
use toolkit::config::ConfigProvider;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationCapability as _;
use toolkit::{ClientHub, Gear, GearCtx};
use usage_collector_sdk::{UsageCollectorPluginSpecV1, UsageCollectorPluginV1};
use uuid::Uuid;

use super::{INSTANCE_SUFFIX, NoopUsageCollectorPlugin};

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
        root: json!({ "noop-usage-collector-plugin": { "config": { "vendor": "acme", "priority": 7 } } }),
    }
}

fn instance_id() -> String {
    PluginV1::<UsageCollectorPluginSpecV1>::build_registration(INSTANCE_SUFFIX, "acme", 7)
        .expect("instance")
        .0
        .to_string()
}

/// The runtime publishes exactly the configured instance, before `init`.
#[test]
fn the_manifest_is_the_configured_instance() {
    let manifest = NoopUsageCollectorPlugin
        .descriptor()
        .build_gts_manifest(&config())
        .expect("manifest");
    let (_, expected) =
        PluginV1::<UsageCollectorPluginSpecV1>::build_registration(INSTANCE_SUFFIX, "acme", 7)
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
    let manifest = NoopUsageCollectorPlugin
        .descriptor()
        .build_gts_manifest(&config())
        .expect("manifest");
    let ctx = GearCtx::new(
        NoopUsageCollectorPlugin::MODULE_NAME,
        Uuid::from_u128(1),
        Arc::new(config()),
        Arc::clone(&hub),
        CancellationToken::new(),
    )
    .with_gts_publication_manifest_for_test(Arc::new(manifest));

    NoopUsageCollectorPlugin
        .init(&ctx)
        .await
        .expect("init with no registry client in the hub");

    assert!(
        hub.try_get_scoped::<dyn UsageCollectorPluginV1>(&ClientScope::gts_id(&instance_id()))
            .is_some(),
        "the scoped client is bound under the instance"
    );
}

#[tokio::test]
async fn init_fails_without_an_admitted_manifest() {
    let ctx = GearCtx::new(
        NoopUsageCollectorPlugin::MODULE_NAME,
        Uuid::from_u128(1),
        Arc::new(config()),
        Arc::new(ClientHub::new()),
        CancellationToken::new(),
    );
    NoopUsageCollectorPlugin
        .init(&ctx)
        .await
        .expect_err("nothing to bind before publication");
}
