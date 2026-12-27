//! IdpUser-operations domain gear.
//!
//! Implements FEATURE `idp-user-operations-contract` (see
//! `gears/system/account-management/docs/features/feature-idp-user-operations-contract.md`).
//!
//! AM owns the contract surface and the AM-side service that validates
//! tenant scope and forwards every call to the resolved
//! [`account_management_sdk::IdpPluginClient`] plugin via
//! `ClientHub`. There is no AM-side user table, projection cache, or
//! membership cache: every read and write is a live pass-through to
//! the `IdP` per
//! `cpt-cf-account-management-constraint-no-user-storage` and
//! `cpt-cf-account-management-dod-idp-user-operations-contract-no-local-user-storage`.
//!
//! Layering:
//!
//! * [`service`] -- [`service::UserService`] resolves the target tenant
//!   via [`crate::domain::tenant::TenantRepo`], validates `Active`
//!   status, and forwards `create_user` / `delete_user` /
//!   `list_users` to the configured plugin. Maps SDK
//!   `IdpUserOperationFailure` variants onto [`crate::domain::error::DomainError`]
//!   through the boundary helper in [`crate::domain::idp`].
//! * [`point_read`] -- the verified read of one user. The user groups use it
//!   too, before they add a member.
//! * [`viewer`] -- the check whether a viewer may see the users of a tenant, for
//!   the answers of other services, and the kinds of a failure.
//! * [`pending_deprovision`] -- the record of a user deletion, and
//!   [`retirement`], which goes on with the deletions that have stopped.
//!
//! The REST surface for `/tenants/{id}/users` and
//! `/tenants/{id}/users/{user_id}` is intentionally not wired in this
//! crate yet -- it lands in a follow-up PR once the `InTenantSubtree`
//! predicate (`gears-rust#1813`) makes the storage-level subtree
//! clamp safe for cross-barrier authorization. The domain types here
//! are REST-ready so that drop-in is a thin handler wiring step.

mod audit;
pub mod pending_deprovision;
pub mod point_read;
pub mod retirement;
pub mod service;
pub(crate) mod viewer;

#[cfg(test)]
pub(crate) mod test_support;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "retirement_tests.rs"]
mod retirement_tests;
