//! http-json source-plugin gear: publish a `PluginV1` instance of the
//! source-plugin spec and bind the scoped `RateProviderV1` client to it.

use std::sync::Arc;

use anyhow::{Context, Result};
use async_trait::async_trait;
use bss_ledger_sdk::RateProviderV1;
use bss_rate_provider_sdk::RateProviderSourcePluginSpecV1;
use bss_rate_provider_sdk::http_client::{build_source_http_client, validate_source_endpoint};
use bss_rate_provider_sdk::metrics::{OtelFetchMetrics, SharedFetchMetrics};
use bss_rate_provider_sdk::publication::{config_gate, plugin_instance};
use toolkit::Gear;
use toolkit::config::ConfigError;
use toolkit::context::GearCtx;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use toolkit::var_expand::ExpandVars;
use tracing::info;

use crate::config::HttpJsonPluginConfig;
use crate::infra::source::{HttpJsonRateProvider, HttpJsonSourceSettings};

/// Stable GTS instance segment appended to the source-plugin type id. Must be a
/// single valid GTS segment (`vendor.name.plugin.vN`, 5 dot-components).
const INSTANCE_SEGMENT: &str = "cf.bss.rate_provider_http_json.plugin.v1";

/// The http-json source-plugin gear.
///
/// The runtime publishes the plugin instance built from the configuration
/// (`entities`) and calls `init` only once it is admitted; `init` binds the
/// scoped client to it. The source-plugin spec belongs to the core
/// `bss-rate-provider` gear, which publishes it. The plugin never calls the
/// registry itself.
#[toolkit::gear(
    name = "bss-rate-provider-http-json-plugin",
    gts_publication(entities = Self::plugin_instance),
)]
pub struct HttpJsonRateProviderPlugin;

impl Default for HttpJsonRateProviderPlugin {
    fn default() -> Self {
        Self
    }
}

