//! The contracts that give complete facts about users and groups. Those that give
//! what one viewer may see are in [`crate::directory`].
//!
//! [`IdentityResolverApi`] is what a consumer calls, through `ClientHub` in
//! process or through a REST client. The resolver answers it with the
//! [`IdentityResolverPluginBackend`] that it selects by vendor. Plugins run in
//! the process of the resolver.
//!
//! `#[toolkit::contract]` drops the default body of a method, so a new method
//! breaks every implementation. New inputs and outputs are fields of the requests
//! and responses instead, with the rules of [`crate::models`].

use toolkit_canonical_errors::CanonicalError;
use toolkit_security::PlatformSecurityContext;

use crate::models::{
    GetDirectGroupIdsRequest, GetDirectGroupIdsResponse, GetGroupStateRequest,
    GetGroupStateResponse,
};

/// Complete facts about users and user groups: the direct groups of a user, and the
/// state of a group.
///
/// # An answer is not filtered
///
/// It has groups that the user, or whoever looks at a page, may not see. What one viewer
/// may see is in [`IdentityDirectoryApi`](crate::IdentityDirectoryApi).
///
/// This is a **platform-plane** contract: services of the platform call it, and never a
/// user. The answer is the same for every caller. The gear has no route for it on the
/// tenant plane. In process nothing checks who calls, because `ClientHub` gives the
/// client to every gear that asks for it.
///
/// Always pass [`PlatformSecurityContext::outbound_marker`]. Over REST the client sends
/// the credential of the process, and nothing without one.
///
/// # An answer is complete, or it is an error
///
/// An error of any kind means "not known". There is no partial answer. An empty set
/// means that the user has no groups, or that the provider does not know the user.
/// [`UserGroupState::Absent`](crate::UserGroupState::Absent) means that the tenant has
/// no such group. Neither of them ever stands for a failure.
///
/// `ServiceUnavailable` and `DeadlineExceeded` say that there is no answer now. The
/// cause can pass, such as an outage, or stay, such as a resolver that does not serve
/// this contract.
///
/// # The answer is the current one
///
/// Each call reads from the provider. Neither the SDK nor the resolver keeps an
/// answer. An answer has no time in it and does not say how old it is.
///
/// The provider can be in another process, and one in the same process can read a
/// database of its own. So a call inside a database transaction holds the transaction
/// for as long as the provider needs.
///
/// # When to call it
///
/// Get the client in `post_init`, and call it from `start` on. A resolver in the
/// same process answers after its own `post_init`, when every plugin is there.
/// Before that each call is `ServiceUnavailable`. The host runs `post_init` for
/// one gear after the other, and `#[toolkit::consumes]` gives them no order. So a
/// call in the `post_init` of a consumer can come too early. Never wait there for
/// an answer: the resolver may be behind you, and then the start-up hangs. An
/// entry in `deps` would give the order, but then the gear starts only with a
/// resolver in its own process.
#[toolkit::contract(gear = "identity-resolver", version = "v1")]
pub trait IdentityResolverApi: Send + Sync {
    /// The groups that the user is a direct member of in their home tenant.
    ///
    /// The set has the direct groups only, also when the provider nests groups. A
    /// group is not in it only because it is the parent of another one. A parent
    /// group that has the user as a member itself is in it.
    ///
    /// The set has at most [`MAX_DIRECT_GROUPS`](crate::MAX_DIRECT_GROUPS) ids, each
    /// one once, in no particular order. It has every group with this member, also one
    /// that is [`Deleting`](crate::UserGroupState::Deleting): such a group is in the set
    /// until it is gone. The two operations are two reads, so a group of the set can be
    /// [`Absent`](crate::UserGroupState::Absent) in a later call.
    ///
    /// # The id is one of a user
    ///
    /// A [`UserRef`](crate::UserRef) has the home tenant and the id of a user. The
    /// same id in another tenant is another user. A user whom the provider does not
    /// know has an empty set, as a user without groups has. The resolver cannot tell
    /// whether an id is one of a user. For the id of anything else, such as a service
    /// account, the set is empty and says nothing.
    ///
    /// # Errors
    ///
    /// Any error: the groups are not known. A user with more groups than the maximum
    /// is an error too. `InvalidArgument` for a nil id.
    #[idempotency(SafeRead)]
    async fn get_direct_group_ids(
        &self,
        ctx: PlatformSecurityContext,
        req: GetDirectGroupIdsRequest,
    ) -> Result<GetDirectGroupIdsResponse, CanonicalError>;

