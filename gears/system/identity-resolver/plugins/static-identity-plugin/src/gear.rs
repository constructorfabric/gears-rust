//! The gear of the static identity plugin.

use std::sync::Arc;

use anyhow::Context as _;
use async_trait::async_trait;
use identity_resolver_sdk::{IdentityResolverPluginBackend, IdentityResolverPluginSpecV1};
use toolkit::Gear;
use toolkit::context::GearCtx;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use types_registry_sdk::GtsId;

use crate::config::{StaticIdentityPluginConfig, StaticIdentityPluginInstanceProbe};
use crate::domain::Service;

/// The GTS segment of the published plugin instance.
const INSTANCE_SEGMENT: &str = "cf.builtin.static_identity_resolver.plugin.v1";

/// Users from the configuration.
///
/// The runtime publishes the plugin instance before `init`, and `init` binds the client
/// to it. A configuration that is missing or wrong stops the start-up.
#[toolkit::gear(
    name = "static-identity-plugin",
    gts_publication(entities = Self::plugin_instances),
)]
#[derive(Default)]
pub struct StaticIdentityPlugin;

impl StaticIdentityPlugin {
    fn plugin_instances(
        inputs: &GtsPublicationInputs<'_>,
    ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
        let cfg: StaticIdentityPluginInstanceProbe = inputs.config_or_default()?;
        let (instance, document) = PluginV1::<IdentityResolverPluginSpecV1>::build_registration(
            INSTANCE_SEGMENT,
            cfg.vendor,
            cfg.priority,
        )?;
        Ok(vec![(GtsId::try_new(instance.as_ref())?, document)])
    }
}

#[async_trait]
impl Gear for StaticIdentityPlugin {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        // No default: without its section the plugin does not know the users.
        let cfg: StaticIdentityPluginConfig = ctx
            .config()
            .context("invalid configuration of the static identity plugin")?;
        tracing::info!(
            vendor = %cfg.vendor,
            priority = cfg.priority,
            user_count = cfg.users.len(),
            verifier_count = cfg.verifiers.len(),
            "static identity plugin: users come from the configuration; do not use it in \
             production"
        );
        let service = Service::from_config(cfg)
            .context("invalid configuration of the static identity plugin")?;
        let backend: Arc<dyn IdentityResolverPluginBackend> = Arc::new(service);
        let manifest = ctx.gts_publication_manifest()?;
        bind_plugin_instances::<IdentityResolverPluginSpecV1, _>(
            &ctx.client_hub(),
            manifest.documents(),
            &backend,
        )
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "gear_tests.rs"]
mod gear_tests;
