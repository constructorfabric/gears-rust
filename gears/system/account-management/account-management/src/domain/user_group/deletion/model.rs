//! Value types of the deletion of a user group.

use std::time::Duration;

use account_management_sdk::{UserGroupDeletion, UserGroupDeletionOutcome, reason};
use time::OffsetDateTime;
use toolkit_macros::domain_model;
use uuid::Uuid;

use crate::domain::user_group::audit::AuditActor;
use crate::domain::user_group::grants::StoredGrantMode;
use crate::domain::user_group::replay::RequestIdentity;

/// The `Retry-After` of an answer about a deletion that is not over, in
/// seconds.
pub const RETRY_AFTER_SECS: u32 = 30;

/// A deletion that has not moved for this long has no request any more that
/// works on it. If it has one all the same, nothing goes wrong: the second one
/// to finish finds the outcome of the first.
pub const IDLE_AFTER: Duration = Duration::from_secs(30);

/// How long a request works on a deletion, counted from its beginning. It is
/// below the limit of the gateway, so that the client always gets the address
/// of a deletion that has started.
pub const REQUEST_LIMIT: Duration = Duration::from_secs(65);

/// How a deletion ended.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeletionOutcome {
    /// The group has a role or a reservation for one, and is active again.
    Blocked,
    /// The group and its links are gone.
    Deleted,
}

impl DeletionOutcome {
    /// The `SMALLINT` encoding of the `user_group_operations.outcome` column.
    #[must_use]
    pub const fn as_smallint(self) -> i16 {
        match self {
            Self::Blocked => 0,
            Self::Deleted => 1,
        }
    }

    /// Decode `user_group_operations.outcome`. `None` for a value outside
    /// `{0, 1}`.
    #[must_use]
    pub const fn from_smallint(value: i16) -> Option<Self> {
        match value {
            0 => Some(Self::Blocked),
            1 => Some(Self::Deleted),
            _ => None,
        }
    }

    /// Why the group is still there, as everybody may know it. It names no
    /// role.
    #[must_use]
    pub const fn public_reason(self) -> Option<&'static str> {
        match self {
            Self::Blocked => Some(reason::aborted::USER_GROUP_HAS_ASSIGNMENTS),
            Self::Deleted => None,
        }
    }
}

/// A request to delete a group.
#[domain_model]
#[derive(Debug, Clone)]
pub struct DeletionRequest {
    pub tenant_id: Uuid,
    pub group_id: Uuid,
    /// The version from `If-Match`.
    pub expected_version: i64,
    pub actor: AuditActor,
    /// The `x-request-id` of the request.
    pub correlation_id: Option<String>,
    /// `None` when the request has no `Idempotency-Key`.
    pub replay: Option<RequestIdentity>,
}

/// A stored deletion.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupDeletion {
    pub operation_id: Uuid,
    pub tenant_id: Uuid,
    pub group_id: Uuid,
    /// Who asked for it, and in which request. The audit names them also when
    /// the sweep ends the deletion.
    pub actor: AuditActor,
    pub correlation_id: Option<String>,
    /// `None` while the deletion is not over.
    pub outcome: Option<DeletionOutcome>,
}

impl From<&GroupDeletion> for UserGroupDeletion {
    fn from(deletion: &GroupDeletion) -> Self {
        let outcome = match deletion.outcome {
            None => UserGroupDeletionOutcome::Pending,
            Some(DeletionOutcome::Blocked) => UserGroupDeletionOutcome::Blocked,
            Some(DeletionOutcome::Deleted) => UserGroupDeletionOutcome::Deleted,
        };
        let reason = deletion.outcome.and_then(DeletionOutcome::public_reason);
        Self::new(
            deletion.operation_id,
            deletion.group_id,
            outcome,
            reason.map(ToOwned::to_owned),
        )
    }
}

/// The deletion that a request is about from now on.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Begun {
    /// The request has started it.
    Started(GroupDeletion),
    /// Another request has started it before, and it is not over.
    Running(GroupDeletion),
}

/// What came of an attempt to end a deletion.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attempt {
    Ended {
        outcome: DeletionOutcome,
        /// `false` when somebody else had ended it before.
        by_this_attempt: bool,
    },
    /// This mode is stored, and it is not the one of this process. So this
    /// process cannot tell whether the group has a role, and has changed
    /// nothing.
    OtherMode(Option<StoredGrantMode>),
}

/// The deletions that are not over.
#[domain_model]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GroupDeletionBacklog {
    pub unfinished: u64,
    /// When the oldest of them began.
    pub oldest: Option<OffsetDateTime>,
}
