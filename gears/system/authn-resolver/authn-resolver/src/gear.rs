//! `AuthN` resolver gear.

use std::future::Future;
use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use authn_resolver_sdk::AuthNResolverApi;
use axum::http::{HeaderValue, StatusCode, header};
use toolkit::api::{OpenApiRegistry, RestRouteOptions};
use toolkit::client_hub::ClientHub;
use toolkit::context::GearCtx;
use toolkit::{Gear, RestApiCapability};
use toolkit_contract::policy::PolicyStack;
use toolkit_contract::wiring::ClientWiring;
use tracing::info;

use crate::config::{AuthNResolverConfig, RestConfig};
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
///
/// With `rest.enabled` (off by default) the gear also serves the contract's
/// internal REST projection (`/authn-resolver/v1`) and is advertised in the
/// directory: it plays the remote `AuthN` role. The routes use a gear-owned
/// local client, never whatever the Hub holds, and a REST provider wiring of
/// its own contract is refused at boot, so the routes cannot proxy to
/// themselves.
#[toolkit::consumes(contract = types_registry_sdk::PlatformTypesRegistryApi, from = "types-registry")]
#[toolkit::gear(
    name = "authn-resolver",
    capabilities = [rest],
    gts_publication(crates = [authn_resolver_sdk]),
)]
#[toolkit::provides(
    contract = authn_resolver_sdk::AuthNResolverApi,
    local = Self::build_local,
    transports = [local, rest],
)]
pub struct AuthNResolver {
    service: OnceLock<Arc<Service>>,
    rest: OnceLock<RestConfig>,
}

impl Default for AuthNResolver {
    fn default() -> Self {
        Self {
            service: OnceLock::new(),
            rest: OnceLock::new(),
        }
    }
}

/// The `clients.provides` key of [`AuthNResolverApi`].
const PROVIDES_KEY: &str = "auth_n_resolver_api";

/// Both operations of the REST projection.
const OPERATIONS: [&str; 2] = ["authenticate", "exchange_client_credentials"];

/// Problem statuses both routes document beyond the standard errors: the
/// body limit, the JSON extractor, and the handler's own failures.
const EXTRA_PROBLEM_STATUSES: [StatusCode; 5] = [
    StatusCode::PAYLOAD_TOO_LARGE,
    StatusCode::UNSUPPORTED_MEDIA_TYPE,
    StatusCode::UNPROCESSABLE_ENTITY,
    StatusCode::NOT_IMPLEMENTED,
    StatusCode::SERVICE_UNAVAILABLE,
];

/// Mark a route response as not cacheable: it may carry an identity or an
/// issued access token.
async fn no_store(mut response: axum::response::Response) -> axum::response::Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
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
        cfg.validate()?;
        tracing::Span::current().record("vendor", cfg.vendor.as_str());
        info!(vendor = %cfg.vendor, rest_enabled = cfg.rest.enabled);

        // The routes serve the local service; a REST wiring of the resolver's
        // own contract would make them call themselves.
        if let ClientWiring::Rest { .. } = toolkit::wiring::read_wiring(ctx, PROVIDES_KEY)? {
            anyhow::bail!(
                "gears.authn-resolver.clients.provides.{PROVIDES_KEY}: the AuthN resolver serves \
                 its own contract locally; a REST provider wiring is not supported"
            );
        }
        self.rest
            .set(cfg.rest.clone())
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;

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

impl RestApiCapability for AuthNResolver {
    /// Mount `/authn-resolver/v1` when `rest.enabled`; otherwise nothing.
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: axum::Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<axum::Router> {
        let rest = self
            .rest
            .get()
            .ok_or_else(|| anyhow::anyhow!("authn-resolver registers REST only after init"))?;
        if !rest.enabled {
            return Ok(router);
        }
        let service = self
            .service
            .get()
            .ok_or_else(|| anyhow::anyhow!("authn-resolver registers REST only after init"))?;
        let local: Arc<dyn AuthNResolverApi> =
            Arc::new(AuthNResolverLocalClient::new(Arc::clone(service)));

        let mut options = RestRouteOptions::default();
        for operation in OPERATIONS {
            options = options.body_limit(operation, rest.max_body_bytes);
            for status in EXTRA_PROBLEM_STATUSES {
                options = options.problem_status(operation, status);
            }
        }
        options.check_operations(&OPERATIONS)?;

        let contract_routes = authn_resolver_sdk::register_auth_n_resolver_api_rest_routes_with(
            axum::Router::new(),
            openapi,
            local,
            &options,
        )?
        .layer(axum::middleware::map_response(no_store));
        Ok(router.merge(contract_routes))
    }

    /// Only the instance playing the remote `AuthN` role is a directory
    /// candidate.
    fn advertised_in_directory(&self) -> bool {
        self.rest.get().is_some_and(|rest| rest.enabled)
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

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "rest_tests.rs"]
mod rest_tests;
