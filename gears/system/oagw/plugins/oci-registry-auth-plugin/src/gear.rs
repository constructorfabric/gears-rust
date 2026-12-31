//! The gear: publishes the plugin instance and binds the plugin to it.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use oagw_sdk::plugin::{AuthPlugin, AuthPluginV1};
use toolkit::Gear;
use toolkit::context::GearCtx;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use toolkit_gts::gts_id;
use types_registry_sdk::GtsId;

use crate::config::OciRegistryAuthConfig;
use crate::domain::cache::TokenCache;
use crate::domain::endpoint::TokenHosts;
use crate::domain::plugin::OciRegistryAuth;
use crate::infra::token_client::HttpTokenClient;

/// The id an upstream names in `auth.type`.
pub const INSTANCE_ID: &str =
    gts_id!("cf.core.oagw.auth_plugin.v1~cf.builtin.oci_registry.auth_plugin.v1");

/// Gives OAGW the OCI registry auth plugin.
///
/// The runtime publishes the plugin instance and calls `init` only once it
/// is admitted; `init` binds the plugin to it. OAGW looks the plugin up on
/// each use, so the order in which the two gears start does not matter.
#[toolkit::gear(
    name = "oci-registry-auth-plugin",
    gts_publication(entities = Self::plugin_instance),
)]
#[derive(Default)]
pub struct OciRegistryAuthPlugin;

impl OciRegistryAuthPlugin {
    #[allow(
        clippy::unnecessary_wraps,
        reason = "the signature `gts_publication(entities)` takes"
    )]
    fn plugin_instance(
        _inputs: &GtsPublicationInputs<'_>,
    ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
        let document = serde_json::json!({
            "id": INSTANCE_ID,
            "description": "OCI registry token exchange",
        });
        Ok(vec![(GtsId::try_new(INSTANCE_ID)?, document)])
    }
}

/// The plugin for `cfg`.
async fn build(cfg: &OciRegistryAuthConfig) -> anyhow::Result<OciRegistryAuth> {
    anyhow::ensure!(
        cfg.token_timeout_secs > 0,
        "token_timeout_secs must be greater than 0"
    );
    let hosts = TokenHosts::parse(&cfg.allowed_token_hosts)?;
    let ca_pem = match &cfg.ca_file {
        Some(path) => Some(
            tokio::fs::read(path)
                .await
                .with_context(|| format!("ca_file: cannot read {}", path.display()))?,
        ),
        None => None,
    };
    let client = HttpTokenClient::new(
        Duration::from_secs(cfg.token_timeout_secs),
        ca_pem.as_deref(),
    )
    .context("cannot build the token client")?;
    let cache = TokenCache::new(cfg.cache_capacity, Duration::from_secs(cfg.cache_ttl_secs));
    Ok(OciRegistryAuth::new(hosts, Arc::new(client), cache))
}

#[async_trait]
impl Gear for OciRegistryAuthPlugin {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let cfg: OciRegistryAuthConfig = ctx.config_or_default()?;
        if cfg.allowed_token_hosts.is_empty() {
            tracing::warn!("allowed_token_hosts is empty: no upstream can use the plugin");
        }
        let plugin: Arc<dyn AuthPlugin> = Arc::new(build(&cfg).await?);
        bind_plugin_instances::<AuthPluginV1, _>(
            &ctx.client_hub(),
            ctx.gts_publication_manifest()?.documents(),
            &plugin,
        )
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "gear_tests.rs"]
mod gear_tests;
