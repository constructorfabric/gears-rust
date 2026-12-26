//! Tenant-owned user groups: AM's own store of groups.
//!
//! Contract: `docs/user-groups/features/feature-group-management.md`.
//!
//! * [`model`] holds the value types and the name rules.
//! * [`replay`] holds the identity of a keyed request and its stored answer.
//! * [`audit`] holds the event that records a change or a refusal.
//! * [`grants`] holds the mode of roles through groups and the question to the
//!   grant authority.
//! * [`listing`] holds what the lists of groups and of members have in common.
//! * [`repo`] is the storage port.
//! * [`service`] authorizes the caller, resolves the tenant and calls the
//!   port. REST and the SDK client both go through it.
//! * [`membership`] adds users to the groups and removes them.
//! * [`deletion`] deletes a group when nothing depends on it any more.
//! * [`reader`] tells authorization the groups of a user, without a check of
//!   the caller.
//! * [`orphans`] reports the links whose user is gone.
//!
//! [`crate::domain::user_groups`] (plural) is a different feature: the
//! cleanup of the groups that the Resource Group gear stores.

pub mod audit;
pub mod deletion;
pub mod grants;
pub(crate) mod listing;
pub mod membership;
pub mod model;
pub mod orphans;
pub mod reader;
pub mod replay;
pub mod repo;
pub mod service;

#[cfg(test)]
pub(crate) mod test_support;
