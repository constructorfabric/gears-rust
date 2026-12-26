//! Typed ids. A tenant, a user and a group are all named by a UUID, and none of
//! them can stand in for another.

use std::fmt;

use serde::{Deserialize, Serialize};
pub use tenant_resolver_sdk::TenantId;
use uuid::Uuid;

/// The id of a user in the directory of their tenant. It says nothing without
/// the tenant, see [`UserRef`].
///
/// The [`Debug`](fmt::Debug) form leaves out the id, so that the id of a person
/// does not get into a log by accident. Whoever needs it takes the field.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UserId(pub Uuid);

impl fmt::Debug for UserId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UserId").finish_non_exhaustive()
    }
}

/// The id of a user group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UserGroupId(pub Uuid);

/// A user, named by their home tenant and their id. The same id in another
/// tenant is another user.
///
/// It is a key to look something up. It proves nothing and gives no right, and
/// nobody can tell from it whether the id belongs to a user at all. So whoever
/// builds one must know that already, from an identity that was verified. The
/// tenant is the one of the user, also when the user asks for a resource of
/// another tenant.
///
/// Its [`Debug`](fmt::Debug) form shows the tenant and not the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct UserRef {
    /// The home tenant of the user.
    pub tenant_id: TenantId,
    pub user_id: UserId,
}

impl UserRef {
    #[must_use]
    pub const fn new(tenant_id: TenantId, user_id: UserId) -> Self {
        Self { tenant_id, user_id }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "ids_tests.rs"]
mod ids_tests;
