//! Tests for the lazy FX rate-provider plugin discovery
//! ([`resolve_rate_provider`](super::resolve_rate_provider)): it resolves the
//! composite plugin the external gear publishes, through the platform registry
//! API, and falls back to the fail-safe `UnconfiguredRateProviderV1`
//! (`provider_id() == "none"`, so the sync job stays silent, no alarm) whenever
//! the registry is unavailable or slow, or no matching plugin is published.

use std::sync::Arc;

use async_trait::async_trait;
use bss_ledger_sdk::{
    CurrencyPair, ProviderRate, RateProviderError, RateProviderPluginSpecV1, RateProviderV1,
};
use std::time::Duration;
use toolkit::client_hub::{ClientHub, ClientScope};
use toolkit::gts::PluginV1;
use toolkit_security::SecurityContext;

use toolkit_canonical_errors::CanonicalError;
use types_registry_sdk::testing_platform::{Call, Fault, MockTypesRegistry};

use super::{resolve_rate_provider, resolve_rate_provider_within};

/// A stand-in composite whose `provider_id` is a real (non-`"none"`) id.
struct FakeComposite;

#[async_trait]
impl RateProviderV1 for FakeComposite {
    #[allow(
        clippy::unnecessary_literal_bound,
        reason = "trait signature is `-> &str` tied to &self; this fake returns a literal"
    )]
    fn provider_id(&self) -> &str {
        "ecb"
    }
    async fn fetch_latest(
        &self,
        _ctx: &SecurityContext,
        _pairs: &[CurrencyPair],
        _request_id: &str,
    ) -> Result<Vec<ProviderRate>, RateProviderError> {
        Ok(vec![])
    }

    /// These tests exercise provider *resolution*, not probing, so reachability is
    /// a trivial `Ok`.
    async fn health(
        &self,
        _ctx: &SecurityContext,
        _request_id: &str,
    ) -> Result<(), RateProviderError> {
        Ok(())
    }
}

/// A hub advertising one composite rate-provider plugin (under `vendor`).
///
/// When `register_scoped_client` is false the `PluginV1` instance is published
/// but no scoped client is bound to it — the partial-registration state a plugin
/// is briefly in, or gets stuck in when its `init()` fails after registering the
/// instance but before registering the client.
fn hub_with_composite(vendor: &str, register_scoped_client: bool) -> Arc<ClientHub> {
    hub_with_registry(vendor, register_scoped_client).0
}

/// [`hub_with_composite`], also returning the installed registry mock.
fn hub_with_registry(
    vendor: &str,
    register_scoped_client: bool,
) -> (Arc<ClientHub>, Arc<MockTypesRegistry>) {
    let hub = Arc::new(ClientHub::default());
    let (id, json) = PluginV1::<RateProviderPluginSpecV1>::build_registration(
        "cf.bss.rate_provider_composite.plugin.v1",
        vendor,
        100,
    )
    .unwrap();
    let id_str = id.as_ref().to_owned();
    let registry = Arc::new(MockTypesRegistry::new());
    registry.seed(&id_str, json);
    registry.install(&hub);
    if register_scoped_client {
        let composite: Arc<dyn RateProviderV1> = Arc::new(FakeComposite);
        hub.register_scoped::<dyn RateProviderV1>(ClientScope::gts_id(&id_str), composite);
    }
    (hub, registry)
}

#[tokio::test]
async fn resolves_registered_composite() {
    let hub = hub_with_composite("cf.bss", true);
    let provider = resolve_rate_provider(&hub, "cf.bss").await;
    assert_eq!(provider.provider_id(), "ecb");
}

#[tokio::test]
async fn falls_back_to_unconfigured_when_no_registry() {
    // No `PlatformTypesRegistryApi` registered at all.
    let hub = ClientHub::default();
    let provider = resolve_rate_provider(&hub, "cf.bss").await;
    assert_eq!(provider.provider_id(), "none");
}

#[tokio::test]
async fn falls_back_to_unconfigured_on_vendor_mismatch() {
    let hub = hub_with_composite("cf.bss", true);
    let provider = resolve_rate_provider(&hub, "some-other-vendor").await;
    assert_eq!(provider.provider_id(), "none");
}

#[tokio::test]
async fn falls_back_to_unconfigured_when_no_instances() {
    let hub = Arc::new(ClientHub::default());
    Arc::new(MockTypesRegistry::new()).install(&hub);
    let provider = resolve_rate_provider(&hub, "cf.bss").await;
    assert_eq!(provider.provider_id(), "none");
}

#[tokio::test]
async fn falls_back_to_unconfigured_when_the_chosen_instance_has_no_scoped_client() {
    // Realistic partial registration: the plugin published its `PluginV1`
    // instance, so vendor selection succeeds, but no scoped `RateProviderV1` is
    // bound to that id. The resolver must take the fail-safe path (and log a
    // warning — this is a broken deployment, not the benign unconfigured state)
    // rather than panicking or handing back something unusable.
    let hub = hub_with_composite("cf.bss", false);
    let provider = resolve_rate_provider(&hub, "cf.bss").await;
    assert_eq!(provider.provider_id(), "none");
}

#[tokio::test]
async fn lists_through_the_platform_plane() {
    let (hub, registry) = hub_with_registry("cf.bss", true);
    let provider = resolve_rate_provider(&hub, "cf.bss").await;
    assert_eq!(provider.provider_id(), "ecb");
    // The tick has no caller: discovery is platform work, never a tenant read.
    assert!(registry.platform_calls(Call::List) >= 1);
    assert_eq!(
        registry.calls(Call::List),
        registry.platform_calls(Call::List)
    );
}

#[tokio::test]
async fn falls_back_to_unconfigured_when_listing_fails() {
    let (hub, registry) = hub_with_registry("cf.bss", true);
    registry.inject(
        Fault::on(Call::List).fail(
            CanonicalError::service_unavailable()
                .with_detail("registry down")
                .create(),
        ),
    );
    let provider = resolve_rate_provider(&hub, "cf.bss").await;
    assert_eq!(provider.provider_id(), "none");
}

#[tokio::test]
async fn falls_back_to_unconfigured_when_listing_outruns_its_budget() {
    let (hub, registry) = hub_with_registry("cf.bss", true);
    registry.inject(Fault::on(Call::List).delay(Duration::from_secs(5)));
    let provider = resolve_rate_provider_within(&hub, "cf.bss", Duration::from_millis(50)).await;
    assert_eq!(provider.provider_id(), "none");
}

#[tokio::test]
async fn ignores_instances_bound_in_another_process() {
    // A shared registry lists another host's instance with no client here; a
    // bound instance of the vendor still wins regardless of priority.
    let (hub, registry) = hub_with_registry("cf.bss", true);
    let (foreign, json) = PluginV1::<RateProviderPluginSpecV1>::build_registration(
        "cf.bss.rate_provider_foreign.plugin.v1",
        "cf.bss",
        1,
    )
    .unwrap();
    registry.seed(foreign.as_ref(), json);
    let provider = resolve_rate_provider(&hub, "cf.bss").await;
    assert_eq!(provider.provider_id(), "ecb");
}
