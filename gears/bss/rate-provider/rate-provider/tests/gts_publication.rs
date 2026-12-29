#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "integration tests: a failed fixture or assertion step is a test failure"
)]
//! The rate-provider family's GTS publication against the real registry.
//!
//! The runtime publishes each gear's manifest before any application `init`.
//! These tests build the manifests the runtime builds for `bss-rate-provider`,
//! its ECB / http-json source plugins and `bss-ledger` (the owner of the
//! composite-plugin spec the core gear's composite instance belongs to), and
//! admit them through the registry's local client over an isolated database —
//! seeded with the two platform base types only, never the process-wide
//! inventory, so a document admits only through its owner's publication.

use serde_json::{Value, json};
use toolkit::ConfigProvider;
use toolkit::gts_publication::{GtsManifest, GtsPublicationCapability};
use types_registry::testing::TestRegistry;
use types_registry_sdk::item_failure::context::DEPENDENCY_ID;
use types_registry_sdk::{AdmissionFailure, GtsId, ReconcileOutcome, ReconcilePendingCause};

use bss_ledger::module::BssLedgerGear;
use bss_rate_provider::module::BssRateProviderGear;
use bss_rate_provider_ecb_plugin::gear::EcbRateProviderPlugin;
use bss_rate_provider_http_json_plugin::gear::HttpJsonRateProviderPlugin;

const PERMISSION_BASE: &str = "gts.cf.toolkit.authz.permission.v1~";
const PLUGIN_BASE: &str = "gts.cf.toolkit.plugins.plugin.v1~";
const COMPOSITE_SPEC: &str = "gts.cf.toolkit.plugins.plugin.v1~cf.bss.rate_provider.plugin.v1~";
const SOURCE_SPEC: &str = "gts.cf.toolkit.plugins.plugin.v1~cf.bss.rate_provider_source.plugin.v1~";

/// A whole-process configuration: `gears.<name>.config`.
struct Config(Value);

impl ConfigProvider for Config {
    fn get_gear_config(&self, gear: &str) -> Option<&Value> {
        self.0.get(gear)
    }
}

/// Every rate-provider gear configured, as an FX deployment configures them.
fn fx_config() -> Config {
    Config(json!({
        "bss-ledger": { "config": {} },
        "bss-rate-provider": { "config": { "vendor": "cf.bss", "source_vendor": "cf.bss" } },
        "bss-rate-provider-ecb-plugin": { "config": { "vendor": "cf.bss", "priority": 100 } },
        "bss-rate-provider-http-json-plugin": { "config": {
            "id": "bank-x",
            "vendor": "cf.bss",
            "priority": 200,
            "base_url": "https://feed.example/rates",
            "mapping": { "base": "EUR", "rates": "rates", "rate": "value", "as_of": "date" }
        } },
    }))
}

fn manifest(gear: &dyn GtsPublicationCapability, config: &Config) -> GtsManifest {
    gear.descriptor()
        .build_gts_manifest(config)
        .expect("the manifest builds")
}

/// The four publishers of an FX deployment publish concurrently, as the
/// runtime does: the composite instance waits for the ledger's spec and the
/// source instances for the core gear's, and every document is admitted.
#[tokio::test]
async fn the_fx_family_admits_under_concurrent_publication() {
    let registry = TestRegistry::new(&[PERMISSION_BASE, PLUGIN_BASE])
        .await
        .expect("registry with platform bases");
    let config = fx_config();
    let ledger = manifest(&BssLedgerGear::default(), &config);
    let core = manifest(&BssRateProviderGear, &config);
    let ecb = manifest(&EcbRateProviderPlugin, &config);
    let http_json = manifest(&HttpJsonRateProviderPlugin, &config);
    assert!(
        core.documents()
            .iter()
            .any(|(id, _)| id.as_ref() == SOURCE_SPEC)
    );
    assert!(
        core.documents()
            .iter()
            .any(|(id, _)| id.as_ref().starts_with(COMPOSITE_SPEC) && !id.is_type())
    );
    assert_eq!(ecb.documents().len(), 1);
    assert_eq!(http_json.documents().len(), 1);

    let (a, b, c, d) = tokio::join!(
        registry.publish_manifest(&ledger),
        registry.publish_manifest(&core),
        registry.publish_manifest(&ecb),
        registry.publish_manifest(&http_json)
    );
    a.expect("ledger");
    b.expect("core");
    c.expect("ecb");
    d.expect("http-json");
    for manifest in [&ledger, &core, &ecb, &http_json] {
        registry.verify_active(manifest).await.unwrap();
    }
}

/// The composite instance belongs to the ledger's spec: a configured core gear
/// without the ledger is not admitted until a ledger publication supplied it.
#[tokio::test]
async fn the_composite_needs_the_ledger_owned_spec() {
    let registry = TestRegistry::new(&[PERMISSION_BASE, PLUGIN_BASE])
        .await
        .expect("registry with platform bases");
    let config = fx_config();
    let core = manifest(&BssRateProviderGear, &config);

    let report = registry.reconcile_until_stalled(&core).await.unwrap();
    let source_spec = GtsId::try_new(SOURCE_SPEC).unwrap();
    assert!(
        matches!(
            report.outcomes.get(&source_spec),
            Some(ReconcileOutcome::Admitted)
        ),
        "the core gear's own spec admits: {report:?}"
    );
    let (composite, _) = core
        .documents()
        .iter()
        .find(|(id, _)| id.as_ref().starts_with(COMPOSITE_SPEC) && !id.is_type())
        .expect("the configured core gear publishes its composite");
    let Some(ReconcileOutcome::Pending(ReconcilePendingCause::Dependency(cause))) =
        report.outcomes.get(composite)
    else {
        panic!("the composite waits for a dependency: {report:?}");
    };
    let failure = AdmissionFailure::from_canonical(cause)
        .unwrap_or_else(|| panic!("the dependency cause is an admission failure: {cause:?}"));
    assert_eq!(
        failure.context(DEPENDENCY_ID),
        Some(COMPOSITE_SPEC),
        "the missing dependency is the ledger-owned spec: {failure:?}"
    );

    registry
        .publish_manifest(&manifest(&BssLedgerGear::default(), &config))
        .await
        .expect("the ledger manifest admits");
    registry
        .publish_manifest(&core)
        .await
        .expect("the composite admits once its type is there");
}

/// Unconfigured rate-provider gears are inert: the core gear publishes only
/// the source spec it owns, the plugins nothing.
#[tokio::test]
async fn unconfigured_rate_provider_gears_publish_only_owned_types() {
    let empty = Config(json!({}));
    let core = manifest(&BssRateProviderGear, &empty);
    assert_eq!(
        core.documents()
            .iter()
            .map(|(id, _)| id.as_ref())
            .collect::<Vec<_>>(),
        vec![SOURCE_SPEC]
    );
    assert!(manifest(&EcbRateProviderPlugin, &empty).is_empty());
    assert!(manifest(&HttpJsonRateProviderPlugin, &empty).is_empty());
}
