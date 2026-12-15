//! E2E policy `AuthZ` resolver plugin gear.
//!
//! Publishes one `PluginV1<AuthZResolverPluginSpecV1>` instance built from the configuration and
//! binds a scoped [`AuthZResolverPluginClient`] answering from the compiled policy. Test hosts
//! only; never deploy.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use authz_resolver_sdk::plugin_api::BatchConcurrency;
use authz_resolver_sdk::{AuthZResolverPluginClient, AuthZResolverPluginSpecV1};
use toolkit::Gear;
use toolkit::context::GearCtx;
use toolkit::gts::PluginV1;
use toolkit::gts_publication::GtsPublicationInputs;
use toolkit::plugins::bind_plugin_instances;
use tracing::info;
use types_registry_sdk::GtsId;

use crate::config::OrdersTestAuthZPluginConfig;
use crate::domain::{Policy, Service};

/// The GTS segment of this plugin's instance.
const INSTANCE_SEGMENT: &str = "cf.builtin.bss_orders_test_authz_resolver.plugin.v1";

/// E2E policy `AuthZ` resolver plugin gear (test hosts only; never deploy).
///
/// The runtime publishes the plugin instance built from the configuration (`entities`) only
/// once the policy compiles, and calls `init` only once it is admitted; `init` binds the scoped
/// client to the admitted instance, before anything can select it.
#[toolkit::gear(
    name = "bss-orders-test-authz-plugin",
    gts_publication(entities = Self::plugin_instance),
)]
pub struct OrdersTestAuthZPlugin {
    /// The bound service; set once, by the first `init` that binds.
    service: Mutex<Option<Arc<Service>>>,
}

impl Default for OrdersTestAuthZPlugin {
    fn default() -> Self {
        Self {
            service: Mutex::new(None),
        }
    }
}

impl OrdersTestAuthZPlugin {
    /// The declared policy, compiled. A linked feature without a policy would publish a
    /// deny-all PDP that outranks the static plugin (priority 10 < 100): refuse it instead.
    fn policy(cfg: &OrdersTestAuthZPluginConfig) -> anyhow::Result<Policy> {
        if cfg.rules.is_empty() && cfg.unconditional_grants.is_empty() {
            anyhow::bail!(
                "{} gear: the `bss-orders-test-authz-plugin` config block declares no `rules` and no \
                 `unconditional_grants`; a linked e2e policy plugin needs a policy",
                Self::MODULE_NAME
            );
        }
        Ok(Policy::compile(cfg)?)
    }

    /// The publication's config-only documents: the plugin instance, published only for a
    /// policy that compiles, so a bad suite config refuses the publication and no `init` runs.
    fn plugin_instance(
        inputs: &GtsPublicationInputs<'_>,
    ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
        let cfg: OrdersTestAuthZPluginConfig = inputs.config_or_default()?;
        Self::policy(&cfg)?;
        BatchConcurrency::from_config(&cfg.batch)?;
        let (id, document) = PluginV1::<AuthZResolverPluginSpecV1>::build_registration(
            INSTANCE_SEGMENT,
            cfg.vendor,
            cfg.priority,
        )?;
        Ok(vec![(GtsId::try_new(id.as_ref())?, document)])
    }
}

#[async_trait]
impl Gear for OrdersTestAuthZPlugin {
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let cfg: OrdersTestAuthZPluginConfig = ctx.config_or_default()?;
        info!(
            vendor = %cfg.vendor,
            priority = cfg.priority,
            "Loaded plugin configuration"
        );
        let policy = Self::policy(&cfg)?;
        let (rules, grants) = (policy.rule_count(), policy.grant_count());
        let batch_concurrency = BatchConcurrency::from_config(&cfg.batch)?;
        // Every fallible step runs before the one-shot state is taken, so a refused `init`
        // leaves the gear as it was and a retry with the admitted manifest can still bind.
        let manifest = ctx.gts_publication_manifest()?;
        let service = Arc::new(Service::new(policy).with_batch_concurrency(batch_concurrency));
        {
            // Check, bind and set under one short lock: of two concurrent `init`s only one
            // reaches the hub.
            let mut bound = self
                .service
                .lock()
                .map_err(|_| anyhow::anyhow!("{} gear state poisoned", Self::MODULE_NAME))?;
            anyhow::ensure!(
                bound.is_none(),
                "{} gear already initialized",
                Self::MODULE_NAME
            );
            // The instance was admitted before `init`: bind the scoped client to it, as the
            // admitted manifest lists it.
            let api: Arc<dyn AuthZResolverPluginClient> = Arc::clone(&service) as _;
            bind_plugin_instances::<AuthZResolverPluginSpecV1, _>(
                &ctx.client_hub(),
                manifest.documents(),
                &api,
            )?;
            *bound = Some(service);
        }
        info!(
            policy_revision = %cfg.policy_revision,
            rules,
            grants,
            "e2e policy AuthZ plugin bound (test hosts only; never deploy)"
        );
        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "gear_tests.rs"]
mod gear_tests;
