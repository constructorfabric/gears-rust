//! Infrastructure of tenant-owned user groups next to their repository
//! ([`crate::infra::storage::repo_impl::UserGroupRepoImpl`]).
//!
//! [`outbox`] delivers the audit events that the repository commits.

pub mod outbox;
