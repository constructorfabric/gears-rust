//! Read-only contracts about users and their groups.
//!
//! Account Management (AM) is the default provider. The contracts are a crate of
//! their own, so that a deployment can have another provider and a consumer
//! needs nothing else of AM.
//!
//! [`PlatformUserGroupReadApi`] tells authorization which groups a user is in and
//! whether a group can get a role. It is not for other consumers, see there.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![forbid(unsafe_code)]
#![deny(rust_2018_idioms)]

pub mod ids;
pub mod platform;

pub use ids::{TenantId, UserGroupId, UserId, UserRef};
pub use platform::PlatformUserGroupReadApi;
