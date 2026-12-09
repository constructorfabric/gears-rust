//! `AuthN` resolver gear.

use std::future::Future;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use authn_resolver_sdk::AuthNResolverApi;
use toolkit::Gear;
use toolkit::client_hub::ClientHub;
use toolkit::context::GearCtx;
use toolkit_contract::policy::PolicyStack;
use tracing::info;

use crate::config::AuthNResolverConfig;
use crate::domain::{AuthNResolverLocalClient, Service};

/// `AuthN` Resolver gear.
///
/// This gear:
/// 1. Discovers plugin instances via types-registry
/// 2. Routes requests to the selected plugin based on vendor configuration
///
/// The registry is consumed, not linked: `PlatformTypesRegistryApi` is the registry's own
/// local client where the registry runs in this process, and its resolving REST client
/// otherwise. This gear publishes the SDK's `AuthNResolverPluginSpecV1` schema
/// (`gts_publication(...)`), admitted before any application `init`. Plugin discovery is lazy:
/// it happens on the first API call, after every plugin bound its client in `init`.
///
/// `AuthNResolverApi` is provided through `#[toolkit::provides]`: the local
/// factory wraps the [`Service`] built in `init` in a [`AuthNResolverLocalClient`]
/// (no SDK cache in process; the plugin decides what it reuses).
#[toolkit::consumes(contract = types_registry_sdk::PlatformTypesRegistryApi, from = "types-registry")]
#[toolkit::gear(
    name = "authn-resolver",
    gts_publication(crates = [authn_resolver_sdk]),
)]
#[toolkit::provides(
    contract = authn_resolver_sdk::AuthNResolverApi,
    local = Self::build_local,
    transports = [local],
)]
pub(crate) struct AuthNResolver {
    service: OnceLock<Arc<Service>>,
}

impl Default for AuthNResolver {
    fn default() -> Self {
        Self {
            service: OnceLock::new(),
        }
    }
}

/// The service `init` built, handed to [`AuthNResolver::build_local`] (which
/// receives only a context) through the Hub for the duration of wiring.
struct WiredService(Arc<Service>);

/// Register `value` in `hub` for the duration of `wire` only, and return what
/// `wire` returns: the entry is gone afterwards, whether wiring succeeded,
/// failed, panicked or was dropped unfinished.
async fn held_while<T: Send + Sync + 'static>(
    hub: &ClientHub,
    value: Arc<T>,
    wire: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<()> {
    /// Removes the held `T` from the hub when dropped.
    struct Held<'a, T: Send + Sync + 'static>(&'a ClientHub, std::marker::PhantomData<T>);

    impl<T: Send + Sync + 'static> Drop for Held<'_, T> {
        fn drop(&mut self) {
            self.0.remove::<T>();
        }
    }

    hub.register::<T>(value);
    let _held = Held::<T>(hub, std::marker::PhantomData);
    wire.await
}

impl AuthNResolver {
    /// Local factory invoked by `#[toolkit::provides]`: the service `init`
    /// built, behind the local client.
    fn build_local(
        ctx: &GearCtx,
        _policies: Arc<PolicyStack>,
    ) -> anyhow::Result<Arc<dyn AuthNResolverApi>> {
        let wired = ctx.client_hub().get::<WiredService>().map_err(|e| {
            anyhow::Error::new(e).context("authn-resolver wires its API only from init")
        })?;
        Ok(Arc::new(AuthNResolverLocalClient::new(Arc::clone(
            &wired.0,
        ))))
    }
}

#[async_trait]
impl Gear for AuthNResolver {
    #[tracing::instrument(skip_all, fields(vendor))]
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let cfg: AuthNResolverConfig = ctx.config_or_default()?;
        tracing::Span::current().record("vendor", cfg.vendor.as_str());
        info!(vendor = %cfg.vendor);

        let hub = ctx.client_hub();
        let svc = Arc::new(Service::new(Arc::clone(&hub), cfg.vendor));
        self.service
            .set(Arc::clone(&svc))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;

        // Register the API through the `provides` wiring. Its plugin instances
        // are admitted before this `init` and bound before anything is served,
        // so no gate is needed.
        held_while(
            &hub,
            Arc::new(WiredService(svc)),
            self.wire_auth_n_resolver_api(ctx),
        )
        .await?;

        // The tenant-plane bearer bridge for the OoP runtime to pick up
        // (if-absent, so an explicitly supplied authenticator wins).
        authn_resolver_sdk::publish_bearer_authenticator(&hub)?;
        Ok(())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "gear_tests.rs"]
mod gear_tests;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "in_process_tests.rs"]
mod in_process_tests;
