//! Typed ids. A tenant and a user are both named by a UUID, and neither can stand in
//! for the other.

use std::fmt;

use serde::{Deserialize, Serialize};
pub use tenant_resolver_sdk::TenantId;
use uuid::Uuid;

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

/// A user, named by their home tenant and their id. The same id in another
/// tenant is another user.
///
/// It is a key to look something up. Nothing checks that the id is one of a user: for
/// the id of anything else an answer is empty and says nothing. The tenant is the home
/// tenant of the user, also when the user works in another tenant.
///
/// Its [`Debug`](fmt::Debug) form shows the tenant and not the user. It has no JSON
/// form: no request and no response has it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct UserRef {
    /// The home tenant of the user.
    pub tenant_id: TenantId,
    /// The user in that tenant.
    pub user_id: UserId,
}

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
