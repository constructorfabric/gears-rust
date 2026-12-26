//! What authorization asks about users and groups.

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use crate::ids::{TenantId, UserGroupId, UserRef};

/// The groups of a user, and whether a group can get a role. Complete, and
/// without a check of who is allowed to see them.
///
/// ```ignore
/// use identity_resolver_sdk::PlatformUserGroupReadApi;
///
/// // In `post_init`, when every gear has registered its clients.
/// let groups = ctx.client_hub().get::<dyn PlatformUserGroupReadApi>()?;
/// ```
///
/// # Who may call it
///
/// Only a gear that decides about access: the one that evaluates policies, and
/// the one that assigns roles to groups. A user can have a right through a group
/// that they may not see, and such a gear must know of it. A public listing
/// would leave the group out, and its own permission check would ask the same
/// gear again.
///
/// `ClientHub` gives the reader to every gear that asks for it and cannot check
/// who that is, so this rule is up to the gears. Whoever shows groups or members
/// to somebody uses the listings of the provider, which check the permission of
/// the caller. An answer of this contract must not get to a tenant: no route
/// may expose it.
///
/// This is a **platform-plane** contract (`cpt-cf-adr-two-plane-auth`): `ctx`
/// is a marker of the plane at compile time and not an identity. In process, a
/// caller without a real [`PlatformSecurityContext`] passes
/// [`PlatformSecurityContext::outbound_marker`]. An implementation must not
/// decide anything by it.
///
/// # An answer is complete, or it is an error
///
/// An error of any kind means that nothing is known. The caller must then refuse
/// the request. It must not go on with an empty set, an older answer or another
/// source: a missing group takes away the rights that the group gives, and it
/// gives access where a rule denies it to the group.
///
/// Errors are [`CanonicalError`]s and carry no id. `ServiceUnavailable` says that
/// a later call can succeed: the provider is not ready, or its store is down or
/// too slow. No kind of error allows the request to go on.
///
/// # What an implementation must do
///
/// * Read the current state, so that a change which was confirmed before the
///   call is seen, whichever replica made it.
/// * Ask no gear that can ask this reader, above all no authorization.
/// * End within a time limit of its own. A caller can drop a call at any time.
///
/// AM reads its database, so do not call it inside a database transaction. It
/// answers with an error there.
///
/// There is no remote binding yet: the provider and its callers are in one
/// process.
#[toolkit::contract(gear = "account-management", version = "v1")]
pub trait PlatformUserGroupReadApi: Send + Sync {
    /// The groups that `subject` is a direct member of in their home tenant,
    /// each one once. A user without groups, and one that the provider does not
    /// know, has an empty set.
    ///
    /// A group that is being deleted is one of them until the link is gone. So
    /// is every group while group grants are switched off. Do not leave out a
    /// group because [`Self::validate_group_principal`] says no to it: that is
    /// about new assignments, and the existing ones count until they are
    /// removed.
    ///
    /// The largest answer has 10,000 ids. A client over a network must accept a
    /// response of that size.
    ///
    /// Only the tenant of the user counts, not the one of the resource that the
    /// user asks for.
    ///
    /// # The caller classifies the subject first
    ///
    /// Build the [`UserRef`] only for a verified user, from the tenant and the
    /// id of that verified identity. An answer for anything else means nothing:
    /// a service account, for example, has no user groups and an empty set here.
    /// If the kind of the subject, the tenant or the id is unknown, fail the
    /// evaluation and do not call.
    ///
    /// # Errors
    ///
    /// Any error: the groups are not known. There is no partial result. A user
    /// with more than 10,000 groups is an error too.
    #[idempotency(SafeRead)]
    async fn get_direct_group_ids(
        &self,
        ctx: &PlatformSecurityContext,
        subject: UserRef,
    ) -> Result<Vec<UserGroupId>, CanonicalError>;

    /// Whether the group can get a new role assignment. `tenant_id` is the
    /// tenant that owns the group.
    ///
    /// `true` for an active group of the tenant in a deployment that assigns
    /// roles to groups. `false` for every other group, and it does not tell why:
    /// the group can be unknown, belong to another tenant or be about to be
    /// deleted, or the deployment has no group grants.
    ///
    /// Call it after the reservation for the assignment is stored and before it
    /// becomes active. Only `true` may activate it. After `false` remove it.
    /// After an error it stays a reservation, and nobody gets the role.
    ///
    /// # Errors
    ///
    /// Any error: no answer. That is also so while the deployment switches group
    /// grants off, because nothing may become active then.
    #[idempotency(SafeRead)]
    async fn validate_group_principal(
        &self,
        ctx: &PlatformSecurityContext,
        tenant_id: TenantId,
        group_id: UserGroupId,
    ) -> Result<bool, CanonicalError>;
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "platform_tests.rs"]
mod platform_tests;
