//! Tenant Resolver SDK
//!
//! The public contracts of the `tenant-resolver` gear:
//!
//! - [`PlatformTenantResolverApi`]: reads of the tenant hierarchy, for consumer gears;
//! - [`TenantResolverPluginBackend`]: the tenant source behind the resolver, for
//!   plugins;
//! - [`models`]: tenants, options and responses, all `#[non_exhaustive]`
//!   except the fixed [`TenantId`] newtype;
//! - [`error`]: canonical errors and [`is_tenant_not_found`];
//! - [`paging`]: the opaque cursor of `get_descendants`; for plugins, [`paginate`]
//!   over a loaded subtree, or [`resume_path`] and [`cursor_after`] over a source
//!   that pages itself;
//! - [`PlatformTenantResolverApiExt`]: the read of a whole subtree over every page
//!   ([`PlatformTenantResolverApiExt::get_all_descendants`]), with a bound the caller
//!   chooses;
//! - `testing` (feature `test-util`): `MockTenantResolver`, an in-memory
//!   `TenantTree` and the plugin conformance suite;
//! - [`from_hub`]: the client a consumer holds; it takes the resolver from
//!   `ClientHub` on every call (`ServiceUnavailable` while none is registered).
//!   Temporary, until `ClientHub::bind`;
//! - [`TenantResolverPluginSpecV1`]: GTS schema for plugin discovery, a fixed
//!   unit marker; a schema with another shape is a new type.
//!
//! Both contracts are on the platform plane: pass
//! `PlatformSecurityContext::outbound_marker()`.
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
