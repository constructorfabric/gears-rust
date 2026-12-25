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
use toolkit_security::AccessScope;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::user_group::grants::GrantMode;
use crate::domain::user_group::membership::model::{AdditionOutcome, AdmissionSnapshot};
use crate::domain::user_group::replay::Written;
use crate::domain::user_group::repo::ChangeRecord;

/// The store of the links between users and groups. A link consists of ids.
#[async_trait]
#[allow(
    clippy::too_many_arguments,
    reason = "a link has three ids, and each of the others is a separate fact"
)]
pub trait UserGroupMembershipRepo: Send + Sync {
    /// Read what an addition is checked against. The connection is free again
    /// when this returns. A request that was carried out before gets its first
    /// answer.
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
        record: &ChangeRecord,
    ) -> Result<Written<AdmissionSnapshot>, DomainError>;

    /// Store the link if `snapshot` is still true. The caller must have got a
    /// yes from the identity provider and from the grant authority after it.
    ///
    /// A link that is already there is no change: it leaves no audit event and
    /// is not counted against the limit.
    ///
    /// # Errors
    ///
    /// * [`DomainError::UserGroupNotFound`] when the group is absent or outside
    ///   `scope`.
    /// * [`DomainError::UserGroupConflict`] when the group or the user is being
    ///   deleted.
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
    ) -> Result<AdditionOutcome, DomainError>;

    /// Delete the link and invalidate every addition to the group that is in
    /// progress. It does the second also when there is no link, because the
    /// link can be about to be stored. The group may be in any state.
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
}
