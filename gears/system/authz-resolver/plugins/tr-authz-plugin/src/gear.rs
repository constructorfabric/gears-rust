//! TR `AuthZ` resolver plugin gear.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use authz_resolver_sdk::plugin_api::BatchConcurrency;
use authz_resolver_sdk::{AuthZResolverPluginClient, AuthZResolverPluginSpecV1};
use tenant_resolver_sdk::HubTenantResolver;
use toolkit::Gear;
use toolkit::context::GearCtx;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use tracing::info;
use types_registry_sdk::GtsId;

use crate::config::TrAuthZPluginConfig;
use crate::domain::Service;

/// The GTS segment of this plugin's instance.
const INSTANCE_SEGMENT: &str = "cf.builtin.tr_authz_resolver.plugin.v1";

/// TR-based `AuthZ` resolver plugin gear.
///
/// Resolves tenant hierarchy via `TenantResolverApi` instead of
/// accessing Resource Group directly. The resolver is taken from `ClientHub` on
/// each evaluation, so the plugin starts without one; until one is registered
/// every evaluation fails with `ServiceUnavailable` (fail closed).
///
/// The runtime publishes the instance built from the configuration
/// (`entities`) — locally or to a remote registry — and calls `init` only once
/// it is admitted; `init` binds the scoped client to the admitted instance.
#[toolkit::consumes(contract = tenant_resolver_sdk::TenantResolverApi, from = "tenant-resolver")]
#[toolkit::gear(
    name = "tr-authz-plugin",
    gts_publication(entities = Self::plugin_instance),
)]
pub struct TrAuthZPlugin {
    service: OnceLock<Arc<Service>>,
}

impl Default for TrAuthZPlugin {
    fn default() -> Self {
        Self {
            service: OnceLock::new(),
        }
    }
}

impl TrAuthZPlugin {
    /// The publication's config-only documents: the plugin instance.
    fn plugin_instance(
        inputs: &GtsPublicationInputs<'_>,
    ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
        let cfg: TrAuthZPluginConfig = inputs.config_or_default()?;
        let (id, document) = PluginV1::<AuthZResolverPluginSpecV1>::build_registration(
            INSTANCE_SEGMENT,
            cfg.vendor,
            cfg.priority,
        )?;
        Ok(vec![(GtsId::try_new(id.as_ref())?, document)])
    }
}

#[async_trait]
impl Gear for TrAuthZPlugin {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        if self.service.get().is_some() {
            anyhow::bail!("{} gear already initialized", Self::MODULE_NAME);
        }

        let cfg: TrAuthZPluginConfig = ctx.config_or_default()?;
        info!(
            vendor = %cfg.vendor,
            priority = cfg.priority,
            "Loaded TR AuthZ plugin configuration"
        );

        // The resolver is looked up in the hub at each evaluation: it may be
        // registered after this plugin, and until it is every evaluation fails
        // with `ServiceUnavailable` rather than answering a decision.
        let tr = HubTenantResolver::new(&ctx.client_hub());

        let batch_concurrency = BatchConcurrency::from_config(&cfg.batch)?;
        let service = Arc::new(Service::over_hub(tr).with_batch_concurrency(batch_concurrency));
        self.service
            .set(service.clone())
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;

        // The instance was admitted before `init`: bind the scoped client to
        // it, as the admitted manifest lists it.
        let api: Arc<dyn AuthZResolverPluginClient> = service;
        bind_plugin_instances::<AuthZResolverPluginSpecV1, _>(
            &ctx.client_hub(),
            ctx.gts_publication_manifest()?.documents(),
            &api,
        )
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "gear_tests.rs"]
mod gear_tests;
