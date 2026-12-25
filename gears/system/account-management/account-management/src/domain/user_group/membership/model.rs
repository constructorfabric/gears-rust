//! Value types of an addition to a user group.

use time::{Duration, OffsetDateTime};
use toolkit_macros::domain_model;

use crate::domain::user_group::replay::StoredAnswer;

/// How long after its snapshot an addition may commit.
pub const ADMISSION_LIFETIME: Duration = Duration::seconds(60);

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
    /// The latest time of the commit, by the clock of the database.
    pub deadline: OffsetDateTime,
}

/// The result of the commit of an addition that was not refused.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdditionOutcome {
    /// The user is a member now, whether or not the user was one before.
    Committed,
    /// The same request was carried out in the meantime. This is the answer it
    /// got.
    Replayed(StoredAnswer),
    /// The snapshot is not true any more. Nothing was written. The addition
    /// needs a new snapshot and new checks.
    OutOfDate,
}
