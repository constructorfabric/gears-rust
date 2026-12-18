#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! Construct's GTS publication against the real registry.
//!
//! The runtime publishes each gear's manifest before any application `init`.
//! This test builds the manifest the runtime builds for `construct` and admits
//! it through the registry's local client over an isolated database, seeded
//! with the platform permission base only, never the process-wide inventory,
//! so a document admits only through its owner's publication.
//!
//! The manifest reads no configuration: it is the two crate collectors
//! (`construct` and `construct-sdk`), so it is the same under every
//! configuration.

use serde_json::{Value, json};
use toolkit::ConfigProvider;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability};
use types_registry::testing::TestRegistry;
use types_registry_sdk::Reconciliation;

use construct::ConstructGear;

const PERMISSION_BASE: &str = "gts.cf.toolkit.authz.permission.v1~";

/// A whole-process configuration: `gears.<name>.config`.
struct Config(Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        self.0.get(gear)
    }
}

fn manifest(config: &Config) -> GtsManifest {
    ConstructGear::default()
        .descriptor()
        .build_gts_manifest(config)
        .expect("the manifest builds")
}

/// Construct owns the connector record types and its permission catalogue,
/// and they all admit on a registry that holds nothing but the permission
/// base.
#[tokio::test]
async fn the_construct_manifest_admits_on_an_isolated_registry() {
    let registry = TestRegistry::new(&[PERMISSION_BASE])
        .await
        .expect("registry with platform bases");
    let manifest = manifest(&Config(json!({ "construct": { "config": {} } })));
    assert_eq!(manifest.publisher_name(), "construct");
    assert_eq!(manifest.publisher_version(), env!("CARGO_PKG_VERSION"));
    let documents = manifest.documents();
    let ids: Vec<&str> = documents.iter().map(|(id, _)| id.as_ref()).collect();
    for record_type in construct_sdk::gts::RECORD_TYPES {
        assert!(
            ids.contains(&record_type),
            "{record_type} is published: {ids:?}"
        );
    }
    assert_eq!(
        ids.iter()
            .filter(|id| id.starts_with(PERMISSION_BASE))
            .count(),
        14,
        "every construct permission is published: {ids:?}"
    );
    assert_eq!(
        documents.len(),
        construct_sdk::gts::RECORD_TYPES.len() + 14,
        "construct publishes nothing else: {ids:?}"
    );

    let cold = registry
        .publish_manifest(&manifest)
        .await
        .expect("construct admits");
    assert!(
        matches!(cold, Reconciliation::Reconciled(_)),
        "a cold registry admits the manifest: {cold:?}"
    );
    registry.verify_active(&manifest).await.unwrap();

    // Publishing again submits nothing.
    let again = registry
        .publish_manifest(&manifest)
        .await
        .expect("construct admits");
    assert!(
        matches!(again, Reconciliation::UpToDate),
        "the same manifest is up to date: {again:?}"
    );
}

/// The manifest is built from the crate collectors only: another
/// configuration publishes the same documents.
#[test]
fn the_manifest_does_not_depend_on_the_configuration() {
    let empty = manifest(&Config(json!({})));
    let configured = manifest(&Config(json!({
        "construct": { "config": { "personalization_default": false } }
    })));

    assert_eq!(empty.documents(), configured.documents());
}
