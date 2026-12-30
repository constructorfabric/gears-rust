//! Synthetic tenant resolver plugin gear.

use std::sync::{Arc, OnceLock};

use anyhow::Context as _;
use async_trait::async_trait;
use tenant_resolver_sdk::{TenantResolverPluginClient, TenantResolverPluginSpecV1};
use toolkit::Gear;
use toolkit::context::GearCtx;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use tracing::info;
use types_registry_sdk::GtsId;

use crate::config::{SyntheticTrPluginConfig, SyntheticTrPluginInstanceProbe};
use crate::domain::Service;

/// The GTS segment of this plugin's instance.
const INSTANCE_SEGMENT: &str = "cf.builtin.synthetic_tenant_resolver.plugin.v1";

/// Synthetic tenant resolver plugin gear: a root and computed child tenants,
/// for load tests.
///
/// The runtime publishes the plugin instance built from the configuration
/// (`entities`) and calls `init` only once it is admitted; `init` binds the
/// scoped client to the admitted instance, before anything can select it.
#[toolkit::gear(
    name = "synthetic-tr-plugin",
    gts_publication(entities = Self::plugin_instance),
)]
#[derive(Default)]
pub struct SyntheticTrPlugin {
    service: OnceLock<Arc<dyn TenantResolverPluginClient>>,
}

impl SyntheticTrPlugin {
    /// The publication's config-only documents: the plugin instance.
    fn plugin_instance(
        inputs: &GtsPublicationInputs<'_>,
    ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
        let cfg: SyntheticTrPluginInstanceProbe = inputs.config_or_default()?;
        let (id, document) = PluginV1::<TenantResolverPluginSpecV1>::build_registration(
            INSTANCE_SEGMENT,
            cfg.vendor,
            cfg.priority,
        )?;
        Ok(vec![(GtsId::try_new(id.as_ref())?, document)])
    }
}

#[async_trait]
impl Gear for SyntheticTrPlugin {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        // No default: without `root_id` there is no tree, and `init` fails.
        let cfg: SyntheticTrPluginConfig = ctx
            .config()
            .context("invalid synthetic tenant resolver plugin configuration")?;
        info!(
            vendor = %cfg.vendor,
            priority = cfg.priority,
            root_id = %cfg.root_id,
            tenant_count = cfg.tenants,
            "Loaded plugin configuration"
        );
        let service: Arc<dyn TenantResolverPluginClient> = Arc::new(Service::from_config(&cfg)?);
        self.service
            .set(Arc::clone(&service))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        // The instance was admitted before `init`: bind the scoped client to
        // it, as the admitted manifest lists it.
        bind_plugin_instances::<TenantResolverPluginSpecV1, _>(
            &ctx.client_hub(),
            ctx.gts_publication_manifest()?.documents(),
            &service,
        )
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "gear_tests.rs"]
mod gear_tests;
