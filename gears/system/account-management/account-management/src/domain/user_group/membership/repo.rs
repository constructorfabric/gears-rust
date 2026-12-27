//! Storage port for the members of user groups.
//!
//! `scope` is the caller's compiled access scope for the members of groups. It
//! restricts the tenant, the group or both. A group outside the scope and a
//! group that does not exist give the same answer.
//!
//! `mode` is the grant mode of this process, see
//! [`GrantAuthority::mode`](crate::domain::user_group::grants::GrantAuthority::mode).
//! Another process can have stored another one in the meantime, so the snapshot
//! and the commit of an addition both compare it with the stored mode.
//!
//! The two writes take turns with every other write to the groups of the
//! tenant, and with the start of a user deletion. What they check therefore
//! still holds when they commit. Both look the request up first and store its
//! answer, and they share the errors of the writes in
//! [`crate::domain::user_group::repo`].

use async_trait::async_trait;
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::AccessScope;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::user_group::grants::GrantMode;
use crate::domain::user_group::membership::model::{AdmissionSnapshot, LinkFilter, MembershipLink};
use crate::domain::user_group::replay::{RequestIdentity, Written};
use crate::domain::user_group::repo::ChangeRecord;

/// The store of the links between users and groups. A link consists of ids.
#[async_trait]
#[allow(
    clippy::too_many_arguments,
    reason = "a link has three ids, and each of the others is a separate fact"
)]
pub trait UserGroupMembershipRepo: Send + Sync {
    /// Read what an addition is checked against. The connection is free again
    /// when this returns. `None` when `replay`, the request if it has a key, was
    /// carried out before: then there is nothing to check.
    ///
    /// # Errors
    ///
    /// * [`DomainError::UserGroupNotFound`] when the group is absent or outside
    ///   `scope`.
    /// * [`DomainError::UserGroupConflict`] when the group or the user is being
    ///   deleted, or the caller has used the key for another request.
    /// * [`DomainError::ServiceUnavailable`] when `mode` is not the stored one.
    /// * [`DomainError::Aborted`] when the first request with the key is not
    ///   finished.
    /// * [`DomainError`] when the store cannot be read.
    async fn snapshot(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
        mode: GrantMode,
        replay: Option<&RequestIdentity>,
    ) -> Result<Option<AdmissionSnapshot>, DomainError>;

    /// Store the link if `snapshot` is still true. The caller must have got a
    /// yes from the identity provider and from the grant authority after it.
    ///
    /// A link that is already there is no change: it leaves no audit event and
    /// is not counted against the limit.
    ///
    /// An error is not stored as the answer of the request.
    ///
    /// # Errors
    ///
    /// * [`DomainError::UserGroupNotFound`] when the group is absent or outside
    ///   `scope`.
    /// * [`DomainError::UserGroupConflict`] when the group or the user is being
    ///   deleted. With `GROUP_CHANGED` when this user was removed from the group
    ///   since the snapshot, a deletion of the group has begun since and was not
    ///   carried out, or the deadline has passed.
    /// * [`DomainError::ServiceUnavailable`] when `mode` is not the stored one.
    /// * [`DomainError::UserGroupMembershipQuotaExceeded`] when the user is in
    ///   too many groups of the tenant, visible to the caller or not.
    /// * The errors shared by all writes, see the module docs.
    async fn commit_addition(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
        mode: GrantMode,
        snapshot: &AdmissionSnapshot,
        record: &ChangeRecord,
    ) -> Result<Written<()>, DomainError>;

    /// Delete the link and invalidate the additions of this user to this group
    /// that are in progress. It does the second also when there is no link,
    /// because the link can be about to be stored. Additions of other users go
    /// on. The group may be in any state.
    ///
    /// # Errors
    ///
    /// * [`DomainError::UserGroupNotFound`] when the group is absent or outside
    ///   `scope`.
    /// * The errors shared by all writes, see the module docs.
    async fn remove(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
        record: &ChangeRecord,
    ) -> Result<Written<()>, DomainError>;

    /// Forget the removals that are older than
    /// [`REMOVAL_LIFETIME`](crate::domain::user_group::membership::model::REMOVAL_LIFETIME),
    /// at most `limit` of them and the oldest first. Returns their number.
    ///
    /// # Errors
    ///
    /// [`DomainError`] when the store cannot be written.
    async fn delete_old_removals(&self, limit: u64) -> Result<u64, DomainError>;

    /// Read one page of the links that `filter` selects, ordered by user and
    /// then by group.
    ///
    /// A link outside `scope` is left out, and nothing in the result tells that
    /// there is one. That a group exists is for the caller to check.
    ///
    /// The caller sets the limit of `query` and checks its cursor. `query` has
    /// no filter and no order of its own.
    ///
    /// # Errors
    ///
    /// * [`DomainError::Validation`] when the cursor cannot be read.
    /// * [`DomainError`] when the store cannot be read.
    async fn list(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        filter: &LinkFilter,
        query: &ODataQuery,
    ) -> Result<Page<MembershipLink>, DomainError>;
}
