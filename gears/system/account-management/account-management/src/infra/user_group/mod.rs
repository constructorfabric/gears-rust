//! Infrastructure of tenant-owned user groups next to their repository
//! ([`crate::infra::storage::repo_impl::UserGroupRepoImpl`]).
//!
//! * [`guard`] asks the grant authority about the roles of a group.
//! * [`outbox`] delivers the audit events that the repository commits.

pub mod guard;
pub mod outbox;
