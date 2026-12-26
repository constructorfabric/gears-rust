//! Identity Resolver SDK.
//!
//! The public contracts of the `identity-resolver` gear:
//!
//! - [`IdentityResolverApi`]: complete facts, not filtered. The direct groups of a user
//!   and the state of a group, for services of the platform;
//! - [`IdentityDirectoryApi`]: what one viewer may see. Users and groups with their
//!   names, for whoever shows records to a person;
//! - [`IdentityResolverPluginBackend`] and [`IdentityDirectoryPluginBackend`]: the
//!   provider behind each contract. For plugins;
//! - [`ids`], [`models`] and [`directory`]: typed ids, requests and responses;
//! - [`IdentityResolverPluginSpecV1`] and [`IdentityDirectoryPluginSpecV1`]: the GTS
//!   types of the plugins;
//! - a client for a fixed endpoint and one for the service directory, for each
//!   contract (feature `rest-client`);
//! - `testing` (feature `test-util`): a mock and a conformance suite for each
//!   contract.
//!
//! ```ignore
//! use identity_resolver_sdk::{
//!     GetDirectGroupIdsRequest, IdentityResolverApi, TenantId, UserId, UserRef,
//! };
//! use toolkit_security::PlatformSecurityContext;
//!
//! let identities = hub.get::<dyn IdentityResolverApi>()?;
//! // The home tenant and the id of a user.
//! let user = UserRef::new(TenantId(tenant_id), UserId(user_id));
//! let groups = identities
//!     .get_direct_group_ids(
//!         PlatformSecurityContext::outbound_marker(),
//!         GetDirectGroupIdsRequest::new(user),
//!     )
//!     .await? // an error: the groups are not known
//!     .group_ids;
//! ```

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

// `identity-resolver` publishes the GTS declarations of this crate, see `gts`.
toolkit_gts::declare_gts_inventory!();

pub mod contract;
pub mod directory;
pub mod gts;
pub mod ids;
mod json;
pub mod models;
mod rest;
#[cfg(feature = "rest-client")]
mod rest_client;
#[cfg(feature = "rest-server")]
mod rest_server;

#[cfg(any(test, feature = "test-util"))]
#[cfg_attr(coverage_nightly, coverage(off))]
pub mod testing;

pub use contract::{
    IdentityResolverApi, IdentityResolverPluginBackend, identity_resolver_api_ir,
    identity_resolver_plugin_backend_ir,
};
pub use directory::{
    GetGroupsRequest, GetGroupsResponse, GetUsersRequest, GetUsersResponse, GroupInfo,
    IdentityDirectoryApi, IdentityDirectoryApiExt, IdentityDirectoryPluginBackend, InvalidRecord,
    IsUserInTenantRequest, IsUserInTenantResponse, MAX_DIRECTORY_REQUEST_BODY_BYTES,
    MAX_LOOKUP_IDS, UserInfo, identity_directory_api_ir, identity_directory_plugin_backend_ir,
    require_viewer,
};
pub use gts::{IdentityDirectoryPluginSpecV1, IdentityResolverPluginSpecV1};
pub use ids::{TenantId, UserGroupId, UserId, UserRef};
pub use models::{
    GetDirectGroupIdsRequest, GetDirectGroupIdsResponse, GetGroupStateRequest,
    GetGroupStateResponse, InvalidGroupSet, InvalidGroupState, MAX_DIRECT_GROUPS,
    MAX_REQUEST_BODY_BYTES, UserGroupState,
};
pub use rest::{
    IdentityDirectoryApiRest, IdentityResolverApiRest, identity_directory_api_rest_http_binding,
    identity_resolver_api_rest_http_binding,
};
#[cfg(feature = "rest-client")]
pub use rest_client::{
    IdentityDirectoryApiRestClient, IdentityDirectoryApiRestResolvingClient,
    IdentityResolverApiRestClient, IdentityResolverApiRestResolvingClient,
};
#[cfg(feature = "rest-server")]
pub use rest_server::{
    register_identity_directory_api_rest_routes, register_identity_directory_api_rest_routes_with,
    register_identity_resolver_api_rest_routes, register_identity_resolver_api_rest_routes_with,
};
