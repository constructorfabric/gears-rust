//! Grant guard contract for user groups.
//!
//! A role can be assigned to a user group, and then every member of the group
//! has the role. So whoever adds a member hands out the roles of the group.
//! Account Management (AM) stores the groups and knows nothing about roles.
//! The gear that assigns roles, called the grant authority here, decides
//! whether a caller may hand them out, and AM asks it.
//!
//! The grant authority implements [`UserGroupGrantGuard`], publishes one
//! [`UserGroupGrantGuardSpecV1`](crate::gts::UserGroupGrantGuardSpecV1) plugin
//! instance through the `gts_publication(entities = …)` of its gear, and binds
//! the implementation in `init` as the scoped `ClientHub` client of the
//! instance:
//!
//! ```ignore
//! use account_management_sdk::{
//!     AssignmentPolicy, UserGroupGrantGuard, UserGroupGrantGuardSpecV1,
//! };
//! use toolkit::gts::PluginV1;
//! use toolkit::gts_publication::GtsPublicationInputs;
//! use toolkit::plugins::bind_plugin_instances;
//! use types_registry_sdk::GtsId;
//!
//! #[toolkit::gear(name = "my-authority", gts_publication(entities = MyAuthority::guard_instance))]
//! pub struct MyAuthority;
//!
//! impl MyAuthority {
//!     fn guard_instance(
//!         _inputs: &GtsPublicationInputs<'_>,
//!     ) -> anyhow::Result<Vec<(GtsId, serde_json::Value)>> {
//!         let id = UserGroupGrantGuardSpecV1::gts_make_instance_id(
//!             "acme.core._.my_authority_guard.v1",
//!         );
//!         let instance = PluginV1::<UserGroupGrantGuardSpecV1> {
//!             id: id.clone(),
//!             vendor: "acme".to_owned(),
//!             priority: 0,
//!             properties: UserGroupGrantGuardSpecV1 {
//!                 assignment_policy: AssignmentPolicy::RosterIndependent,
//!             },
//!         };
//!         Ok(vec![(GtsId::try_new(id.as_ref())?, serde_json::to_value(&instance)?)])
//!     }
//! }
//!
//! // In `MyAuthority::init`:
//! let guard: Arc<dyn UserGroupGrantGuard> = Arc::new(MyGuard::new(/* … */));
//! bind_plugin_instances::<UserGroupGrantGuardSpecV1, _>(
//!     &ctx.client_hub(),
//!     ctx.gts_publication_manifest()?.documents(),
//!     &guard,
//! )?;
//! ```
//!
//! # Contract
//!
//! * **One guard, in the process of AM, fixed at startup.** AM takes the
//!   instances that the gears of its process published and resolves the client
//!   in its `post_init`, after every application `init`. The order in which AM
//!   and the authority initialize does not matter. With
//!   `user_groups.grants.mode = required` AM does not start without exactly one
//!   published guard that has a client. `vendor` and `priority` are ignored.
//! * **Ready when its own `init` ends.** AM can ask
//!   [`UserGroupGrantGuard::has_blocking_assignments`] about every group during
//!   its own start, when the stored mode changes to `disabled`, and about
//!   several groups at the same time. That can be before the `post_init` of the
//!   authority has run, so the guard must not depend on anything that is set up
//!   later than in `init`.
//! * **The policy must not depend on the roster.** The instance declares an
//!   [`AssignmentPolicy`]. AM accepts only
//!   [`AssignmentPolicy::RosterIndependent`], see there for the reason.
//! * **An assignment starts as a reservation.** The authority first stores an
//!   inert reservation that [`UserGroupGrantGuard::has_blocking_assignments`]
//!   already reports. Then it asks the Identity Resolver for the state of the
//!   group: that is `IdentityResolverApi::get_group_state` of the crate
//!   `identity-resolver-sdk`, which AM answers. Only for a group that is active
//!   and `role_assignable` does it activate the assignment, and the reservation
//!   stays visible until then. So a deletion of the group either sees the
//!   reservation or happens first, and then the group is not active any more. The
//!   same holds for the change to `disabled`: from the moment at which AM begins
//!   to ask about all groups, it gives the state of none of them, and after the
//!   change no group is `role_assignable`. After an error the reservation stays
//!   what it is.
//! * **Only a clear answer counts.** An error, a panic and an answer that does
//!   not come within `user_groups.grants.guard_timeout_ms` are none. AM then
//!   refuses the new member as unavailable (HTTP 503). A group that is being
//!   deleted stays with its members, and AM asks again once a minute.
//! * **Read-only and safe to cancel.** AM drops the call when the time is up or
//!   the caller goes away. It holds no database connection during the call.

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use toolkit_security::SecurityContext;
use uuid::Uuid;

