//! ECB source-plugin gear: publish a `PluginV1` instance of the source-plugin
//! spec and bind the scoped `RateProviderV1` client to it (the pattern the core
//! `bss-rate-provider` gear discovers).

use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use bss_ledger_sdk::RateProviderV1;
use bss_rate_provider_sdk::RateProviderSourcePluginSpecV1;
use bss_rate_provider_sdk::http_client::{build_source_http_client, validate_source_endpoint};
use bss_rate_provider_sdk::metrics::{OtelFetchMetrics, SharedFetchMetrics};
use bss_rate_provider_sdk::publication::{config_gate, plugin_instance};
use toolkit::Gear;
use toolkit::context::GearCtx;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use tracing::info;

use crate::config::EcbPluginConfig;
use crate::infra::source::EcbRateProvider;

/// Stable GTS instance segment appended to the source-plugin type id. Must be a
/// single valid GTS segment (`vendor.name.plugin.vN`, 5 dot-components) — a
/// 6-component id fails `GtsId` parsing and would be rejected by the registry.
const INSTANCE_SEGMENT: &str = "cf.bss.rate_provider_ecb.plugin.v1";

/// The ECB source-plugin gear.
///
/// The runtime publishes the plugin instance built from the configuration
/// (`entities`) and calls `init` only once it is admitted; `init` binds the
/// scoped client to it. The source-plugin spec belongs to the core
/// `bss-rate-provider` gear, which publishes it. The plugin never calls the
/// registry itself.
#[toolkit::gear(
    name = "bss-rate-provider-ecb-plugin",
    gts_publication(entities = Self::plugin_instance),
)]
pub struct EcbRateProviderPlugin;

impl Default for EcbRateProviderPlugin {
    fn default() -> Self {
        Self
    }
}

impl EcbRateProviderPlugin {
    /// The publication's config-only document: the plugin instance, once the
    /// configuration builds a working source. Absent from `gears:` => inert,
    /// nothing published.
    fn plugin_instance(
        inputs: &GtsPublicationInputs<'_>,
    ) -> Result<Vec<(types_registry_sdk::GtsId, serde_json::Value)>> {
        let Some(cfg) = config_gate(Self::MODULE_NAME, inputs.config::<EcbPluginConfig>())? else {
            return Ok(Vec::new());
        };
        // A configuration that cannot build its source publishes nothing. The
        // checks are pure: no client is built until `init`.
        validate(&cfg)?;
        Ok(vec![plugin_instance::<RateProviderSourcePluginSpecV1>(
            INSTANCE_SEGMENT,
            cfg.vendor,
            cfg.priority,
        )?])
    }
}

/// The configuration checks building the source applies, without building it.
fn validate(cfg: &EcbPluginConfig) -> Result<()> {
    validate_source_endpoint(&cfg.base_url, cfg.timeout_ms)
        .context("bss-rate-provider-ecb-plugin: build HTTP client")
}

/// The ECB source the configuration describes.
fn source(cfg: &EcbPluginConfig) -> Result<Arc<dyn RateProviderV1>> {
    let client = build_source_http_client(&cfg.base_url, cfg.timeout_ms)
        .context("bss-rate-provider-ecb-plugin: build HTTP client")?;
    let metrics: SharedFetchMetrics = Arc::new(OtelFetchMetrics::from_global());
    Ok(Arc::new(EcbRateProvider::new(
        cfg.id.clone(),
        cfg.base_url.clone(),
        client,
        metrics,
    )))
}

#[async_trait]
impl Gear for EcbRateProviderPlugin {
    async fn init(&self, ctx: &GearCtx) -> Result<()> {
        // Config gate (bss subsystem convention): absent from `gears:` => inert;
        // present-but-empty => defaults; present-but-invalid => abort loudly.
        let Some(cfg) = config_gate(Self::MODULE_NAME, ctx.config::<EcbPluginConfig>())? else {
            info!("bss-rate-provider-ecb-plugin: not configured; nothing published or bound");
            return Ok(());
        };
        let source = source(&cfg)?;

        // The instance (priority = fallback order) was admitted before `init`:
        // bind the scoped client the core gear resolves via the instance id.
        bind_plugin_instances::<RateProviderSourcePluginSpecV1, _>(
            &ctx.client_hub(),
            ctx.gts_publication_manifest()?.documents(),
            &source,
        )?;

        info!(
            provider = %cfg.id,
            priority = cfg.priority,
            "bss-rate-provider-ecb-plugin: bound ECB source plugin"
        );
        Ok(())
    }
}

