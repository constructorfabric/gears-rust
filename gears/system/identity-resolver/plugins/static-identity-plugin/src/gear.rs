//! The gear of the static identity plugin.

use std::sync::Arc;

use anyhow::Context as _;
use async_trait::async_trait;
use identity_resolver_sdk::{
    IdentityDirectoryPluginBackend, IdentityDirectoryPluginSpecV1, IdentityResolverPluginBackend,
    IdentityResolverPluginSpecV1,
};
use toolkit::Gear;
use toolkit::context::GearCtx;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use types_registry_sdk::GtsId;

use crate::config::{StaticIdentityPluginConfig, StaticIdentityPluginInstanceProbe};
use crate::domain::Service;

/// The GTS segments of the published plugin instances, one for each contract.
const RESOLVER_SEGMENT: &str = "cf.builtin.static_identity_resolver.plugin.v1";
const DIRECTORY_SEGMENT: &str = "cf.builtin.static_identity_directory.plugin.v1";

/// Users and groups from the configuration.
///
/// The plugin supplies both contracts. The runtime publishes a plugin instance for each
/// before `init`, and `init` binds the clients to them. A configuration that is missing or wrong stops the start-up.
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
        let (resolver, resolver_document) =
            PluginV1::<IdentityResolverPluginSpecV1>::build_registration(
                RESOLVER_SEGMENT,
                cfg.vendor.clone(),
                cfg.priority,
            )?;
        let (directory, directory_document) =
            PluginV1::<IdentityDirectoryPluginSpecV1>::build_registration(
                DIRECTORY_SEGMENT,
                cfg.vendor,
                cfg.priority,
            )?;
        Ok(vec![
            (GtsId::try_new(resolver.as_ref())?, resolver_document),
            (GtsId::try_new(directory.as_ref())?, directory_document),
        ])
    }
}

#[async_trait]
impl Gear for StaticIdentityPlugin {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        // No default: without its section the plugin does not know the users and groups.
        let cfg: StaticIdentityPluginConfig = ctx
            .config()
            .context("invalid configuration of the static identity plugin")?;
        tracing::info!(
            vendor = %cfg.vendor,
            priority = cfg.priority,
            user_count = cfg.users.len(),
            group_count = cfg.groups.len(),
            verifier_count = cfg.verifiers.len(),
            "static identity plugin: users and groups come from the configuration; do not use it \
             in production"
        );
        let service = Service::from_config(cfg)
            .context("invalid configuration of the static identity plugin")?;
        let service = Arc::new(service);
        let manifest = ctx.gts_publication_manifest()?;
        let resolver: Arc<dyn IdentityResolverPluginBackend> = service.clone();
        bind_plugin_instances::<IdentityResolverPluginSpecV1, _>(
            &ctx.client_hub(),
            manifest.documents(),
            &resolver,
        )?;
        let directory: Arc<dyn IdentityDirectoryPluginBackend> = service;
        bind_plugin_instances::<IdentityDirectoryPluginSpecV1, _>(
            &ctx.client_hub(),
            manifest.documents(),
            &directory,
        )
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "gear_tests.rs"]
mod gear_tests;
