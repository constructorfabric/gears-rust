//! Typed ids. A tenant, a user and a group are all named by a UUID, and none of
//! them can stand in for another.

use std::fmt;

use serde::{Deserialize, Serialize};
pub use tenant_resolver_sdk::TenantId;
use uuid::Uuid;

use crate::json::object_only;

/// The id of a user in their home tenant. It says nothing without the tenant,
/// see [`UserRef`].
///
/// The [`Debug`](fmt::Debug) form leaves out the id, so that the id of a person
/// does not get into a log by accident. Whoever needs it takes the field.
#[derive(
    Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, utoipa::ToSchema,
)]
#[serde(transparent)]
#[schema(as = IdentityResolverUserId)]
pub struct UserId(pub Uuid);

impl fmt::Debug for UserId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserId").finish_non_exhaustive()
    }
}

/// The id of a user group. No other group of the deployment has it, in no tenant: an
/// answer names a group by its id alone.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    utoipa::ToSchema,
)]
#[serde(transparent)]
#[schema(as = IdentityResolverUserGroupId)]
pub struct UserGroupId(pub Uuid);

/// A user, named by their home tenant and their id. The same id in another
/// tenant is another user.
///
/// It is a key to look something up. Nothing checks that the id is one of a user: for
/// the id of anything else an answer is empty and says nothing. The tenant is the home
/// tenant of the user, also when the user works in another tenant.
///
/// Its [`Debug`](fmt::Debug) form shows the tenant and not the user. In JSON it
/// has no other fields: it is a part of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
#[schema(as = IdentityResolverUserRef)]
pub struct UserRef {
    /// The home tenant of the user.
    #[schema(value_type = Uuid)]
    pub tenant_id: TenantId,
    /// The user in that tenant.
    pub user_id: UserId,
}

object_only!(
    "UserRef",
    UserRef {
        tenant_id: TenantId,
        user_id: UserId
    },
    deny_unknown_fields
);

impl UserRef {
    /// The user `user_id` of the tenant `tenant_id`.
    #[must_use]
    pub const fn new(tenant_id: TenantId, user_id: UserId) -> Self {
        Self { tenant_id, user_id }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "ids_tests.rs"]
mod ids_tests;
