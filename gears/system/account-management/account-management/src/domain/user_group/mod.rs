//! Tenant-owned user groups: AM's own store of groups.
//!
//! Contract: `docs/user-groups/features/feature-group-management.md`.
//!
//! * [`model`] holds the value types and the name rules.
//! * [`repo`] is the storage port.
//!
//! [`crate::domain::user_groups`] (plural) is a different feature: the
//! cleanup of the groups that the Resource Group gear stores.

pub mod model;
pub mod repo;
