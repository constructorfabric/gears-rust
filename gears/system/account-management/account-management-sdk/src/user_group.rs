//! Public contract of tenant-owned user groups.
//!
//! A user group belongs to one tenant. Its name is unique in the tenant
//! without regard to letter case. References to a group always use its id.
//!
//! The four operations are methods of [`crate::AccountManagementClient`].
//! The REST API offers the same operations with the same checks.

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use time::serde::rfc3339;
use toolkit_canonical_errors::{CanonicalError, resource_error};
use toolkit_odata_macros::ODataFilterable;
use uuid::Uuid;

/// Lifecycle state of a user group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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
    /// Build a user group from its fields.
    #[must_use]
    pub const fn new(
        id: Uuid,
        tenant_id: Uuid,
        name: String,
        state: UserGroupState,
        version: i64,
        created_at: OffsetDateTime,
        updated_at: OffsetDateTime,
    ) -> Self {
        Self {
            id,
            tenant_id,
            name,
            state,
            version,
            created_at,
            updated_at,
        }
    }
}

/// Input for creating a user group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CreateUserGroupRequest {
    /// Composed (Unicode NFC) and trimmed by AM, and stored in that form. Must
    /// then have 1 to 255 characters and no control character.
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

/// The fields that `$filter` and `$orderby` accept on a list of user groups.
/// Exists only for `#[derive(ODataFilterable)]`.
#[derive(ODataFilterable)]
#[allow(dead_code)]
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
