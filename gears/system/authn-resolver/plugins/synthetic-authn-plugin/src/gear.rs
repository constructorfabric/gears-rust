//! Synthetic `AuthN` resolver plugin gear.

use std::sync::{Arc, OnceLock};

use anyhow::Context as _;
use async_trait::async_trait;
use authn_resolver_sdk::{AuthNResolverPluginBackend, AuthNResolverPluginSpecV1};
use toolkit::Gear;
use toolkit::context::GearCtx;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use tracing::warn;
use types_registry_sdk::GtsId;

use crate::config::{SyntheticAuthNPluginConfig, SyntheticAuthNPluginInstanceProbe};
use crate::domain::Service;

/// The GTS segment of this plugin's instance.
const INSTANCE_SEGMENT: &str = "cf.builtin.synthetic_authn_resolver.plugin.v1";

/// `AuthN` plugin for load tests: the token names its own identity.
///
/// The runtime publishes the instance built from the configuration
/// (`entities`) and calls `init` only once it is admitted; `init` binds the
/// scoped client to the admitted instance.
#[toolkit::gear(
    name = "synthetic-authn-plugin",
    gts_publication(entities = Self::plugin_instance),
)]
#[derive(Default)]
pub struct SyntheticAuthNPlugin {
    service: OnceLock<Arc<dyn AuthNResolverPluginBackend>>,
}

impl SyntheticAuthNPlugin {
    /// The publication's config-only documents: the plugin instance.
    fn plugin_instance(
        inputs: &GtsPublicationInputs<'_>,
    ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
        let cfg: SyntheticAuthNPluginInstanceProbe = inputs.config_or_default()?;
        let (id, document) = PluginV1::<AuthNResolverPluginSpecV1>::build_registration(
            INSTANCE_SEGMENT,
            cfg.vendor,
            cfg.priority,
        )?;
        Ok(vec![(GtsId::try_new(id.as_ref())?, document)])
    }
}

#[async_trait]
impl Gear for SyntheticAuthNPlugin {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        // No default: a missing section or `token_prefix` fails here.
        let cfg: SyntheticAuthNPluginConfig = ctx
            .config()
            .context("invalid synthetic AuthN plugin configuration")?;
        let service: Arc<dyn AuthNResolverPluginBackend> = Arc::new(Service::from_config(&cfg)?);
        warn!(
            vendor = %cfg.vendor,
            priority = cfg.priority,
            "Synthetic AuthN plugin is active - every bearer token that names a tenant and a \
             subject is accepted. Do NOT use this plugin in production."
        );
        self.service
            .set(Arc::clone(&service))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        // The instance was admitted before `init`: bind the scoped client to
        // it, as the admitted manifest lists it.
        bind_plugin_instances::<AuthNResolverPluginSpecV1, _>(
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
