//! Value types of the deletion of a user group.

use std::time::Duration;

use account_management_sdk::{UserGroupDeletion, UserGroupDeletionOutcome, reason};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use toolkit_macros::domain_model;
use uuid::Uuid;

use crate::domain::user_group::audit::AuditActor;
use crate::domain::user_group::grants::StoredGrantMode;
use crate::domain::user_group::replay::RequestIdentity;

/// A deletion that has not moved for this long has no request any more that
/// works on it. If it has one all the same, nothing goes wrong: the second one
/// to finish finds the outcome of the first.
pub const IDLE_AFTER: Duration = Duration::from_secs(30);

/// How long a request works on a deletion, counted from its beginning. It is
/// below the limit of the gateway, so that the client always gets the address
/// of a deletion that has started.
pub const REQUEST_LIMIT: Duration = Duration::from_secs(65);

/// Why a blocked group is still there.
const HAS_ASSIGNMENTS: &str = reason::aborted::USER_GROUP_HAS_ASSIGNMENTS;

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
            Self::Blocked => Some(HAS_ASSIGNMENTS),
            Self::Deleted => None,
        }
    }
}

/// What a request to delete a group is told. That the group is blocked is an error
/// and no result.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeletionResult {
    /// The group and its links are gone.
    Deleted { operation_id: Uuid },
    /// It is not known yet whether the group can go. The sweep goes on.
    Unfinished { operation_id: Uuid },
}

impl DeletionResult {
    /// The deletion that the result is about.
    #[must_use]
    pub const fn operation_id(self) -> Uuid {
        match self {
            Self::Deleted { operation_id } | Self::Unfinished { operation_id } => operation_id,
        }
    }

    /// The answer of the SDK to a request about this group.
    #[must_use]
    pub const fn of_group(self, group_id: Uuid) -> UserGroupDeletion {
        let outcome = match self {
            Self::Deleted { .. } => UserGroupDeletionOutcome::Deleted,
            Self::Unfinished { .. } => UserGroupDeletionOutcome::Pending,
        };
        UserGroupDeletion::new(self.operation_id(), group_id, outcome)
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
    /// See [`crate::domain::util::correlation`].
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
            Some(DeletionOutcome::Blocked) => UserGroupDeletionOutcome::Blocked {
                reason: HAS_ASSIGNMENTS.to_owned(),
            },
            Some(DeletionOutcome::Deleted) => UserGroupDeletionOutcome::Deleted,
        };
        Self::new(deletion.operation_id, deletion.group_id, outcome)
    }
}

/// What the store has found for a request.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Begun {
    /// The request has started it.
    Started(GroupDeletion),
    /// Another request has started it before, and it is not over.
    Running(GroupDeletion),
    /// The request was carried out before. This is what it was told then.
    Repeated(DeletionResult),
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
