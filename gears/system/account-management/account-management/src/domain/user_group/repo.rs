//! Storage port for user groups.
//!
//! `scope` is the caller's compiled access scope. A group outside the scope
//! and a group that does not exist give the same answer.
//!
//! A name is unique in its tenant without regard to case. A group that the
//! caller cannot see, or that is being deleted, holds its name too.
//!
//! Both writes run in one transaction that makes the writers of a tenant take
//! turns, so no concurrent change can invalidate the checks before the commit.
//!
//! The same transaction records the request as its [`ChangeRecord`] says:
//!
//! 1. Before any check of the change, a request with a key is looked up. A
//!    repeated request gets its first answer as [`Written::Replayed`], and the
//!    write does nothing else.
//! 2. After the change, the audit event and the answer are stored. A request
//!    that changes nothing leaves no event. A refused one leaves nothing.
//!
//! Both writes share these errors:
//!
//! * [`DomainError::NotFound`] when the tenant does not exist.
//! * [`DomainError::Validation`] when the tenant is not active.
//! * [`DomainError::UserGroupConflict`] when the caller has used the key for a
//!   request with another payload.
//! * [`DomainError::Aborted`] when database contention outlasts the retries.
//!   The caller can repeat the request.

use std::collections::BTreeSet;

use async_trait::async_trait;
use toolkit_macros::domain_model;
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::AccessScope;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::user_group::audit::GroupAuditEvent;
use crate::domain::user_group::model::{NewUserGroup, UserGroupModel, UserGroupPatch};
use crate::domain::user_group::replay::{RequestIdentity, StoredAnswer, Written};

/// What a write stores next to its change.
#[domain_model]
#[derive(Debug, Clone)]
pub struct ChangeRecord {
    /// The caller, the tenant and the group in it are those of the request.
    pub event: GroupAuditEvent,
    /// `None` when the request has no `Idempotency-Key`.
    pub replay: Option<RequestIdentity>,
}

/// The store of tenant-owned user groups.
#[async_trait]
pub trait UserGroupRepo: Send + Sync {
    /// Create an active group at version 1. There is no stored group for
    /// `scope` to filter yet, so the caller must have authorized the creation
    /// in `new.tenant_id`.
    ///
    /// # Errors
    ///
    /// * [`DomainError::UserGroupConflict`] when the name is taken.
    /// * The errors shared by both writes, see the module docs.
    async fn create(
        &self,
        scope: &AccessScope,
        new: &NewUserGroup,
        record: &ChangeRecord,
    ) -> Result<Written<UserGroupModel>, DomainError>;

    /// The answer that a request with a key got before, without a change to
    /// anything. `None` when it is a new request or its answer has expired.
    ///
    /// # Errors
    ///
    /// * [`DomainError::UserGroupConflict`] when the caller has used the key
    ///   for a request with another payload.
    /// * [`DomainError`] when the store cannot be read.
    async fn find_answer(
        &self,
        tenant_id: Uuid,
        request: &RequestIdentity,
    ) -> Result<Option<StoredAnswer>, DomainError>;

    /// Read one group. `None` when it is absent or outside `scope`.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be read.
    async fn find(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_id: Uuid,
    ) -> Result<Option<UserGroupModel>, DomainError>;

    /// Read the groups with these ids in any state, in one statement and in no
    /// particular order. A group that is absent or outside `scope` is left out.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be read. It is
    /// [`DomainError::ServiceUnavailable`] when the database does not answer.
    async fn find_many(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_ids: &BTreeSet<Uuid>,
    ) -> Result<Vec<UserGroupModel>, DomainError>;

    /// Read one page of the groups of a tenant that `scope` lets the caller
    /// see. The default order is by name and then by id. The caller sets
    /// `query.limit`.
    ///
    /// # Errors
    ///
    /// * [`DomainError::Validation`] when the filter, the order or the cursor
    ///   is not valid.
    /// * [`DomainError`] when the store cannot be read.
    async fn list(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<UserGroupModel>, DomainError>;

    /// Rename a group and add one to its version. A patch that changes nothing
    /// returns the stored group and leaves it as it is.
    ///
    /// # Errors
    ///
    /// * [`DomainError::UserGroupNotFound`] when the group is absent or
    ///   outside `scope`.
    /// * [`DomainError::UserGroupPreconditionFailed`] when the stored version
    ///   is not `expected_version`.
    /// * [`DomainError::UserGroupConflict`] when the group is being deleted or
    ///   the new name is taken.
    /// * The errors shared by both writes, see the module docs.
    async fn update(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_id: Uuid,
        expected_version: i64,
        patch: &UserGroupPatch,
        record: &ChangeRecord,
    ) -> Result<Written<UserGroupModel>, DomainError>;

    /// Delete stored answers and finished deletions of groups that have expired,
    /// at most `limit` of them. Returns their number.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be written.
    async fn delete_expired_operations(&self, limit: u64) -> Result<u64, DomainError>;
}
