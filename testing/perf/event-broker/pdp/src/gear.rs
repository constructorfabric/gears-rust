// Derived from PR #6172 (eb-oop-showcase); keep on merge: the trimmed perf-pdp is the deliverable.
//! The plugin gear: publishes the policy's plugin instance and binds the
//! policy to it.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use authz_resolver_sdk::{AuthZResolverPluginClient, AuthZResolverPluginSpecV1};
use toolkit::Gear;
use toolkit::context::GearCtx;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use tracing::info;
use types_registry_sdk::GtsId;

use crate::config::Config;
use crate::policy::PerfPolicy;

/// The GTS segment of this plugin's instance.
const INSTANCE_SEGMENT: &str = "cf.perf.pdp.plugin.v1";

/// The performance policy as an authz-resolver plugin.
///
/// The runtime publishes the plugin instance built from the configuration
/// (`entities`) and calls `init` only once it is admitted; `init` binds the
/// scoped client to the admitted instance, before anything can select it.
#[toolkit::gear(
    name = "perf-pdp",
    gts_publication(entities = Self::plugin_instance),
)]
#[derive(Default)]
pub struct PerfPdpGear {
    policy: OnceLock<Arc<dyn AuthZResolverPluginClient>>,
}

impl std::fmt::Debug for PerfPdpGear {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PerfPdpGear")
            .field("initialized", &self.policy.get().is_some())
            .finish_non_exhaustive()
    }
}

impl PerfPdpGear {
    /// The publication's config-only documents: the plugin instance.
    fn plugin_instance(
        inputs: &GtsPublicationInputs<'_>,
    ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
        let cfg: Config = inputs.config_or_default()?;
        let (id, document) = PluginV1::<AuthZResolverPluginSpecV1>::build_registration(
            INSTANCE_SEGMENT,
            cfg.vendor,
            cfg.priority,
        )?;
        Ok(vec![(GtsId::try_new(id.as_ref())?, document)])
    }
}

#[async_trait]
impl Gear for PerfPdpGear {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let cfg: Config = ctx.config_or_default()?;
        info!(
            vendor = %cfg.vendor,
            priority = cfg.priority,
            "Loaded plugin configuration"
        );
        let policy: Arc<dyn AuthZResolverPluginClient> = Arc::new(PerfPolicy);
        self.policy
            .set(Arc::clone(&policy))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        // The instance was admitted before `init`: bind the scoped client to
        // it, as the admitted manifest lists it.
        bind_plugin_instances::<AuthZResolverPluginSpecV1, _>(
            &ctx.client_hub(),
            ctx.gts_publication_manifest()?.documents(),
            &policy,
        )
    }
}

#[cfg(test)]
#[path = "gear_tests.rs"]
mod gear_tests;
