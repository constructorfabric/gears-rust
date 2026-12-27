//! Public contract of tenant-owned user groups.
//!
//! A user group belongs to one tenant. Its name is unique in the tenant
//! without regard to letter case and to characters that leave nothing to see:
//! what Unicode calls `Default_Ignorable_Code_Point`, and U+2800. References to
//! a group always use its id.
//!
//! The operations are methods of [`crate::AccountManagementClient`]. The REST
//! API offers the same operations with the same checks.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::serde::rfc3339;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_odata_macros::ODataFilterable;
use uuid::Uuid;

/// Lifecycle state of a user group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum UserGroupState {
    Active,
    /// The group is being deleted. It is still readable and holds its name,
    /// but it accepts no change.
    Deleting,
}

/// A tenant-owned user group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UserGroup {
    pub id: Uuid,
    /// The tenant that owns the group.
    pub tenant_id: Uuid,
    pub name: String,
    pub state: UserGroupState,
    /// Starts at 1 and grows with every change. Pass it to
    /// [`crate::AccountManagementClient::update_user_group`] as the expected
    /// version. REST carries it in the `ETag` header.
    pub version: i64,
    #[serde(with = "rfc3339")]
    pub created_at: OffsetDateTime,
    #[serde(with = "rfc3339")]
    pub updated_at: OffsetDateTime,
}

impl UserGroup {
    /// An active group at version 1. Its times are the beginning of the Unix time,
    /// until the methods below set them.
    #[must_use]
    pub fn new(id: Uuid, tenant_id: Uuid, name: impl Into<String>) -> Self {
        Self {
            id,
            tenant_id,
            name: name.into(),
            state: UserGroupState::Active,
            version: 1,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    #[must_use]
    pub const fn with_state(mut self, state: UserGroupState) -> Self {
        self.state = state;
        self
    }

    #[must_use]
    pub const fn with_version(mut self, version: i64) -> Self {
        self.version = version;
        self
    }

    #[must_use]
    pub const fn with_created_at(mut self, created_at: OffsetDateTime) -> Self {
        self.created_at = created_at;
        self
    }

    #[must_use]
    pub const fn with_updated_at(mut self, updated_at: OffsetDateTime) -> Self {
        self.updated_at = updated_at;
        self
    }
}

/// Input for creating a user group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CreateUserGroupRequest {
    /// Composed (Unicode NFC) and trimmed by AM, and stored in that form. Must
    /// then have 1 to 255 characters. At least one of them must be visible, and
    /// none may be a control character, a control of the text direction or one of
    /// the invisible characters U+00AD, U+200B, U+2060 and U+FEFF. More than 4 KiB
    /// are refused whatever would be left of them.
    pub name: String,
}

impl CreateUserGroupRequest {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}

/// A change to a user group. `None` keeps the current value. AM refuses a
/// request that sets no field.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UpdateUserGroupRequest {
    /// The new name, with the rules of [`CreateUserGroupRequest::name`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl UpdateUserGroupRequest {
    /// A request that sets no field.
    #[must_use]
    pub const fn new() -> Self {
        Self { name: None }
    }

    #[must_use]
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Whether the request sets no field.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.name.is_none()
    }
}

/// Options of a request that changes user groups.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct UserGroupWriteOptions {
    /// Makes the request safe to repeat: 1 to 255 visible ASCII characters
    /// that the caller chooses for this one request.
    ///
    /// A repeated request with the same key gets the first answer again and
    /// changes nothing, for 24 hours. The key belongs to the caller, the
    /// tenant, the operation, the group and, for a member, the user. AM refuses
    /// the key when the rest of the request differs
    /// ([`IDEMPOTENCY_KEY_REUSED`](crate::reason::aborted::IDEMPOTENCY_KEY_REUSED)).
    /// Only successful answers are kept. REST carries the key in the
    /// `Idempotency-Key` header.
    ///
    /// A repeated request is checked like a new one: `PermissionDenied` when the
    /// policy refuses the action, `InvalidArgument` when the tenant is not
    /// active, `NotFound` when the scope of the caller does not cover the group
    /// any more. Nothing is changed in any of these cases.
    pub idempotency_key: Option<String>,
}

impl UserGroupWriteOptions {
    #[must_use]
    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }
}

/// How far the deletion of a user group has come.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
#[non_exhaustive]
pub enum UserGroupDeletionOutcome {
    /// AM does not know yet whether something still depends on the group. Its
    /// members keep their access. AM goes on by itself until it knows.
    Pending,
    /// Something depends on the group, so it was not deleted. It is active
    /// again and has a new version.
    Blocked {
        /// [`USER_GROUP_HAS_ASSIGNMENTS`](crate::reason::aborted::USER_GROUP_HAS_ASSIGNMENTS).
        /// It names no role.
        reason: String,
    },
    /// The group and its memberships are gone. The users remain.
    Deleted,
}

/// The deletion of a user group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UserGroupDeletion {
    /// Pass it to
    /// [`crate::AccountManagementClient::get_user_group_deletion`].
    pub operation_id: Uuid,
    pub group_id: Uuid,
    /// In JSON its fields stand beside the ids.
    #[serde(flatten)]
    pub outcome: UserGroupDeletionOutcome,
}

impl UserGroupDeletion {
    /// Build a deletion from its fields.
    #[must_use]
    pub const fn new(
        operation_id: Uuid,
        group_id: Uuid,
        outcome: UserGroupDeletionOutcome,
    ) -> Self {
        Self {
            operation_id,
            group_id,
            outcome,
        }
    }
}

/// The fields that `$filter` and `$orderby` accept on a list of user groups.
/// Exists only for `#[derive(ODataFilterable)]`.
#[derive(ODataFilterable)]
pub struct UserGroupQuery {
    #[odata(filter(kind = "Uuid"))]
    pub id: Uuid,
    #[odata(filter(kind = "String"))]
    pub name: String,
}

pub use UserGroupQueryFilterField as UserGroupFilterField;

#[resource_error(gts_id!("cf.core.am.user_group.v1~"))]
struct UserGroupResource;

/// The answer of a client that does not implement the user-group methods.
pub(crate) fn not_implemented() -> CanonicalError {
    UserGroupResource::unimplemented("this client does not implement user groups").create()
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "user_group_tests.rs"]
mod user_group_tests;