/// What the right to assign a role to a group depends on.
///
/// AM asks the guard before it adds a member, and the authority can assign a
/// role to the same group at the same moment. Both are safe in either order
/// only if the right to assign the role covers every possible member.
///
/// AM refuses to start with a policy that it does not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum AssignmentPolicy {
    /// Whoever may assign a role to a group may do so whatever members the
    /// group has or gets.
    RosterIndependent,
    /// The decision looks at the current members of the group. AM refuses to
    /// start with such a guard.
    RosterDependent,
}

/// A user who is about to become a member of a group.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
#[allow(
    clippy::struct_field_names,
    reason = "every other contract of AM names these ids in this way"
)]
pub struct MemberAddition {
    /// The tenant that owns the group and the user.
    pub tenant_id: Uuid,
    pub group_id: Uuid,
    pub user_id: Uuid,
}

impl MemberAddition {
    #[must_use]
    pub const fn new(tenant_id: Uuid, group_id: Uuid, user_id: Uuid) -> Self {
        Self {
            tenant_id,
            group_id,
            user_id,
        }
    }
}

/// Why a guard did not say yes.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum UserGroupGrantGuardError {
    /// The caller may not hand out the roles of the group (HTTP 403).
    ///
    /// `reason` is a stable token. The client gets it as the reason of the
    /// problem, and the audit line of the request has it too. So AM passes on
    /// only an `UPPER_SNAKE` token that starts with a letter and has at most 64
    /// characters (`[A-Z][A-Z0-9_]{0,63}`), and none that AM uses itself: no
    /// constant of [`crate::reason`], [`crate::precondition`] or
    /// [`crate::field`], and nothing that only an audit line of AM has, such as
    /// `USER_NOT_FOUND`. In place of any other text the client gets
    /// [`REFUSED_BY_GRANT_AUTHORITY`](crate::reason::permission::REFUSED_BY_GRANT_AUTHORITY),
    /// and AM logs an error without the text.
    ///
    /// `detail` goes to the log only.
    #[error("refused ({reason}): {detail}")]
    Refused { reason: String, detail: String },
    /// The guard cannot decide now (HTTP 503). `detail` goes to the log only.
    #[error("unavailable: {detail}")]
    Unavailable { detail: String },
}

/// The answer of [`UserGroupGrantGuard::has_blocking_assignments`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockingAssignments {
    /// The group has an assignment or a reservation for one, and must stay.
    Present,
    /// The check was complete and has found none. AM deletes the group.
    Absent,
}

/// A guard cannot answer a question that refuses nobody (HTTP 503).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("unavailable: {detail}")]
pub struct UserGroupGrantGuardUnavailable {
    /// Goes to the log only.
    pub detail: String,
}

/// The questions that AM asks the grant authority. See the module docs for the
/// registration and the contract.
#[async_trait]
pub trait UserGroupGrantGuard: Send + Sync + 'static {
    /// May the caller in `ctx` hand out every role that the group has now, each
    /// at its own scope? An assignment that was committed before the call must
    /// be taken into account.
    ///
    /// AM has already authorized the caller to add members and has checked the
    /// tenant, the group and the user.
    ///
    /// # Errors
    ///
    /// * [`UserGroupGrantGuardError::Refused`] when the caller may not.
    /// * [`UserGroupGrantGuardError::Unavailable`] when there is no answer now.
    async fn check_member_addition(
        &self,
        ctx: &SecurityContext,
        addition: &MemberAddition,
    ) -> Result<(), UserGroupGrantGuardError>;

    /// Does the group have an assignment or a reservation for one? AM deletes
    /// the group only if not.
    ///
    /// [`BlockingAssignments::Absent`] needs a complete check. There is no caller,
    /// because the answer must be the same whoever asks.
    ///
    /// # Errors
    ///
    /// [`UserGroupGrantGuardUnavailable`] when there is no complete answer now.
    async fn has_blocking_assignments(
        &self,
        tenant_id: Uuid,
        group_id: Uuid,
    ) -> Result<BlockingAssignments, UserGroupGrantGuardUnavailable>;
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "user_group_grant_tests.rs"]
mod user_group_grant_tests;
