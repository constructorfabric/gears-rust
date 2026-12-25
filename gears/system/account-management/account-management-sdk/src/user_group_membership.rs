//! Public contract of the members of user groups.
//!
//! A membership is a direct link between a user and a group of the same tenant.
//! Members are users: a service account and another group cannot be members.
//!
//! The four operations are methods of [`crate::AccountManagementClient`]. The
//! REST API offers the same operations with the same checks.
//!
//! AM stores the two ids of a link and nothing else about the user. The names
//! in the types below are read for each answer. A name is absent when the
//! caller may not read it or when it cannot be read at the moment. The link is
//! there all the same.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A member of the user group that was asked for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UserGroupMember {
    pub user_id: Uuid,
    /// Needs the permission to list users. Also absent when the identity
    /// provider has no display name for the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// Needs the permission to list users.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
}

impl UserGroupMember {
    #[must_use]
    pub const fn new(
        user_id: Uuid,
        display_name: Option<String>,
        username: Option<String>,
    ) -> Self {
        Self {
            user_id,
            display_name,
            username,
        }
    }
}

/// The link between a user and a group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct UserGroupMembership {
    pub user_id: Uuid,
    pub group_id: Uuid,
    /// Needs the permission to read this group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
    /// Needs the permission to list users. Also absent when the identity
    /// provider has no display name for the user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_display_name: Option<String>,
}

impl UserGroupMembership {
    #[must_use]
    pub const fn new(
        user_id: Uuid,
        group_id: Uuid,
        group_name: Option<String>,
        user_display_name: Option<String>,
    ) -> Self {
        Self {
            user_id,
            group_id,
            group_name,
            user_display_name,
        }
    }
}

/// Whose links to read. There is no way to ask for all links of a tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum MembershipSelector {
    /// The groups of these users: 1 to 100 ids. An empty list is refused.
    Users(Vec<Uuid>),
    /// The members of this group.
    Group(Uuid),
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "user_group_membership_tests.rs"]
mod user_group_membership_tests;
