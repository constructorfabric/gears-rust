//! The identity resolver gear.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::http::{HeaderValue, StatusCode, header};
use identity_resolver_sdk::IdentityResolverApi;
use toolkit::api::{OpenApiRegistry, RestRouteOptions};
use toolkit::context::GearCtx;
use toolkit::{Gear, RestApiCapability};
use toolkit_contract::policy::PolicyStack;
use toolkit_contract::wiring::ClientWiring;

use crate::config::{IdentityResolverConfig, RestConfig};
use crate::domain::{IdentityResolverLocalClient, Service};
use crate::infra::metrics::build_default_adapter;

/// The identity resolver gear.
///
/// The runtime publishes the GTS type of the plugins, and each plugin publishes
/// its instance. The gear reads the instances from the types registry, which can
/// be in this process or in another one, and selects the plugin of the
/// configured vendor. It does so only after every gear of the process has had its
/// `init`, because a plugin binds its client there: until its own `post_init` the
/// gear answers each call with `ServiceUnavailable`. After that the first call selects the
/// plugin.
///
/// The gear waits for no other service in its start-up, as the platform demands, and it
/// does not need a plugin there. Without a usable one each call is `ServiceUnavailable` or
/// `Internal`, with a warning that has the reason. The next call tries again.
///
/// `#[toolkit::provides]` puts `IdentityResolverApi` into `ClientHub`. With
/// `rest.enabled` the gear also serves it to other processes, under
/// `/identity-resolver/v1`. That is off by default. The routes are there, and the service
/// directory lists the gear, before a plugin is selected.
///
/// With a REST wiring of `identity_resolver_api` the client in `ClientHub` is one for a
/// resolver in another process. So a process without a plugin still gets the contract.
/// The routes are then off here.
#[toolkit::consumes(contract = types_registry_sdk::PlatformTypesRegistryApi, from = "types-registry")]
#[toolkit::gear(
    name = "identity-resolver",
    capabilities = [rest],
    gts_publication(crates = [identity_resolver_sdk]),
)]
#[toolkit::provides(
    contract = identity_resolver_sdk::IdentityResolverApi,
    local = self.build_client,
    transports = [local, rest],
)]
#[derive(Default)]
pub struct IdentityResolver {
    state: OnceLock<State>,
}

/// What `init` sets.
struct State {
    service: Arc<Service>,
    rest: RestConfig,
}

/// The `clients.provides` key of [`IdentityResolverApi`].
const WIRING_KEY: &str = "identity_resolver_api";

/// The operations of the REST projection of [`IdentityResolverApi`].
const OPERATIONS: [&str; 2] = ["get_users", "is_user_in_tenant"];

/// Problem statuses that all routes document in addition to the standard
/// errors: the body limit, the JSON extractor, and no usable plugin.
const EXTRA_PROBLEM_STATUSES: [StatusCode; 4] = [
    StatusCode::PAYLOAD_TOO_LARGE,
    StatusCode::UNSUPPORTED_MEDIA_TYPE,
    StatusCode::UNPROCESSABLE_ENTITY,
    StatusCode::SERVICE_UNAVAILABLE,
];

/// Marks a response as not cacheable: an answer is true at the moment of the call, and
/// it is for one viewer only.
async fn no_store(mut response: axum::response::Response) -> axum::response::Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Whether the wiring of the contract is a client for another process.
fn is_remote(ctx: &GearCtx) -> anyhow::Result<bool> {
    let wiring = toolkit::wiring::read_wiring(ctx, WIRING_KEY)?;
    Ok(matches!(wiring, ClientWiring::Rest { .. }))
}

/// The options of the routes.
fn route_options(rest: &RestConfig) -> RestRouteOptions {
    let mut options = RestRouteOptions::default();
    for operation in OPERATIONS {
        options = options.body_limit(operation, rest.max_body_bytes);
        for status in EXTRA_PROBLEM_STATUSES {
            options = options.problem_status(operation, status);
        }
    }
    options
}

impl IdentityResolver {
    /// What `init` has set, for the phases after it.
    fn state(&self) -> anyhow::Result<&State> {
        self.state
            .get()
            .ok_or_else(|| anyhow::anyhow!("{} gear is not initialized", Self::MODULE_NAME))
    }

    /// The client of this gear. It is not the one in the Hub, which can be the client of
    /// another resolver.
    fn client(&self) -> anyhow::Result<Arc<dyn IdentityResolverApi>> {
        let service = Arc::clone(&self.state()?.service);
        Ok(Arc::new(IdentityResolverLocalClient::new(service)))
    }

    /// Factory of `#[toolkit::provides]` for [`IdentityResolverApi`].
    fn build_client(
        &self,
        _ctx: &GearCtx,
        _policies: Arc<PolicyStack>,
    ) -> anyhow::Result<Arc<dyn IdentityResolverApi>> {
        self.client()
    }
}

#[async_trait]
impl Gear for IdentityResolver {
    #[tracing::instrument(skip_all, fields(vendor))]
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let cfg: IdentityResolverConfig = ctx.config_or_default()?;
        cfg.validate()?;
        tracing::Span::current().record("vendor", cfg.vendor.as_str());
        // The contract can come from another process, but not when this one serves it:
        // the routes and the gears here would then give different answers, and the
        // endpoint could be this process.
        let remote = is_remote(ctx)?;
        anyhow::ensure!(
            !(remote && cfg.rest.enabled),
            "gears.{}.clients.provides.{WIRING_KEY}: a REST provider wiring takes the \
             contract from another process, and `rest.enabled` serves it from this one; use \
             one of the two",
            Self::MODULE_NAME
        );
        tracing::info!(
            vendor = %cfg.vendor,
            rest_enabled = cfg.rest.enabled,
            remote
        );

        let plugin_timeout = cfg.plugin_timeout();
        let metrics = build_default_adapter();
        let service = Service::new(ctx.client_hub(), cfg.vendor, plugin_timeout, metrics);
        let state = State {
            service: Arc::new(service),
            rest: cfg.rest,
        };
        self.state
            .set(state)
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        self.wire_identity_resolver_api(ctx).await
    }

    /// Every plugin of the process has bound its client now, so the next call selects one.
    /// Nothing is selected here: the types registry can be in another process, and a gear
    /// must not wait for one in its start-up.
    async fn post_init(&self, _ctx: &GearCtx) -> anyhow::Result<()> {
        self.state()?.service.plugins_are_bound();
        Ok(())
    }
}

impl RestApiCapability for IdentityResolver {
    /// Mounts the routes of `IdentityResolverApi` with `rest.enabled`. Without it it
    /// mounts nothing.
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: axum::Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<axum::Router> {
        let rest = &self.state()?.rest;
        if !rest.enabled {
            return Ok(router);
        }
        let contract = identity_resolver_sdk::register_identity_resolver_api_rest_routes_with(
            axum::Router::new(),
            openapi,
            self.client()?,
            &route_options(rest),
        )?;
        Ok(router.merge(contract.layer(axum::middleware::map_response(no_store))))
    }

    /// Only a resolver that serves the contract is listed in the service directory.
    fn advertised_in_directory(&self) -> bool {
        self.state.get().is_some_and(|state| state.rest.enabled)
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "gear_tests.rs"]
mod gear_tests;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "rest_tests.rs"]
mod rest_tests;
