//! The identity resolver gear.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use axum::http::{HeaderValue, StatusCode, header};
use identity_resolver_sdk::{IdentityDirectoryApi, IdentityResolverApi};
use toolkit::api::{OpenApiRegistry, RestRouteOptions};
use toolkit::context::GearCtx;
use toolkit::{Gear, RestApiCapability};
use toolkit_contract::policy::PolicyStack;
use toolkit_contract::wiring::ClientWiring;

use crate::config::{IdentityResolverConfig, RestConfig};
use crate::domain::{
    DirectoryService, IdentityDirectoryLocalClient, IdentityResolverLocalClient, Service,
};
use crate::infra::metrics::build_default_adapter;

/// The identity resolver gear.
///
/// The runtime publishes the GTS type of the plugins, and each plugin publishes
/// its instance. The gear reads the instances from the types registry, which can
/// be in this process or in another one, and selects the plugin of the
/// configured vendor. It does so only after every gear of the process has had its
/// `init`, because a plugin binds its client there: until its own `post_init` the
/// gear answers each call with `ServiceUnavailable`. An embedded resolver then
/// selects with the first call.
///
/// `#[toolkit::provides]` puts `IdentityResolverApi` and `IdentityDirectoryApi` into
/// `ClientHub`. Each has a plugin of its own, and either works without the other. The gear
/// can also serve each of them to other processes: the first one with `rest.enabled` under
/// `/identity-resolver/v1`, the second one with `rest.directory_enabled` under
/// `/identity-resolver/v1/directory`. Both are off by default, and neither needs the
/// other. The plugin of a contract that is served is selected in `post_init` already,
/// before the host mounts the routes and lists the gear in the service directory.
///
/// With a REST wiring of `identity_directory_api` the client in `ClientHub` is one for a
/// resolver in another process. So a process can have a plugin for the first contract
/// only and still get both. The routes of the second one are then off here.
#[toolkit::consumes(contract = types_registry_sdk::PlatformTypesRegistryApi, from = "types-registry")]
#[toolkit::gear(
    name = "identity-resolver",
    capabilities = [rest],
    gts_publication(crates = [identity_resolver_sdk]),
)]
#[toolkit::provides(
    contract = identity_resolver_sdk::IdentityResolverApi,
    local = self.build_resolver,
    transports = [local, rest],
)]
#[toolkit::provides(
    contract = identity_resolver_sdk::IdentityDirectoryApi,
    local = self.build_directory,
    transports = [local, rest],
)]
#[derive(Default)]
pub struct IdentityResolver {
    state: OnceLock<State>,
}

/// What `init` sets.
struct State {
    service: Arc<Service>,
    directory: Arc<DirectoryService>,
    rest: RestConfig,
}

/// The `clients.provides` key of [`IdentityResolverApi`].
const RESOLVER_KEY: &str = "identity_resolver_api";

/// The `clients.provides` key of [`IdentityDirectoryApi`].
const DIRECTORY_KEY: &str = "identity_directory_api";

/// The operations of the REST projection of [`IdentityResolverApi`].
const RESOLVER_OPERATIONS: [&str; 2] = ["get_direct_group_ids", "get_group_state"];

/// The operations of the REST projection of [`IdentityDirectoryApi`].
const DIRECTORY_OPERATIONS: [&str; 3] = ["get_users", "get_groups", "is_user_in_tenant"];

/// Problem statuses that all routes document in addition to the standard
/// errors: the body limit, the JSON extractor, and no usable plugin.
const EXTRA_PROBLEM_STATUSES: [StatusCode; 4] = [
    StatusCode::PAYLOAD_TOO_LARGE,
    StatusCode::UNSUPPORTED_MEDIA_TYPE,
    StatusCode::UNPROCESSABLE_ENTITY,
    StatusCode::SERVICE_UNAVAILABLE,
];

