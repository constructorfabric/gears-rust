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
//! They share these errors:
//!
//! * [`DomainError::NotFound`] when the tenant does not exist.
//! * [`DomainError::Validation`] when the tenant is not active.
//! * [`DomainError::Aborted`] when database contention outlasts the retries.

use async_trait::async_trait;
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::AccessScope;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::user_group::model::{NewUserGroup, UserGroupModel, UserGroupPatch};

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
    ) -> Result<UserGroupModel, DomainError>;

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
    ) -> Result<UserGroupModel, DomainError>;
}
