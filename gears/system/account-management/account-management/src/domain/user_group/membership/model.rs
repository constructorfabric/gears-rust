//! Value types of an addition to a user group and of the lookups.

use std::collections::BTreeSet;

use account_management_sdk::MembershipSelector;
use time::{Duration, OffsetDateTime};
use toolkit_macros::domain_model;
use uuid::Uuid;

use crate::domain::error::DomainError;

/// How long after its snapshot an addition may commit.
pub const ADMISSION_LIFETIME: Duration = Duration::seconds(60);

/// How long a removal is remembered. An addition that was checked before the
/// removal is past its deadline by then.
#[allow(
    clippy::duration_suboptimal_units,
    reason = "from_mins is unstable on workspace MSRV; keep from_secs"
)]
pub const REMOVAL_LIFETIME: std::time::Duration = std::time::Duration::from_secs(300);

const _: () =
    assert!(REMOVAL_LIFETIME.as_secs() > ADMISSION_LIFETIME.whole_seconds().unsigned_abs());

/// The highest [`AdmissionLimits::max_groups_per_user`] that a deployment can
/// configure. A replica reads the groups of a user up to this number, whatever
/// its own configuration is. So to raise it takes two releases: first every
/// replica must read more, and only then may one of them accept more.
pub const MAX_GROUPS_PER_USER: u32 = 10_000;

/// The limits of a deployment for additions.
#[domain_model]
#[derive(Debug, Clone, Copy)]
pub struct AdmissionLimits {
    /// The most groups that one user can be a member of, in one tenant.
    pub max_groups_per_user: u32,
    /// [`ADMISSION_LIFETIME`], except in tests.
    pub lifetime: Duration,
}

impl AdmissionLimits {
    #[must_use]
    pub const fn new(max_groups_per_user: u32) -> Self {
        Self {
            max_groups_per_user,
            lifetime: ADMISSION_LIFETIME,
        }
    }
}

/// What an addition was checked against.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionSnapshot {
    /// See [`crate::domain::user_group::model::UserGroupModel::membership_revision`].
    pub membership_revision: i64,
    /// The number of the last write to the user groups of the tenant. A removal
    /// with a higher one came later.
    pub write_revision: i64,
    /// The latest time of the commit, by the clock of the database.
    pub deadline: OffsetDateTime,
}

/// The most users that one lookup can ask for.
const MAX_SELECTED_USERS: usize = 100;

/// Whose links a lookup reads. No value of it stands for all links of a tenant.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkFilter {
    /// Without repeated ids, in order. An empty set selects nothing.
    Users(BTreeSet<Uuid>),
    Group(Uuid),
}

impl TryFrom<MembershipSelector> for LinkFilter {
    type Error = DomainError;

    /// The bound is on the ids that the caller sends, repeated ones included.
    ///
    /// # Errors
    ///
    /// [`DomainError::Validation`] when the selector has no user or more than
    /// 100, or is of a kind that this version does not know.
    fn try_from(selector: MembershipSelector) -> Result<Self, DomainError> {
        match selector {
            MembershipSelector::Users(users) if (1..=MAX_SELECTED_USERS).contains(&users.len()) => {
                Ok(Self::Users(users.into_iter().collect()))
            }
            MembershipSelector::Users(users) => Err(DomainError::Validation {
                detail: format!(
                    "a lookup takes 1 to {MAX_SELECTED_USERS} user ids, got {}",
                    users.len()
                ),
            }),
            MembershipSelector::Group(group_id) => Ok(Self::Group(group_id)),
            _ => Err(DomainError::Validation {
                detail: "this lookup of links is not supported".to_owned(),
            }),
        }
    }
}

/// A user in a group.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MembershipLink {
    pub user_id: Uuid,
    pub group_id: Uuid,
}
