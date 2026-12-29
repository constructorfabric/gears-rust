//! Tenant Resolver SDK
//!
//! Consumers read the hierarchy through [`PlatformTenantResolverApi`]. The proxy
//! returned by [`from_hub`] looks up the resolver on each call. Calls fail with
//! `ServiceUnavailable` until registration.
//! [`PlatformTenantResolverApiExt::get_all_descendants`] collects all pages with an
//! optional size bound. See [`models`] for requests and responses and [`error`] for
//! canonical errors, including [`is_tenant_not_found`].
//!
//! Plugins implement [`TenantResolverPluginBackend`] and register a
//! [`TenantResolverPluginSpecV1`] instance. For [`paging`], use [`paginate`] on a loaded
//! subtree or [`resume_path`] and [`cursor_after`] for native paging. Feature `test-util`
//! adds `testing` with `MockTenantResolver`, `TenantTree` and the plugin conformance
//! suite.
//!
//! Both contracts use `PlatformSecurityContext::outbound_marker()`.
//!
//! ```ignore
//! use tenant_resolver_sdk::{
//!     GetAncestorsOptions, PlatformTenantResolverApi, PlatformTenantResolverApiExt, GetAllDescendantsOptions,
//!     is_tenant_not_found,
//! };
//! use toolkit_security::PlatformSecurityContext;
//!
//! // In `init`: the resolver may be registered later, so keep this client.
//! let resolver = tenant_resolver_sdk::from_hub(&gear_ctx.client_hub());
//! let ctx = PlatformSecurityContext::outbound_marker();
//!
//! match resolver.get_ancestors(ctx.clone(), tenant_id, GetAncestorsOptions::new()).await {
//!     Ok(chain) => { /* chain.tenant, chain.ancestors */ }
//!     Err(err) if is_tenant_not_found(&err) => { /* the tenant does not exist */ }
//!     Err(err) => return Err(err.into()),
//! }
//!
//! // The whole subtree of any size; `bounded(n)` refuses a larger one.
//! let subtree = resolver
//!     .get_all_descendants(ctx, tenant_id, GetAllDescendantsOptions::unbounded())
//!     .await?;
//! ```

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

// `tenant-resolver` publishes this crate's GTS declarations itself when configured to; see `gts`.
toolkit_gts::declare_gts_inventory!();

pub mod contract;
pub mod error;
pub mod ext;
pub mod gts;
mod hub;
pub mod models;
pub mod paging;
mod rest;
#[cfg(feature = "rest-client")]
pub mod rest_client;
#[cfg(feature = "rest-server")]
mod rest_server;

#[cfg(any(test, feature = "test-util"))]
#[cfg_attr(coverage_nightly, coverage(off))]
pub mod testing;

pub use contract::{
    PlatformTenantResolverApi, TenantResolverPluginBackend, platform_tenant_resolver_api_ir,
    tenant_resolver_plugin_backend_ir,
};
pub use error::{is_tenant_not_found, tenant_not_found};
pub use ext::{AllDescendants, GetAllDescendantsOptions, PlatformTenantResolverApiExt};
pub use gts::TenantResolverPluginSpecV1;
pub use hub::from_hub;
pub use models::{
    BarrierMode, DescendantsPageInfo, GetAncestorsOptions, GetAncestorsResponse,
    GetDescendantsOptions, GetDescendantsPage, GetRootTenantOptions, GetRootTenantResponse,
    GetTenantOptions, GetTenantResponse, GetTenantsRequest, GetTenantsResponse, HasStatus,
    IsAncestorOptions, IsAncestorResponse, MAX_GET_TENANTS_BODY_BYTES, MAX_GET_TENANTS_IDS,
    TenantId, TenantInfo, TenantRef, TenantStatus, matches_status,
};
pub use paging::{
    DEFAULT_DESCENDANTS_LIMIT, DescendantsCursor, MAX_CURSOR_BYTES, MAX_CURSOR_DEPTH,
    MAX_DESCENDANTS_LIMIT, cursor_after, paginate, resume_path, validate_descendants_options,
};
pub use rest::{PlatformTenantResolverApiRest, platform_tenant_resolver_api_rest_http_binding};
#[cfg(feature = "rest-client")]
pub use rest_client::{
    PlatformTenantResolverApiRestClient, PlatformTenantResolverApiRestResolvingClient,
};
#[cfg(feature = "rest-server")]
pub use rest_server::{
    register_platform_tenant_resolver_api_rest_routes,
    register_platform_tenant_resolver_api_rest_routes_with,
};
