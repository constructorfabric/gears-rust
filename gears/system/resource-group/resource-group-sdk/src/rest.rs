//! REST projections of [`ResourceGroupApi`](crate::ResourceGroupApi) and
//! [`PlatformResourceGroupReadApi`](crate::PlatformResourceGroupReadApi).
//!
//! `#[toolkit::contract(..., rest(...))]` generates them next to the traits in
//! [`api`](crate::api); this module is their public path. With the
//! `rest-client` feature that includes the clients and their
//! directory-resolving wrappers, which implement the contracts over HTTP.
//!
//! # Tenant plane: `/resource-group/v1`
//!
//! [`ResourceGroupApiRest`] binds the contract onto the gear's public REST
//! API. The gear registers all twelve routes in one registrar. Every route is
//! authenticated with the caller's bearer token, which the generated client
//! forwards from the `SecurityContext`; RG authorizes the original caller.
//! `DELETE /groups/{group_id}/cascade` is the same operation as
//! `DELETE /groups/{group_id}?force=true`. With `rest-server`,
//! `register_resource_group_api_rest_routes` registers that one route for
//! other hosts.
//!
//! # Platform plane: `/resource-group/v1/platform`
//!
//! [`PlatformResourceGroupReadApiRest`] serves the unscoped reads. Its five
//! routes are generated behind `rest-server`, and the gear mounts them with
//! `expose = [rest]`. The generated client attaches the process's internal
//! credential (`X-ToolKit-Internal-Token`), the server validates it into a
//! `PlatformSecurityContext`, and a tenant bearer is refused. The routes are
//! internal (not exposed at the edge).
//!
//! # Queries
//!
//! A list method takes `&ODataQuery`. The generated client serializes it with
//! its `Serialize` impl from `toolkit-odata` (`$filter`, `$orderby`, `$select`,
//! `limit`, `cursor`), and the server's `OData` extractor parses it back, so an
//! AST built in code reaches the server unchanged; a filter with no `$filter`
//! spelling fails the call before it is sent.

pub use crate::api::{
    PlatformResourceGroupReadApiRest, ResourceGroupApiRest,
    platform_resource_group_read_api_rest_http_binding, resource_group_api_rest_http_binding,
};
#[cfg(feature = "rest-client")]
pub use crate::api::{
    PlatformResourceGroupReadApiRestClient, PlatformResourceGroupReadApiRestResolvingClient,
    ResourceGroupApiRestClient, ResourceGroupApiRestResolvingClient,
};
#[cfg(feature = "rest-server")]
pub use crate::api::{
    register_platform_resource_group_read_api_rest_routes,
    register_platform_resource_group_read_api_rest_routes_with,
};

#[cfg(feature = "rest-server")]
mod cascade;
#[cfg(feature = "rest-server")]
pub use cascade::{
    register_resource_group_api_rest_routes, register_resource_group_api_rest_routes_with,
};

// The file is where DE0201 requires DTOs to be.
#[cfg(feature = "rest-server")]
#[doc(hidden)]
#[path = "api/rest/dto.rs"]
pub mod wire;
