//! Storage port for the deletions of user groups.
//!
//! A deletion is a row of its own. A request with an `Idempotency-Key` also
//! has a stored answer, as every other write to user groups, and the answer
//! names the deletion:
//!
//! * [`GroupDeletionRepo::begin`] stores that the deletion is unfinished. It is
//!   true from the moment of its commit, whatever becomes of the request.
//! * [`GroupDeletionRepo::end`] puts it right for the request that ends the
//!   deletion itself: "deleted" replaces it, and a refusal removes it, because
//!   errors are not stored. The answer to any other request stays as it was given.
//!
//! Both run under the write row of the tenant, like every other change of a
//! user group. [`GroupDeletionRepo::postpone`] changes none.

use std::time::Duration;

use async_trait::async_trait;
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::model::{
    Attempt, Begun, DeletionOutcome, DeletionRequest, GroupDeletion, GroupDeletionBacklog,
};
use crate::domain::error::DomainError;
use crate::domain::user_group::grants::GrantMode;
use crate::domain::user_group::replay::RequestIdentity;

/// The store of the deletions of user groups.
#[async_trait]
pub trait GroupDeletionRepo: Send + Sync {
    /// Mark the group as `deleting` and store its deletion, or find the one
    /// that is running. A repeated request gets its first answer before the other
    /// checks, if `scope` still covers the group.
    ///
    /// # Errors
    ///
    /// * [`DomainError::UserGroupNotFound`] when the group is absent or outside
    ///   `scope`.
    /// * [`DomainError::UserGroupPreconditionFailed`] when the stored version
    ///   is not the expected one. A group that is being deleted has another
    ///   version than before.
    /// * [`DomainError::NotFound`] when the tenant does not exist, and
    ///   [`DomainError::TenantNotActive`] when it is not active.
    /// * [`DomainError::UserGroupConflict`] when the caller has used the key
    ///   for another request.
    /// * [`DomainError::Aborted`] when database contention outlasts the
    ///   retries.
    /// * [`DomainError::ServiceUnavailable`] when too many other writers are
    ///   waiting, in the tenant or in the process.
    async fn begin(
        &self,
        scope: &AccessScope,
        request: &DeletionRequest,
    ) -> Result<Begun, DomainError>;

    /// End the deletion with `outcome`: make the group active again, or delete it
    /// with its links. The audit event names who asked for the deletion.
    ///
    /// `mode` is the grant mode of the process that found out whether the group
    /// is blocked. While another one is stored, that counts for nothing, and
    /// nothing is changed. A deletion that is over keeps its outcome, and
    /// neither the group nor a later deletion of it is touched.
    ///
    /// `replay` is the request that waits for the outcome, if it has a key. Its
    /// stored answer becomes the one that it gets now.
    ///
    /// It works in a tenant of any status: a tenant that was suspended on the
    /// way must not keep a group half deleted.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when nothing was changed, or when the answer of the
    /// database got lost. The deletion can be tried again in both cases.
    /// [`DomainError::Internal`] says that the stored data contradict each other,
    /// so that every later attempt fails too. A database that does not answer is
    /// never that.
    async fn end(
        &self,
        deletion: &GroupDeletion,
        outcome: DeletionOutcome,
        mode: GrantMode,
        replay: Option<&RequestIdentity>,
    ) -> Result<Attempt, DomainError>;

    /// A deletion of a group that `scope` covers, whether or not the group is
    /// still there. `None` when there is none, also for the id of a stored
    /// answer, and from 24 hours after the end of the deletion.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be read.
    async fn find(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        operation_id: Uuid,
    ) -> Result<Option<GroupDeletion>, DomainError>;

    /// The deletions of all tenants that are not over and have not moved for
    /// `idle_for`, at most `limit` of them. The one that has waited longest
    /// comes first.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be read.
    async fn unfinished(
        &self,
        idle_for: Duration,
        limit: u64,
    ) -> Result<Vec<GroupDeletion>, DomainError>;

    /// Put the deletion behind all others that are not over. It does not wait for
    /// the write row of the tenant, and changes nothing when somebody is ending the
    /// deletion at the moment.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be written.
    async fn postpone(&self, deletion: &GroupDeletion) -> Result<(), DomainError>;

    /// Count the deletions that are not over.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be read.
    async fn backlog(&self) -> Result<GroupDeletionBacklog, DomainError>;
}
