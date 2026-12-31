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
//! the platform bases only, never the process-wide inventory, so a document
//! admits only through its owner's publication.

use serde_json::{Value, json};
use toolkit::ConfigProvider;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability};
use types_registry::testing::TestRegistry;
use types_registry_sdk::GtsId;

use bss_pricing::module::BssPricingGear;
use bss_products::gear::BssProductsGear;

const PERMISSION_BASE: &str = "gts.cf.toolkit.authz.permission.v1~";
/// The bases of the event contract: a broker publishes them, or an embedded registry seeds them
/// from the linked inventory.
const TOPIC_BASE: &str = "gts.cf.core.events.topic.v1~";
const EVENT_BASE: &str = "gts.cf.core.events.event.v1~";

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

/// The gear's one topic and its five event types (D-576, P-D-288).
const EVENT_DOCUMENTS: usize = 6;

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
        ids.iter()
            .filter(|id| id.starts_with(TOPIC_BASE) || id.starts_with(EVENT_BASE))
            .count(),
        EVENT_DOCUMENTS,
        "the topic and every event type are published: {ids:?}"
    );
    assert_eq!(
        manifest.len(),
        labels.len() + permissions + EVENT_DOCUMENTS,
        "the manifest holds the labels, the permissions and the event contract only: {ids:?}"
    );
}

/// Each gear owns its permission catalog, its authz-label stub schemas and its
/// event contract, and both publications admit concurrently on a registry that
/// holds nothing but the bases they derive from.
#[tokio::test]
async fn the_catalog_family_admits_under_concurrent_publication() {
    let registry = TestRegistry::new(&[PERMISSION_BASE, TOPIC_BASE, EVENT_BASE])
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
