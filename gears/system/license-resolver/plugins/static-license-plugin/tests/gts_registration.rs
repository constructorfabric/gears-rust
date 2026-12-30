//! Validates the licensing surface against the real registry: the licensing
//! types and the plugin instance are admitted in the order their gears publish
//! them, on an isolated database that holds the plugin base only, never the
//! process-wide inventory.
//!
//! The server's startup path is covered by `testing/e2e/gears/license_resolver`.

#![allow(clippy::expect_used)]

use gts::{GtsSchema, GtsTypeId};
use license_resolver_sdk::LicenseResolverPluginSpecV1;
use license_resolver_sdk::gts::{LicenseResourceV1, LicenseSubjectV1};
use serde_json::{Value, json};
use static_license_plugin::gear::{INSTANCE_SUFFIX, StaticLicensePlugin};
use toolkit::ConfigProvider;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability};
use toolkit_security::PlatformSecurityContext;
use types_registry::testing::TestRegistry;
use types_registry_sdk::{
    EntityField, FieldSelection, GtsId, LifecycleStatus, PlatformTypesRegistryApiExt,
    PublisherContext, ReadOptions, Reconciliation,
};

const PLUGIN_BASE: &str = "gts.cf.toolkit.plugins.plugin.v1~";
const VENDOR: &str = "constructorfabric";
const PRIORITY: i16 = 100;

/// A whole-process configuration: `gears.<name>.config`.
struct Config(Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        self.0.get(gear)
    }
}

/// The manifest the runtime publishes for the plugin.
fn plugin_manifest() -> GtsManifest {
    StaticLicensePlugin::default()
        .descriptor()
        .build_gts_manifest(&Config(json!({
            "static-license-plugin": { "config": { "vendor": VENDOR, "priority": PRIORITY } }
        })))
        .expect("the manifest builds")
}

/// A registry holding what the license-resolver gear publishes: the SDK's
/// licensing types and plugin spec.
async fn registry_with_the_licensing_types() -> TestRegistry {
    let registry = TestRegistry::new(&[PLUGIN_BASE])
        .await
        .expect("a registry with the plugin base");
    let declarations: Vec<(GtsId, Value)> = license_resolver_sdk::gts_declarations()
        .into_iter()
        .map(|(id, document)| {
            (
                GtsId::try_new(&id).expect("a declared GTS id"),
                serde_json::from_str(&document).expect("a declaration is JSON"),
            )
        })
        .collect();
    let publisher = PublisherContext {
        name: "license-resolver".to_owned(),
        version: env!("CARGO_PKG_VERSION").parse().expect("a version"),
    };
    let cold = registry
        .publish(publisher, &declarations)
        .await
        .expect("the licensing types admit");
    assert!(matches!(cold, Reconciliation::Reconciled(_)), "{cold:?}");
    registry
}

async fn assert_active(registry: &TestRegistry, id: &str) {
    let status = registry
        .status(&GtsId::try_new(id).expect("a GTS id"))
        .await
        .unwrap_or_else(|error| panic!("{id} must be registered: {error}"));
    assert_eq!(status, LifecycleStatus::Active, "{id}");
}

fn plugin_instance() -> (gts::GtsInstanceId, Value) {
    PluginV1::<LicenseResolverPluginSpecV1>::build_registration(
        INSTANCE_SUFFIX,
        VENDOR.to_owned(),
        PRIORITY,
    )
    .expect("plugin registration payload builds")
}

#[tokio::test]
async fn the_licensing_surface_is_admitted() {
    let registry = registry_with_the_licensing_types().await;
    let manifest = plugin_manifest();
    let (instance_id, instance_json) = plugin_instance();
    let published: Vec<(&str, &Value)> = manifest
        .documents()
        .iter()
        .map(|(id, document)| (id.as_ref(), document))
        .collect();
    assert_eq!(
        published,
        [(instance_id.as_ref(), &instance_json)],
        "the plugin publishes its configured instance and nothing else"
    );

    let cold = registry
        .publish_manifest(&manifest)
        .await
        .expect("the plugin instance admits");
    assert!(matches!(cold, Reconciliation::Reconciled(_)), "{cold:?}");

    for type_id in [
        <LicenseSubjectV1<()> as GtsSchema>::TYPE_ID,
        <LicenseResourceV1<()> as GtsSchema>::TYPE_ID,
        LicenseResolverPluginSpecV1::TYPE_ID,
    ] {
        assert_active(&registry, type_id).await;
    }
    assert_active(&registry, instance_id.as_ref()).await;

    let again = registry
        .publish_manifest(&manifest)
        .await
        .expect("the plugin instance admits again");
    assert!(matches!(again, Reconciliation::UpToDate), "{again:?}");
}

/// The instance carries what the gateway selects on: without a matching vendor
/// the gateway finds no backend and every check fails closed.
#[test]
fn the_plugin_instance_advertises_its_vendor_and_priority() {
    let (instance_id, instance_json) = plugin_instance();

    assert!(
        instance_id
            .as_ref()
            .starts_with(LicenseResolverPluginSpecV1::TYPE_ID),
        "the instance must be declared from the license resolver plugin spec: {instance_id}"
    );
    assert_eq!(
        instance_json.get("vendor").and_then(|v| v.as_str()),
        Some(VENDOR)
    );
    assert_eq!(
        instance_json
            .get("priority")
            .and_then(serde_json::Value::as_i64),
        Some(i64::from(PRIORITY))
    );
}

/// The Resource base must reach the registry carrying its trait schema — the
/// gateway reads `admitted_subjects` off the resolved chain, so a base stored
/// without it would make every check inadmissible.
#[tokio::test]
async fn the_registered_resource_base_carries_the_admitted_subjects_trait() {
    let registry = registry_with_the_licensing_types().await;

    let base = registry
        .platform()
        .get_type_schema(
            &PlatformSecurityContext::outbound_marker(),
            &GtsTypeId::new(<LicenseResourceV1<()> as GtsSchema>::TYPE_ID),
            ReadOptions::new().with_projection(FieldSelection::with(&[EntityField::Content])),
        )
        .await
        .expect("the Resource licensing base is registered");
    let content = base.content.expect("the content was selected");
    assert!(
        content
            .pointer("/x-gts-traits-schema/properties/admitted_subjects")
            .is_some(),
        "the registered Resource base must declare admitted_subjects: {content:#}"
    );
}
