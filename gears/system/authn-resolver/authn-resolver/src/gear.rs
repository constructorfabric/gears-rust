//! `AuthN` resolver gear.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use authn_resolver_sdk::AuthNResolverApi;
use axum::http::{HeaderValue, StatusCode, header};
use toolkit::api::{OpenApiRegistry, RestRouteOptions};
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
/// it happens on the first API call, after every plugin bound its client in `init`. The
/// remote role (`rest.enabled`) selects in `post_init` instead, before it serves.
///
/// `#[toolkit::provides]` exposes `AuthNResolverApi` through an
/// [`AuthNResolverLocalClient`] backed by the [`Service`] built in `init`.
/// With `rest.enabled` (off by default), the gear registers in the directory
/// and serves internal routes under `/authn-resolver/v1`.
/// To prevent proxy loops, routes use the gear's own local client and
/// startup rejects REST provider wiring for this contract.
#[toolkit::consumes(contract = types_registry_sdk::PlatformTypesRegistryApi, from = "types-registry")]
#[toolkit::gear(
    name = "authn-resolver",
    capabilities = [rest],
    gts_publication(crates = [authn_resolver_sdk]),
)]
#[toolkit::provides(
    contract = authn_resolver_sdk::AuthNResolverApi,
    local = self.build_local,
    transports = [local, rest],
)]
#[derive(Default)]
pub struct AuthNResolver {
    service: OnceLock<Arc<Service>>,
    rest: OnceLock<RestConfig>,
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

impl AuthNResolver {
    /// Share the service created by `init` with the local contract client.
    fn build_local(
        &self,
        _ctx: &GearCtx,
        _policies: Arc<PolicyStack>,
    ) -> anyhow::Result<Arc<dyn AuthNResolverApi>> {
        let service = self.service.get().ok_or_else(|| {
            anyhow::anyhow!("authn-resolver wires its API only after service initialization")
        })?;
        Ok(Arc::new(AuthNResolverLocalClient::new(Arc::clone(service))))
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
        self.service
            .set(Arc::new(Service::new(Arc::clone(&hub), cfg.vendor)))
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;

        self.wire_auth_n_resolver_api(ctx).await?;

        // The tenant-plane bearer bridge for the OoP runtime to pick up
        // (if-absent, so an explicitly supplied authenticator wins).
        authn_resolver_sdk::publish_bearer_authenticator(&hub)?;
        Ok(())
    }

    /// The remote role (`rest.enabled`) is checked before it serves:
    /// `post_init` runs after every plugin bound its client and after proxy
    /// wiring, and before the routes go live and the directory advertises this
    /// instance. Local-only resolvers keep the lazy selection.
    async fn post_init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        if !self.advertised_in_directory() {
            return Ok(());
        }
        let service = self
            .service
            .get()
            .ok_or_else(|| anyhow::anyhow!("authn-resolver post_init runs only after init"))?;
        service.await_selection(ctx.cancellation_token()).await?;
        info!("the dedicated AuthN resolver has a plugin and starts serving");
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
