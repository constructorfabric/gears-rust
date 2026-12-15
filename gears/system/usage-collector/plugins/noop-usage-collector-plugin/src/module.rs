use std::sync::Arc;

use async_trait::async_trait;
use toolkit::Gear;
use toolkit::context::GearCtx;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use tracing::{info, warn};
use types_registry_sdk::GtsId;
use usage_collector_sdk::{UsageCollectorPluginSpecV1, UsageCollectorPluginV1};

use crate::config::NoopUsageCollectorPluginConfig;
use crate::plugin::NoopBackend;

/// GTS instance segment of this plugin's registration.
pub const INSTANCE_SUFFIX: &str = "cf.core._.noop_usage_collector.v1";

/// No-op Usage Collector storage backend plugin module.
///
/// Conforms to the storage Plugin SPI but persists nothing. It exists so the
/// plugin-host binding resolves end-to-end in development and testing without
/// a real DB backend.
///
/// The runtime publishes the plugin instance built from the configuration
/// (vendor + priority) before `init`; `init` binds the scoped client to it.
/// The gear never calls the registry itself, so the registry may run in
/// another process.
#[toolkit::gear(
    name = "noop-usage-collector-plugin",
    gts_publication(entities = Self::plugin_instance),
)]
#[derive(Default)]
pub struct NoopUsageCollectorPlugin;

impl NoopUsageCollectorPlugin {
    /// The publication's config-only document: the plugin instance.
    fn plugin_instance(
        inputs: &GtsPublicationInputs<'_>,
    ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
        let cfg: NoopUsageCollectorPluginConfig = inputs.config_expanded_or_default()?;
        let (id, document) = PluginV1::<UsageCollectorPluginSpecV1>::build_registration(
            INSTANCE_SUFFIX,
            cfg.vendor,
            cfg.priority,
        )?;
        Ok(vec![(GtsId::try_new(id.as_ref())?, document)])
    }
}

#[async_trait]
impl Gear for NoopUsageCollectorPlugin {
    // @cpt-flow:cpt-cf-usage-collector-flow-foundation-plugin-host-binding:p1
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        // Load configuration (vendor + priority; persists nothing else).
        let cfg: NoopUsageCollectorPluginConfig = ctx.config_expanded_or_default()?;

        warn!(
            target: "noop-usage-collector-plugin",
            "Loaded the no-op usage-collector backend - persists nothing; development/testing use only"
        );

        info!(
            vendor = %cfg.vendor,
            priority = cfg.priority,
            "Loaded no-op usage-collector plugin configuration"
        );

        // @cpt-begin:cpt-cf-usage-collector-flow-foundation-plugin-host-binding:p1:inst-binding-clienthub-register
        // Bind the scoped no-op backend client in ClientHub under the admitted
        // instance so the plugin host resolves it on first dispatch.
        let backend: Arc<dyn UsageCollectorPluginV1> = Arc::new(NoopBackend::new());
        bind_plugin_instances::<UsageCollectorPluginSpecV1, _>(
            &ctx.client_hub(),
            ctx.gts_publication_manifest()?.documents(),
            &backend,
        )?;
        // @cpt-end:cpt-cf-usage-collector-flow-foundation-plugin-host-binding:p1:inst-binding-clienthub-register

        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "module_tests.rs"]
mod module_tests;
