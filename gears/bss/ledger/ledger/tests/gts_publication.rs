#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! The ledger's GTS publication against the real registry.
//!
//! The runtime publishes each gear's manifest before any application `init`.
//! This test builds the manifest the runtime builds for `bss-ledger` and admits
//! it through the registry's local client over an isolated database — seeded
//! with the two platform base types only, never the process-wide inventory, so
//! a document admits only through its owner's publication. The publications
//! that depend on the ledger's (the rate-provider family) are tested in
//! `bss-rate-provider`.

use serde_json::{Value, json};
use toolkit::ConfigProvider;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability};
use types_registry::testing::TestRegistry;

use bss_ledger::module::BssLedgerGear;

const PERMISSION_BASE: &str = "gts.cf.toolkit.authz.permission.v1~";
const PLUGIN_BASE: &str = "gts.cf.toolkit.plugins.plugin.v1~";
const COMPOSITE_SPEC: &str = "gts.cf.toolkit.plugins.plugin.v1~cf.bss.rate_provider.plugin.v1~";

/// A whole-process configuration: `gears.<name>.config`.
struct Config(Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        self.0.get(gear)
    }
}

/// The ledger's own configuration: its manifest reads none of it.
fn ledger_config() -> Config {
    Config(json!({ "bss-ledger": { "config": {} } }))
}

fn manifest(gear: &dyn GtsPublicationCapability, config: &Config) -> GtsManifest {
    gear.descriptor()
        .build_gts_manifest(config)
        .expect("the manifest builds")
}

/// The ledger owns its permission catalog, the composite plugin spec and its
/// authz-label stub schemas, and they all admit on a registry that holds
/// nothing but the platform bases.
#[tokio::test]
async fn the_ledger_manifest_admits_on_an_isolated_registry() {
    let registry = TestRegistry::new(&[PERMISSION_BASE, PLUGIN_BASE])
        .await
        .expect("registry with platform bases");
    let ledger = manifest(&BssLedgerGear::default(), &ledger_config());
    let ids: Vec<&str> = ledger
        .documents()
        .iter()
        .map(|(id, _)| id.as_ref())
        .collect();
    assert!(ids.contains(&COMPOSITE_SPEC), "{ids:?}");
    assert_eq!(
        ids.iter()
            .filter(|id| id.starts_with(PERMISSION_BASE))
            .count(),
        25,
        "every ledger permission is published"
    );
    for label in bss_ledger::authz::labels::ALL {
        assert!(ids.contains(label), "label {label} is published: {ids:?}");
    }

    registry
        .publish_manifest(&ledger)
        .await
        .expect("the ledger manifest admits");
    registry.verify_active(&ledger).await.unwrap();
}
