//! Identity Resolver SDK.
//!
//! The public contract of the `identity-resolver` gear:
//!
//! - [`IdentityResolverApi`]: what one viewer may see of users. The records with their
//!   names, and whether a user belongs to a tenant, for whoever shows records to a
//!   person;
//! - [`IdentityResolverApiExt`]: the lookup of one user, on top of it;
//! - [`IdentityResolverPluginBackend`]: the provider behind the contract. For plugins;
//! - [`ids`] and [`models`]: typed ids, requests and responses;
//! - [`IdentityResolverPluginSpecV1`]: the GTS type of the plugins;
//! - a client for a fixed endpoint and one for the service directory (feature
//!   `rest-client`);
//! - `testing` (feature `test-util`): a mock and a conformance suite.
//!
//! ```ignore
//! use identity_resolver_sdk::{
//!     IdentityResolverApi, IdentityResolverApiExt as _, TenantId, UserId, UserRef,
//! };
//!
//! let identities = hub.get::<dyn IdentityResolverApi>()?;
//! // The home tenant and the id of a user. `ctx` is whoever looks at the record.
//! let user = UserRef::new(TenantId(tenant_id), UserId(user_id));
//! let name = identities
//!     .get_user(ctx, user)
//!     .await? // `NotFound`: missing or hidden. Any other error: not known now
//!     .display_name;
//! ```

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]

// `identity-resolver` publishes the GTS declarations of this crate, see `gts`.
toolkit_gts::declare_gts_inventory!();

pub mod contract;
pub mod ext;
pub mod gts;
pub mod ids;
mod json;
pub mod models;
mod rest;
#[cfg(feature = "rest-client")]
mod rest_client;
#[cfg(feature = "rest-server")]
mod rest_server;
mod viewer;

#[cfg(any(test, feature = "test-util"))]
#[cfg_attr(coverage_nightly, coverage(off))]
pub mod testing;

pub use contract::{
    IdentityResolverApi, IdentityResolverPluginBackend, identity_resolver_api_ir,
    identity_resolver_plugin_backend_ir,
};
pub use ext::IdentityResolverApiExt;
pub use gts::IdentityResolverPluginSpecV1;
pub use ids::{TenantId, UserId, UserRef};
pub use models::{
    GetUsersRequest, GetUsersResponse, InvalidRecord, IsUserInTenantRequest,
    IsUserInTenantResponse, MAX_LOOKUP_IDS, MAX_REQUEST_BODY_BYTES, UserInfo,
};
pub use rest::{IdentityResolverApiRest, identity_resolver_api_rest_http_binding};
#[cfg(feature = "rest-client")]
pub use rest_client::{IdentityResolverApiRestClient, IdentityResolverApiRestResolvingClient};
#[cfg(feature = "rest-server")]
pub use rest_server::{
    register_identity_resolver_api_rest_routes, register_identity_resolver_api_rest_routes_with,
};
pub use viewer::require_viewer;