impl HttpJsonRateProviderPlugin {
    /// The publication's config-only document: the plugin instance, once the
    /// configuration builds a working source (a mapping, an https endpoint and
    /// resolvable `${VAR}` credentials). Absent from `gears:` => inert, nothing
    /// published.
    fn plugin_instance(
        inputs: &GtsPublicationInputs<'_>,
    ) -> Result<Vec<(types_registry_sdk::GtsId, serde_json::Value)>> {
        let loaded = inputs.config::<HttpJsonPluginConfig>().and_then(|mut cfg| {
            cfg.expand_vars().map_err(|cause| ConfigError::VarExpand {
                gear: Self::MODULE_NAME.to_owned(),
                cause,
            })?;
            Ok(cfg)
        });
        let Some(cfg) = config_gate(Self::MODULE_NAME, loaded)? else {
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

/// The configuration checks building the source applies, without building it:
/// a field mapping and an https endpoint within the timeout bounds.
fn validate(cfg: &HttpJsonPluginConfig) -> Result<()> {
    anyhow::ensure!(
        cfg.mapping.is_some(),
        "bss-rate-provider-http-json-plugin: `mapping` is required"
    );
    validate_source_endpoint(&cfg.base_url, cfg.timeout_ms)
        .context("bss-rate-provider-http-json-plugin: build HTTP client")
}

/// The http-json source the configuration describes.
///
/// Required, source-specific config: a field mapping and an https endpoint.
/// (An auth kind that needs a credential without one is impossible to
/// express — `config::Auth` carries the key in the variant, so serde rejects
/// it at config load; no runtime check belongs here.)
fn source(cfg: &HttpJsonPluginConfig) -> Result<Arc<dyn RateProviderV1>> {
    validate(cfg)?;
    let mapping = cfg.mapping.clone().ok_or_else(|| {
        anyhow::anyhow!("bss-rate-provider-http-json-plugin: `mapping` is required")
    })?;
    let client = build_source_http_client(&cfg.base_url, cfg.timeout_ms)
        .context("bss-rate-provider-http-json-plugin: build HTTP client")?;
    let metrics: SharedFetchMetrics = Arc::new(OtelFetchMetrics::from_global());
    Ok(Arc::new(HttpJsonRateProvider::new(
        HttpJsonSourceSettings {
            id: cfg.id.clone(),
            base_url: cfg.base_url.clone(),
            auth: cfg.auth.clone(),
            mapping,
        },
        client,
        metrics,
    )))
}

#[async_trait]
impl Gear for HttpJsonRateProviderPlugin {
    async fn init(&self, ctx: &GearCtx) -> Result<()> {
        // Config gate: absent => inert; present-but-empty => defaults (which lack
        // a usable base_url/mapping and are rejected below); invalid => abort.
        //
        // `config_expanded` (not `config`) so a `${VAR}` credential is resolved
        // from the environment here — that is what lets the raw key stay out of
        // the config file. An unresolvable variable aborts init, rather than the
        // source coming up and sending the literal placeholder as its credential.
        let Some(cfg) = config_gate(
            Self::MODULE_NAME,
            ctx.config_expanded::<HttpJsonPluginConfig>(),
        )?
        else {
            info!("bss-rate-provider-http-json-plugin: not configured; nothing published or bound");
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
            "bss-rate-provider-http-json-plugin: bound http-json source plugin"
        );
        Ok(())
    }
}

#[cfg(test)]
mod gts_id_tests {
    use bss_rate_provider_sdk::RateProviderSourcePluginSpecV1;
    use bss_rate_provider_sdk::publication::assert_registration_builds_valid_gts_id;

    /// The built plugin instance id must parse as a valid GTS id.
    #[test]
    fn instance_id_parses_as_gts() {
        assert_registration_builds_valid_gts_id::<RateProviderSourcePluginSpecV1>(
            super::INSTANCE_SEGMENT,
            "cf.bss",
            200,
        );
    }
}

#[cfg(test)]
mod init_tests {
    use std::sync::Arc;

    use tokio_util::sync::CancellationToken;
    use toolkit::config::ConfigProvider;
    use toolkit::gts_publication::GtsPublicationInputs;
    use toolkit::{ClientHub, Gear, GearCtx};
    use uuid::Uuid;

    use super::HttpJsonRateProviderPlugin;

    /// Serves one fixed gear-config JSON tree — the same minimal
    /// `ConfigProvider` shape peer gears use for `init()` tests (e.g.
    /// event-broker's `module_tests.rs`).
    struct StaticConfigProvider {
        root: serde_json::Value,
    }

    impl ConfigProvider for StaticConfigProvider {
        fn get_gear_config(&self, gear: &str) -> Option<&serde_json::Value> {
            self.root.get(gear)
        }
    }

    /// `mapping` is required for this plugin: a configured feed with no field
    /// mapping can map no document, so `init()` must abort loudly rather than
    /// register a source that fails on every fetch. The config here is
    /// otherwise valid (an https `base_url`), so the only thing that can fail
    /// is the `mapping` check — and the error must name the field. The auth
    /// half of the old runtime validation is covered at the config-parse level
    /// in `config_tests.rs` (invalid combinations are unrepresentable).
    /// The same `mapping` check runs before anything is published: the
    /// publication's `entities` refuse the configuration, so the runtime never
    /// publishes an instance no source can serve.
    #[test]
    fn publication_without_mapping_fails_naming_the_field() {
        let provider = StaticConfigProvider {
            root: serde_json::json!({
                "bss-rate-provider-http-json-plugin": {
                    "config": {
                        "id": "bank-x",
                        "vendor": "cf.bss",
                        "priority": 210,
                        "base_url": "https://feed.example/rates",
                    }
                }
            }),
        };
        let inputs = GtsPublicationInputs::new(HttpJsonRateProviderPlugin::MODULE_NAME, &provider);
        let err = HttpJsonRateProviderPlugin::plugin_instance(&inputs)
            .expect_err("a present config without `mapping` must publish nothing");
        assert!(err.to_string().contains("mapping"), "got: {err}");
    }

    /// A plain (non-Tokio) test: a configured plugin's manifest is built
    /// synchronously, without a runtime or a live HTTP client.
    #[test]
    fn a_configured_plugin_builds_its_manifest_outside_a_runtime() {
        use toolkit::gts_publication::GtsPublicationCapability as _;
        let provider = StaticConfigProvider {
            root: serde_json::json!({
                "bss-rate-provider-http-json-plugin": {
                    "config": {
                        "id": "bank-x",
                        "vendor": "cf.bss",
                        "priority": 210,
                        "base_url": "https://feed.example/rates",
                        "mapping": { "base": "EUR", "rates": "rates", "rate": "value", "as_of": "date" },
                    }
                }
            }),
        };
        let manifest = HttpJsonRateProviderPlugin
            .descriptor()
            .build_gts_manifest(&provider)
            .expect("the manifest builds");
        assert_eq!(manifest.documents().len(), 1);
    }

    /// An unconfigured plugin is inert: no instance to publish.
    #[test]
    fn an_absent_plugin_publishes_nothing() {
        let provider = StaticConfigProvider {
            root: serde_json::json!({}),
        };
        let inputs = GtsPublicationInputs::new(HttpJsonRateProviderPlugin::MODULE_NAME, &provider);
        assert!(
            HttpJsonRateProviderPlugin::plugin_instance(&inputs)
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn init_without_mapping_fails_naming_the_field() {
        let root = serde_json::json!({
            "bss-rate-provider-http-json-plugin": {
                "config": {
                    "id": "bank-x",
                    "vendor": "cf.bss",
                    "priority": 210,
                    "base_url": "https://feed.example/rates",
                }
            }
        });
        let ctx = GearCtx::new(
            HttpJsonRateProviderPlugin::MODULE_NAME,
            Uuid::nil(),
            Arc::new(StaticConfigProvider { root }),
            Arc::new(ClientHub::new()),
            CancellationToken::new(),
        );

        let err = HttpJsonRateProviderPlugin
            .init(&ctx)
            .await
            .expect_err("a present config without `mapping` must abort init");
        assert!(
            err.to_string().contains("mapping"),
            "the error must name the missing field, got: {err}"
        );
    }

    /// The built manifest is the instance with the configured vendor and
    /// priority, and `init` binds the http-json source under that id; without
    /// the admitted manifest it binds nothing.
    #[tokio::test]
    async fn init_binds_the_source_to_its_admitted_instance() {
        use bss_ledger_sdk::RateProviderV1;
        use bss_rate_provider_sdk::RateProviderSourcePluginSpecV1;
        use bss_rate_provider_sdk::publication::plugin_instance;
        use toolkit::client_hub::ClientScope;
        use toolkit::gts_publication::GtsPublicationCapability as _;

        let config = || StaticConfigProvider {
            root: serde_json::json!({
                "bss-rate-provider-http-json-plugin": {
                    "config": {
                        "id": "bank-x",
                        "vendor": "cf.bss",
                        "priority": 210,
                        "base_url": "https://feed.example/rates",
                        "mapping": { "base": "EUR", "rates": "rates", "rate": "value", "as_of": "date" },
                    }
                }
            }),
        };
        let ctx = |hub: &Arc<ClientHub>| {
            GearCtx::new(
                HttpJsonRateProviderPlugin::MODULE_NAME,
                Uuid::new_v4(),
                Arc::new(config()),
                Arc::clone(hub),
                CancellationToken::new(),
            )
        };
        let expected = plugin_instance::<RateProviderSourcePluginSpecV1>(
            super::INSTANCE_SEGMENT,
            "cf.bss",
            210,
        )
        .unwrap();
        let scope = ClientScope::gts_id(expected.0.as_ref());
        let manifest = HttpJsonRateProviderPlugin
            .descriptor()
            .build_gts_manifest(&config())
            .expect("the manifest builds");
        assert_eq!(manifest.documents(), [expected]);

        let hub = Arc::new(ClientHub::new());
        let err = HttpJsonRateProviderPlugin
            .init(&ctx(&hub))
            .await
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("admitted GTS manifest"),
            "{err:#}"
        );
        assert!(hub.try_get_scoped::<dyn RateProviderV1>(&scope).is_none());

        HttpJsonRateProviderPlugin
            .init(&ctx(&hub).with_gts_publication_manifest_for_test(Arc::new(manifest)))
            .await
            .expect("init with the admitted manifest");
        let bound = hub
            .try_get_scoped::<dyn RateProviderV1>(&scope)
            .expect("the source is bound under its instance id");
        assert_eq!(bound.provider_id(), "bank-x");
    }
}
