#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! The catalog family's GTS publication against the real registry (T38c).
//!
//! The runtime publishes each gear's manifest before any application `init`.
//! These tests build the manifests the runtime builds for `bss-pricing` and
//! `bss-products` (a Pricing host always carries Products) and admit them
//! through the registry's local client over an isolated database — seeded with
//! the platform permission base only, never the process-wide inventory, so a
//! document admits only through its owner's publication.

use serde_json::{Value, json};
use toolkit::ConfigProvider;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability};
use types_registry::testing::TestRegistry;
use types_registry_sdk::GtsId;

use bss_pricing::module::BssPricingGear;
use bss_products::gear::BssProductsGear;

const PERMISSION_BASE: &str = "gts.cf.toolkit.authz.permission.v1~";

/// Neither gear needs configuration to publish.
struct NoConfig(Value);

impl ConfigProvider for NoConfig {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        self.0.get(gear)
    }
}

fn manifest(gear: &dyn GtsPublicationCapability) -> GtsManifest {
    gear.descriptor()
        .build_gts_manifest(&NoConfig(json!({})))
        .expect("the manifest builds")
}

fn assert_owns(manifest: &[(GtsId, Value)], labels: &[&str], permissions: usize) {
    let ids: Vec<&str> = manifest.iter().map(|(id, _)| id.as_ref()).collect();
    for label in labels {
        assert!(ids.contains(label), "label {label} is published: {ids:?}");
    }
    assert_eq!(
        ids.iter()
            .filter(|id| id.starts_with(PERMISSION_BASE))
            .count(),
        permissions,
        "every permission is published: {ids:?}"
    );
    assert_eq!(
        manifest.len(),
        labels.len() + permissions,
        "the manifest holds the labels and permissions only: {ids:?}"
    );
}

/// Each gear owns its permission catalog and its authz-label stub schemas, and
/// both publications admit concurrently on a registry that holds nothing but
/// the permission base.
#[tokio::test]
async fn the_catalog_family_admits_under_concurrent_publication() {
    let registry = TestRegistry::new(&[PERMISSION_BASE])
        .await
        .expect("registry with platform bases");
    let pricing = manifest(&BssPricingGear::default());
    let products = manifest(&BssProductsGear::default());
    assert_owns(pricing.documents(), bss_pricing::authz::labels::ALL, 23);
    assert_owns(products.documents(), bss_products::authz::labels::ALL, 18);

    let (a, b) = tokio::join!(
        registry.publish_manifest(&pricing),
        registry.publish_manifest(&products)
    );
    a.expect("pricing");
    b.expect("products");
    for manifest in [&pricing, &products] {
        registry.verify_active(manifest).await.unwrap();
    }
}