/// Marks a response as not cacheable: an answer is true at the moment of the call, and
/// some answers are for one viewer only.
async fn no_store(mut response: axum::response::Response) -> axum::response::Response {
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// Whether the wiring of the provided contract `key` is a client for another process.
fn is_remote(ctx: &GearCtx, key: &str) -> anyhow::Result<bool> {
    let wiring = toolkit::wiring::read_wiring(ctx, key)?;
    Ok(matches!(wiring, ClientWiring::Rest { .. }))
}

/// The options of the routes of `operations`.
fn route_options(operations: &[&'static str], rest: &RestConfig) -> RestRouteOptions {
    let mut options = RestRouteOptions::default();
    for &operation in operations {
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

    fn resolver(&self) -> anyhow::Result<Arc<dyn IdentityResolverApi>> {
        let service = Arc::clone(&self.state()?.service);
        Ok(Arc::new(IdentityResolverLocalClient::new(service)))
    }

    fn directory(&self) -> anyhow::Result<Arc<dyn IdentityDirectoryApi>> {
        let service = Arc::clone(&self.state()?.directory);
        Ok(Arc::new(IdentityDirectoryLocalClient::new(service)))
    }

    /// Factory of `#[toolkit::provides]` for [`IdentityResolverApi`].
    fn build_resolver(
        &self,
        _ctx: &GearCtx,
        _policies: Arc<PolicyStack>,
    ) -> anyhow::Result<Arc<dyn IdentityResolverApi>> {
        self.resolver()
    }

    /// Factory of `#[toolkit::provides]` for [`IdentityDirectoryApi`].
    fn build_directory(
        &self,
        _ctx: &GearCtx,
        _policies: Arc<PolicyStack>,
    ) -> anyhow::Result<Arc<dyn IdentityDirectoryApi>> {
        self.directory()
    }
}

#[async_trait]
impl Gear for IdentityResolver {
    #[tracing::instrument(skip_all, fields(vendor, directory_vendor))]
    async fn init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let cfg: IdentityResolverConfig = ctx.config_or_default()?;
        cfg.validate()?;
        let directory_vendor = cfg.directory_vendor().to_owned();
        tracing::Span::current()
            .record("vendor", cfg.vendor.as_str())
            .record("directory_vendor", directory_vendor.as_str());
        // With a REST wiring this gear would send the calls to another resolver, or back
        // to itself. Then its own plugin would not matter.
        anyhow::ensure!(
            !is_remote(ctx, RESOLVER_KEY)?,
            "gears.{}.clients.provides.{RESOLVER_KEY}: the identity resolver answers this \
             contract itself; a REST provider wiring is not supported",
            Self::MODULE_NAME
        );
        // The identity directory can come from another process, but not when this one
        // serves it: the routes and the gears here would then give different answers,
        // and the endpoint could be this process.
        let directory_is_remote = is_remote(ctx, DIRECTORY_KEY)?;
        anyhow::ensure!(
            !(directory_is_remote && cfg.rest.directory_enabled),
            "gears.{}.clients.provides.{DIRECTORY_KEY}: a REST provider wiring takes the \
             identity directory from another process, and `rest.directory_enabled` serves it \
             from this one; use one of the two",
            Self::MODULE_NAME
        );
        tracing::info!(
            vendor = %cfg.vendor,
            directory_vendor = %directory_vendor,
            rest_enabled = cfg.rest.enabled,
            directory_enabled = cfg.rest.directory_enabled,
            directory_is_remote
        );
        if directory_is_remote && cfg.directory.vendor.is_some() {
            tracing::warn!(
                "`directory.vendor` is ignored: the wiring of `{DIRECTORY_KEY}` takes the \
                 identity directory from another process"
            );
        }

        let plugin_timeout = cfg.plugin_timeout();
        let metrics = build_default_adapter();
        let directory = DirectoryService::new(
            ctx.client_hub(),
            directory_vendor,
            plugin_timeout,
            metrics.clone(),
        );
        let service = Service::new(ctx.client_hub(), cfg.vendor, plugin_timeout, metrics);
        let state = State {
            service: Arc::new(service),
            directory: Arc::new(directory),
            rest: cfg.rest,
        };
        self.state
            .set(state)
            .map_err(|_| anyhow::anyhow!("{} gear already initialized", Self::MODULE_NAME))?;
        self.wire_identity_resolver_api(ctx).await?;
        self.wire_identity_directory_api(ctx).await
    }

    /// Every plugin of the process has bound its client now. Selects the plugins of the
    /// contracts that the gear serves over REST, before another process can call it.
    async fn post_init(&self, ctx: &GearCtx) -> anyhow::Result<()> {
        let state = self.state()?;
        state.service.plugins_are_bound();
        state.directory.plugins_are_bound();
        let cancel = ctx.cancellation_token();
        if state.rest.enabled {
            state.service.await_selection(cancel).await?;
        }
        if state.rest.directory_enabled {
            state.directory.await_selection(cancel).await?;
        }
        Ok(())
    }
}

impl RestApiCapability for IdentityResolver {
    /// Mounts the routes of `IdentityResolverApi` with `rest.enabled`, and those of
    /// `IdentityDirectoryApi` with `rest.directory_enabled`. Without both it mounts
    /// nothing.
    fn register_rest(
        &self,
        _ctx: &GearCtx,
        router: axum::Router,
        openapi: &dyn OpenApiRegistry,
    ) -> anyhow::Result<axum::Router> {
        let rest = &self.state()?.rest;
        if !rest.serves() {
            return Ok(router);
        }

        // The clients of this gear, and not those in the Hub: they can be the ones of
        // another resolver.
        let mut contracts = axum::Router::new();
        if rest.enabled {
            contracts = identity_resolver_sdk::register_identity_resolver_api_rest_routes_with(
                contracts,
                openapi,
                self.resolver()?,
                &route_options(&RESOLVER_OPERATIONS, rest),
            )?;
        }
        if rest.directory_enabled {
            contracts = identity_resolver_sdk::register_identity_directory_api_rest_routes_with(
                contracts,
                openapi,
                self.directory()?,
                &route_options(&DIRECTORY_OPERATIONS, rest),
            )?;
        }
        Ok(router.merge(contracts.layer(axum::middleware::map_response(no_store))))
    }

    /// Only a resolver that serves at least one contract is listed in the service
    /// directory.
    fn advertised_in_directory(&self) -> bool {
        self.state.get().is_some_and(|state| state.rest.serves())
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