#[cfg(test)]
mod gts_id_tests {
    use bss_rate_provider_sdk::RateProviderSourcePluginSpecV1;
    use bss_rate_provider_sdk::publication::assert_registration_builds_valid_gts_id;

    /// The built plugin instance id must parse as a valid GTS id — a segment with
    /// too many dot-components fails `GtsId` parsing and the registry rejects it.
    #[test]
    fn instance_id_parses_as_gts() {
        assert_registration_builds_valid_gts_id::<RateProviderSourcePluginSpecV1>(
            super::INSTANCE_SEGMENT,
            "cf.bss",
            100,
        );
    }
}

#[cfg(test)]
mod publication_tests {
    use toolkit::config::ConfigProvider;
    use toolkit::gts_publication::GtsPublicationCapability as _;

    use super::EcbRateProviderPlugin;

    struct Config(serde_json::Value);

    impl ConfigProvider for Config {
        fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
            self.0.get(gear)
        }
    }

    /// A plain (non-Tokio) test: the manifest is built synchronously, without
    /// a runtime or a live HTTP client.
    #[test]
    fn a_configured_plugin_builds_its_manifest_outside_a_runtime() {
        let config = Config(serde_json::json!({
            "bss-rate-provider-ecb-plugin": { "config": { "vendor": "cf.bss", "priority": 100 } }
        }));
        let manifest = EcbRateProviderPlugin
            .descriptor()
            .build_gts_manifest(&config)
            .expect("the manifest builds");
        assert_eq!(manifest.documents().len(), 1);
    }

    #[test]
    fn an_insecure_endpoint_publishes_nothing() {
        let config = Config(serde_json::json!({
            "bss-rate-provider-ecb-plugin": { "config": { "base_url": "http://ecb.example" } }
        }));
        let err = EcbRateProviderPlugin
            .descriptor()
            .build_gts_manifest(&config)
            .expect_err("an http endpoint is refused before publication");
        assert!(format!("{err:#}").contains("https"), "{err:#}");
    }

    /// The built manifest is the instance with the configured vendor and
    /// priority, and `init` binds the ECB source under that id; without the
    /// admitted manifest it binds nothing.
    #[tokio::test]
    async fn init_binds_the_source_to_its_admitted_instance() {
        use std::sync::Arc;

        use bss_ledger_sdk::RateProviderV1;
        use bss_rate_provider_sdk::RateProviderSourcePluginSpecV1;
        use bss_rate_provider_sdk::publication::plugin_instance;
        use tokio_util::sync::CancellationToken;
        use toolkit::client_hub::ClientScope;
        use toolkit::{ClientHub, Gear, GearCtx};
        use uuid::Uuid;

        let config = || {
            Config(serde_json::json!({
                "bss-rate-provider-ecb-plugin": {
                    "config": { "id": "ecb-test", "vendor": "cf.bss", "priority": 150 }
                }
            }))
        };
        let ctx = |hub: &Arc<ClientHub>| {
            GearCtx::new(
                EcbRateProviderPlugin::MODULE_NAME,
                Uuid::new_v4(),
                Arc::new(config()),
                Arc::clone(hub),
                CancellationToken::new(),
            )
        };
        let expected = plugin_instance::<RateProviderSourcePluginSpecV1>(
            super::INSTANCE_SEGMENT,
            "cf.bss",
            150,
        )
        .unwrap();
        let scope = ClientScope::gts_id(expected.0.as_ref());
        let manifest = EcbRateProviderPlugin
            .descriptor()
            .build_gts_manifest(&config())
            .expect("the manifest builds");
        assert_eq!(manifest.documents(), [expected]);

        let hub = Arc::new(ClientHub::new());
        let err = EcbRateProviderPlugin.init(&ctx(&hub)).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("admitted GTS manifest"),
            "{err:#}"
        );
        assert!(hub.try_get_scoped::<dyn RateProviderV1>(&scope).is_none());

        EcbRateProviderPlugin
            .init(&ctx(&hub).with_gts_publication_manifest_for_test(Arc::new(manifest)))
            .await
            .expect("init with the admitted manifest");
        let bound = hub
            .try_get_scoped::<dyn RateProviderV1>(&scope)
            .expect("the source is bound under its instance id");
        assert_eq!(bound.provider_id(), "ecb-test");
    }
}