    /// The state of a group of a tenant, and whether its provider has marked it as one
    /// for roles.
    ///
    /// [`state`](GetGroupStateResponse::state) is
    /// [`Absent`](crate::UserGroupState::Absent) when the tenant has no group with this
    /// id, also when another tenant has one. A tenant that the provider does not know
    /// has no groups. This is a value and not a `NotFound`: a missing route or a proxy
    /// in between must never look like a missing group.
    ///
    /// [`role_assignable`](GetGroupStateResponse::role_assignable) is `true` when the
    /// provider has marked this group as one for roles. It is `false` when the provider
    /// has not, or has no such mark. It does not depend on the state.
    ///
    /// # Errors
    ///
    /// Any error: nothing is known about the group. `InvalidArgument` for a nil id. A
    /// state that this version does not know is an error too, and never one of the
    /// known states.
    #[idempotency(SafeRead)]
    async fn get_group_state(
        &self,
        ctx: PlatformSecurityContext,
        req: GetGroupStateRequest,
    ) -> Result<GetGroupStateResponse, CanonicalError>;
}

/// What a plugin implements: the provider of users and groups behind the
/// resolver. The operations and their meaning are those of
/// [`IdentityResolverApi`].
///
/// A plugin must:
///
/// * read the current state, so that it sees a change that was confirmed before
///   the call, whichever replica made it;
/// * give the complete set or an error, and never an empty set because its
///   source failed;
/// * give the direct groups only: do not add a group only because it is the parent
///   of another one. A parent group that has the user as a member itself is a
///   direct group and belongs into the answer;
/// * keep a group in the set of its members until it is gone, also while its deletion
///   runs;
/// * give [`UserGroupState::Absent`](crate::UserGroupState::Absent) for a group that the
///   tenant does not have, also when another tenant has it or when the tenant is not
///   known, and never an error;
/// * give [`UserGroupState::Deleting`](crate::UserGroupState::Deleting) from the moment
///   when the deletion has begun until the group is gone. A source that deletes a group
///   at once never gives it;
/// * give `role_assignable: true` only for a group that the source has marked as one for
///   roles, whatever the state is, and say in its documentation what the mark means at
///   the provider. A source can mark each group on its own or all its groups at once. For
///   an absent group, and for every group of a source without such a mark, it is `false`;
/// * have one group for one id, over all tenants, because an answer names a group by
///   its id alone. The nil id names no group;
/// * give every caller the same answer: `ctx` does not matter;
/// * ask no gear that can ask the resolver, because the two would wait for each other;
/// * end its work within a time limit of its own, and accept that a call is
///   dropped at any time. The resolver stops waiting after its own limit, but it
///   cannot stop what the plugin has started elsewhere, such as a query;
/// * pass the suite of `testing::conformance` (feature `test-util`).
///
/// Of its errors the resolver keeps `InvalidArgument` and `ServiceUnavailable`
/// with a text of its own. `DeadlineExceeded` becomes `ServiceUnavailable`, and
/// everything else `Internal`. The text of a plugin never gets to a caller or into
/// a log line of the resolver.
///
/// Register the implementation in `ClientHub` under the scope of the GTS
/// instance of the plugin, see
/// [`IdentityResolverPluginSpecV1`](crate::IdentityResolverPluginSpecV1).
#[toolkit::contract(gear = "identity-resolver", version = "v1")]
pub trait IdentityResolverPluginBackend: Send + Sync {
    /// See [`IdentityResolverApi::get_direct_group_ids`]. The resolver has
    /// validated the request and checks the answer.
    ///
    /// # Errors
    ///
    /// Any error: the groups are not known. `ServiceUnavailable` when the source
    /// cannot be read now. `Internal` for a user with more groups than the
    /// maximum, and for a group whose id is nil in the source.
    #[idempotency(SafeRead)]
    async fn get_direct_group_ids(
        &self,
        ctx: PlatformSecurityContext,
        req: GetDirectGroupIdsRequest,
    ) -> Result<GetDirectGroupIdsResponse, CanonicalError>;

    /// See [`IdentityResolverApi::get_group_state`]. The resolver has validated the
    /// request and checks the answer: an absent group has no mark for roles.
    ///
    /// # Errors
    ///
    /// Any error: nothing is known about the group. `ServiceUnavailable` when the
    /// source cannot be read now.
    #[idempotency(SafeRead)]
    async fn get_group_state(
        &self,
        ctx: PlatformSecurityContext,
        req: GetGroupStateRequest,
    ) -> Result<GetGroupStateResponse, CanonicalError>;
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "contract_tests.rs"]
mod contract_tests;
