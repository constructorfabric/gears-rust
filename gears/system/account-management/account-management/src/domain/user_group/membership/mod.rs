//! Members of the user groups of a tenant: adding a user to a group, removing
//! one, and looking up who is in which group.
//!
//! Contract: `docs/user-groups/features/feature-direct-membership.md`.
//!
//! A role that is assigned to a group reaches its members, so whoever adds a
//! member hands out rights. The identity provider must confirm the user and
//! the grant authority must allow the addition. Both are remote or foreign
//! code, and no database connection may be held while they are asked. So an
//! addition has three steps:
//!
//! 1. A snapshot of the group in a short read transaction.
//! 2. The two questions, without a transaction.
//! 3. A commit that checks under the write lock of the tenant that the
//!    snapshot is still true.
//!
//! A removal takes rights away. It asks nobody and always works.
//!
//! A lookup reads the links that the caller may see. AM stores ids only, so the
//! names in the answer are read for it, and only for a caller who may read
//! them.
//!
//! * [`model`] holds the value types.
//! * [`query`] reads the `$filter` of a lookup.
//! * [`labels`] reads the names.
//! * [`admission`] decides whether a user can join a group.
//! * [`repo`] is the storage port.
//! * [`service`] authorizes the caller and runs the steps.

pub mod admission;
mod labels;
pub mod model;
pub mod query;
pub mod repo;
pub mod service;

#[cfg(test)]
pub(crate) mod test_support;
