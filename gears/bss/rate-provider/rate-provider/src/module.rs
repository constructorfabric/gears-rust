//! `BssRateProviderGear` — the core gear.
//!
//! Publishes the source-plugin spec it owns (`bss_rate_provider_sdk`'s
//! collector) and, when configured, a `PluginV1<RateProviderPluginSpecV1>`
//! instance for its [`crate::infra::discovery::DiscoveringRateProvider`] (which
//! composes the discovered source plugins); `init` binds the scoped
//! `RateProviderV1` client to that instance. The ledger discovers it each
//! rate-sync tick. Absent from the `gears:` config block => inert (no
//! instance, no client; the ledger keeps its fail-safe
//! `UnconfiguredRateProviderV1` default, no alarm).
//!
//! `RateProviderPluginSpecV1` belongs to the ledger (`bss-ledger` publishes
//! it). A configured composite is admitted only once that type is: in a host
//! without the ledger, its registry must already hold it (published by a
//! ledger deployment).

use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use bss_ledger_sdk::{RateProviderPluginSpecV1, RateProviderV1};
use bss_rate_provider_sdk::publication::{config_gate, plugin_instance};
use toolkit::Gear;
use toolkit::context::GearCtx;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use tracing::info;

use crate::config::RateProviderConfig;
use crate::infra::discovery::DiscoveringRateProvider;

/// Stable GTS instance segment appended to the composite plugin type id. Must be
/// a single valid GTS segment (`vendor.name.plugin.vN`, 5 dot-components).
const INSTANCE_SEGMENT: &str = "cf.bss.rate_provider_composite.plugin.v1";

/// The core FX rate-provider gear.
///
/// The platform registry API is consumed, not linked: local when co-located,
/// REST otherwise; the composite lists source-plugin instances through it.
#[toolkit::consumes(contract = types_registry_sdk::PlatformTypesRegistryApi, from = "types-registry")]
#[toolkit::gear(
    name = "bss-rate-provider",
    gts_publication(crates = [bss_rate_provider_sdk], entities = Self::plugin_instance),
)]
pub struct BssRateProviderGear;

impl Default for BssRateProviderGear {
    fn default() -> Self {
        Self
    }
}

impl BssRateProviderGear {
    /// The publication's config-only document: the composite plugin instance.
    /// Absent from `gears:` => inert, nothing but the owned spec published.
    fn plugin_instance(
        inputs: &GtsPublicationInputs<'_>,
    ) -> Result<Vec<(types_registry_sdk::GtsId, serde_json::Value)>> {
        let Some(cfg) = config_gate(Self::MODULE_NAME, inputs.config::<RateProviderConfig>())?
        else {
            return Ok(Vec::new());
        };
        Ok(vec![plugin_instance::<RateProviderPluginSpecV1>(
            INSTANCE_SEGMENT,
            cfg.vendor,
            cfg.priority,
        )?])
    }
}

#[async_trait]
impl Gear for BssRateProviderGear {
    async fn init(&self, ctx: &GearCtx) -> Result<()> {
        // Config gate: absent => inert (fail-safe, the ledger uses its default and
        // does not alarm); present-but-empty => defaults; invalid => abort loudly.
        let Some(cfg) = config_gate(Self::MODULE_NAME, ctx.config::<RateProviderConfig>())? else {
            info!("bss-rate-provider: not configured; the ledger keeps its fail-safe default");
            return Ok(());
        };

        // The composite discovers + composes the source plugins lazily on each
        // fetch (serve phase — every plugin bound), sharing the process hub.
        let provider: Arc<dyn RateProviderV1> = Arc::new(DiscoveringRateProvider::new(
            ctx.client_hub(),
            cfg.source_vendor.clone(),
            cfg.id.clone(),
        ));

        // The composite instance was admitted before `init`: bind its client.
        bind_plugin_instances::<RateProviderPluginSpecV1, _>(
            &ctx.client_hub(),
            ctx.gts_publication_manifest()?.documents(),
            &provider,
        )?;

        info!(
            vendor = %cfg.vendor,
            "bss-rate-provider: bound composite rate-provider plugin"
        );
        Ok(())
    }
}

#[cfg(test)]
mod gts_id_tests {
    use bss_ledger_sdk::RateProviderPluginSpecV1;
    use bss_rate_provider_sdk::publication::assert_registration_builds_valid_gts_id;

    /// The built composite plugin instance id must parse as a valid GTS id.
    #[test]
    fn instance_id_parses_as_gts() {
        assert_registration_builds_valid_gts_id::<RateProviderPluginSpecV1>(
            super::INSTANCE_SEGMENT,
            "cf.bss",
            100,
        );
    }
}

#[cfg(test)]
mod init_tests {
    use std::sync::Arc;

    use bss_ledger_sdk::{RateProviderPluginSpecV1, RateProviderV1};
    use bss_rate_provider_sdk::publication::plugin_instance;
    use tokio_util::sync::CancellationToken;
    use toolkit::client_hub::ClientScope;
    use toolkit::config::ConfigProvider;
    use toolkit::gts_publication::GtsPublicationCapability as _;
    use toolkit::{ClientHub, Gear, GearCtx};
    use uuid::Uuid;

    use super::{BssRateProviderGear, INSTANCE_SEGMENT};

    struct Config(serde_json::Value);

    impl ConfigProvider for Config {
        fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
            self.0.get(gear)
        }
    }

    fn config() -> Config {
        Config(serde_json::json!({
            "bss-rate-provider": { "config": {
                "id": "fx-composite", "vendor": "cf.bss", "priority": 30, "source_vendor": "cf.bss",
            } }
        }))
    }

    fn ctx(hub: &Arc<ClientHub>) -> GearCtx {
        GearCtx::new(
            BssRateProviderGear::MODULE_NAME,
            Uuid::new_v4(),
            Arc::new(config()),
            Arc::clone(hub),
            CancellationToken::new(),
        )
    }

    /// The built manifest carries the composite instance with the configured
    /// vendor and priority, and `init` binds the composite under that id; without
    /// the admitted manifest it binds nothing.
    #[tokio::test]
    async fn init_binds_the_composite_to_its_admitted_instance() {
        let expected =
            plugin_instance::<RateProviderPluginSpecV1>(INSTANCE_SEGMENT, "cf.bss", 30).unwrap();
        let scope = ClientScope::gts_id(expected.0.as_ref());
        let manifest = BssRateProviderGear
            .descriptor()
            .build_gts_manifest(&config())
            .expect("the manifest builds");
        assert!(
            manifest.documents().contains(&expected),
            "the configured composite instance is published"
        );

        let hub = Arc::new(ClientHub::new());
        let err = BssRateProviderGear.init(&ctx(&hub)).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("admitted GTS manifest"),
            "{err:#}"
        );
        assert!(hub.try_get_scoped::<dyn RateProviderV1>(&scope).is_none());

        BssRateProviderGear
            .init(&ctx(&hub).with_gts_publication_manifest_for_test(Arc::new(manifest)))
            .await
            .expect("init with the admitted manifest");
        let bound = hub
            .try_get_scoped::<dyn RateProviderV1>(&scope)
            .expect("the composite is bound under its instance id");
        assert_eq!(bound.provider_id(), "fx-composite");
    }
}
