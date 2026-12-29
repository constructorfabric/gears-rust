//! Tenant resolver gear.

use std::future::Future;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::http::{HeaderValue, header};
use tenant_resolver_sdk::PlatformTenantResolverApi;
use toolkit::api::{OpenApiRegistry, RestRouteOptions};
use toolkit::context::GearCtx;
use toolkit::{ClientHub, Gear, RestApiCapability};
use toolkit_contract::policy::PolicyStack;
use tracing::info;

use crate::config::{RestConfig, TenantResolverConfig};
use crate::domain::{Service, TenantResolverLocalClient};

/// The runtime publishes `TenantResolverPluginSpecV1` before `init`. Plugin discovery
/// uses `PlatformTypesRegistryApi` locally or via directory-resolved REST.
///
/// `provides` registers one [`TenantResolverLocalClient`] in `ClientHub`.
/// [`refuse_remote_wiring`] rejects remote `clients.provides` bindings at startup.
///
/// Embedded resolvers select a plugin on first use. With `rest.enabled` (off by default),
/// selection runs in `post_init` after plugins bind. The gear then advertises itself and
/// serves `/tenant-resolver/v1/platform` using its own local client, bypassing hub
/// lookup.
#[toolkit::consumes(contract = types_registry_sdk::PlatformTypesRegistryApi, from = "types-registry")]
#[toolkit::gear(
    name = "tenant-resolver",
    capabilities = [rest],
    gts_publication(crates = [tenant_resolver_sdk]),
)]
#[toolkit::provides(
    contract = tenant_resolver_sdk::PlatformTenantResolverApi,
    local = Self::build_local,
    transports = [local, rest],
)]
#[derive(Default)]
pub(crate) struct TenantResolver {
    service: OnceLock<Arc<Service>>,
    rest: OnceLock<RestConfig>,
}

/// The only operation with a body: its limit is `rest.max_body_bytes`.
const LOOKUP: &str = "get_tenants";

/// Marks a route response as not cacheable: tenant state changes.
async fn no_store(mut response: axum::response::Response) -> axum::response::Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

impl TenantResolver {
    fn already_initialized() -> anyhow::Error {
        anyhow::anyhow!("tenant-resolver gear already initialized")
    }

    fn service(&self, stage: &str) -> anyhow::Result<&Arc<Service>> {
        self.service
            .get()
            .ok_or_else(|| anyhow::anyhow!("tenant-resolver {stage} runs only after init"))
    }

    /// `provides` factory: the client `init` holds in the hub while it wires the
    /// contract (the factory receives a context, not the gear).
    fn build_local(
        ctx: &GearCtx,
        _policies: Arc<PolicyStack>,
    ) -> anyhow::Result<Arc<dyn PlatformTenantResolverApi>> {
        let client = ctx
            .client_hub()
            .get::<TenantResolverLocalClient>()
            .map_err(|_| anyhow::anyhow!("tenant-resolver wires its API only from init"))?;
        Ok(client)
    }
}

#[async_trait]
impl Gear for TenantResolver {
    #[tracing::instrument(skip_all, fields(vendor))]
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let cfg: TenantResolverConfig = ctx.config_or_default()?;
        cfg.validate()?;
        tracing::Span::current().record("vendor", cfg.vendor.as_str());
        info!(vendor = %cfg.vendor, rest_enabled = cfg.rest.enabled, "wiring tenant-resolver");
        refuse_remote_wiring(ctx.config_provider(), ctx.gear_name())?;

        self.rest
            .set(cfg.rest)
            .map_err(|_| Self::already_initialized())?;
        let hub = ctx.client_hub();
        let svc = Arc::new(Service::new(Arc::clone(&hub), cfg.vendor));
        self.service
            .set(Arc::clone(&svc))
            .map_err(|_| Self::already_initialized())?;
        held_while(
            &hub,
            Arc::new(TenantResolverLocalClient::new(svc)),
            self.wire_platform_tenant_resolver_api(ctx),
        )
        .await
    }

    /// Select after plugins bind and before routes or directory registration go live.
    async fn post_init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        if !self.advertised_in_directory() {
            return Ok(());
        }
        self.service("post_init")?
            .await_selection(ctx.cancellation_token())
            .await?;
        info!("the dedicated tenant resolver has a plugin and starts serving");
        Ok(())
    }
}

impl RestApiCapability for TenantResolver {
    /// Mounts `/tenant-resolver/v1/platform` when `rest.enabled`; otherwise nothing.
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: axum::Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<axum::Router> {
        let rest = self
            .rest
            .get()
            .ok_or_else(|| anyhow::anyhow!("tenant-resolver register_rest runs only after init"))?;
        if !rest.enabled {
            return Ok(router);
        }
        // The gear's own local client: the Hub may hold another resolver.
        let local: Arc<dyn PlatformTenantResolverApi> = Arc::new(TenantResolverLocalClient::new(
            Arc::clone(self.service("register_rest")?),
        ));
        let options = RestRouteOptions::default().body_limit(LOOKUP, rest.max_body_bytes);
        let contract_routes =
            tenant_resolver_sdk::register_platform_tenant_resolver_api_rest_routes_with(
                axum::Router::new(),
                openapi,
                local,
                &options,
            )?
            .layer(axum::middleware::map_response(no_store));
        Ok(router.merge(contract_routes))
    }

    /// Only the instance playing the remote role is a directory candidate.
    fn advertised_in_directory(&self) -> bool {
        self.rest.get().is_some_and(|rest| rest.enabled)
    }
}

/// Register `value` in `hub` for the duration of `wire` only, and return what `wire`
/// returns: the entry is gone afterwards, whether wiring succeeded, failed, panicked or
/// was dropped unfinished.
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

const PROVIDED_CONTRACT: &str = "platform_tenant_resolver_api";

/// Refuse a `clients.provides` entry that binds the contract remotely: the gear
/// serves it itself, and a remote binding would point it at itself.
fn refuse_remote_wiring(
    cfg: &dyn toolkit::config::ConfigProvider,
    gear: &str,
) -> anyhow::Result<()> {
    if !matches!(
        toolkit::clients_config::provided_wiring(cfg, gear, PROVIDED_CONTRACT)?,
        toolkit::clients_config::ClientWiring::Local
    ) {
        anyhow::bail!(
            "gears.{gear}.clients.provides.{PROVIDED_CONTRACT}: tenant-resolver serves this contract \
             itself; remove the entry or set transport `local`"
        );
    }
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "gear_tests.rs"]
mod gear_tests;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "rest_tests.rs"]
mod rest_tests;
