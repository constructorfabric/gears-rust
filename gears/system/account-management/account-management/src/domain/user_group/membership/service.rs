//! `UserGroupMembershipService`: add a user to a user group, remove one, and
//! look up the links between users and groups.
//!
//! An addition needs a clear yes from the identity provider and from the grant
//! authority, for this user, this group and this state of the group. The steps
//! are in the module docs of [`crate::domain::user_group::membership`]. If the
//! snapshot is out of date at the commit, the addition ends with a conflict. It
//! does not start again by itself: somebody can have removed the user in the
//! meantime, and a removal that was confirmed must not be undone by a request
//! that was sent before it. Only the client can decide to send a new one.
//!
//! A lookup needs a group or 1 to 100 users. It never answers for a whole
//! tenant, and the caller's scope limits every row and every cursor.
//!
//! A refused or failed change leaves one audit line here. The line of a change
//! comes from the outbox, see [`crate::domain::user_group::audit`].

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use account_management_sdk::{
    IdpUser, MembershipSelector, USER_GROUP_MEMBERSHIP_RESOURCE_TYPE, UserGroupMember,
    UserGroupMembership,
};
use authz_resolver_sdk::PolicyEnforcer;
use authz_resolver_sdk::pep::ResourceType;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use toolkit_macros::domain_model;
use toolkit_odata::{ODataQuery, Page};
use toolkit_security::{AccessScope, SecurityContext, pep_properties};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::tenant::repo::TenantRepo;
use crate::domain::user::point_read::UserPointRead;
use crate::domain::user_group::audit::{GroupAuditEvent, Operation};
use crate::domain::user_group::grants::GrantAuthority;
use crate::domain::user_group::listing::{PageLimit, bind_cursor, refuse_select};
use crate::domain::user_group::membership::labels;
use crate::domain::user_group::membership::model::{LinkFilter, MembershipLink};
use crate::domain::user_group::membership::repo::UserGroupMembershipRepo;
use crate::domain::user_group::replay::{KeyedOperation, RequestKey, Written, name_the_key};
use crate::domain::user_group::repo::{ChangeRecord, UserGroupRepo};
use crate::domain::user_group::service::{
    answer_while_disabled, enter, find_group, sweep, tenant_scope,
};

/// What the policy is asked.
pub(crate) mod pep {
    use super::{ResourceType, USER_GROUP_MEMBERSHIP_RESOURCE_TYPE, pep_properties};

    /// The members of a user group. `OWNER_TENANT_ID` is the tenant of the path
    /// and `RESOURCE_ID` is the group, when the operation names one. So a grant
    /// can cover one group.
    pub const USER_GROUP_MEMBERSHIP: ResourceType = ResourceType::from_static(
        USER_GROUP_MEMBERSHIP_RESOURCE_TYPE,
        &[pep_properties::OWNER_TENANT_ID, pep_properties::RESOURCE_ID],
    );

    /// One action per operation, so that each can be granted alone.
    pub mod actions {
        /// Add a user to a group.
        pub const ADD: &str = "add";
        /// Remove a user from a group.
        pub const REMOVE: &str = "remove";
        /// Look up members and links.
        pub const LIST: &str = "list";

        /// Every action. The permission catalog test compares it with the
        /// registered permissions.
        #[cfg(test)]
        pub const ALL: &[&str] = &[ADD, REMOVE, LIST];
    }
}

/// The operations on the members of user groups.
#[domain_model]
pub struct UserGroupMembershipService {
    tenants: Arc<dyn TenantRepo>,
    groups: Arc<dyn UserGroupRepo>,
    memberships: Arc<dyn UserGroupMembershipRepo>,
    users: UserPointRead,
    grants: Arc<dyn GrantAuthority>,
    enforcer: PolicyEnforcer,
    page_limit: PageLimit,
    /// Whether the deployment uses the user groups of AM. While it does not,
    /// nobody is added. Removals and lookups work.
    enabled: bool,
}

impl UserGroupMembershipService {
    /// `listing_max_top` is the page size limit of the deployment for all
    /// lists. A page never has more than 100 rows. `enabled` is
    /// `user_groups.enabled` of the configuration.
    #[must_use]
    #[allow(
        clippy::too_many_arguments,
        reason = "each dependency has its own type, and there is one caller"
    )]
    pub fn new(
        tenants: Arc<dyn TenantRepo>,
        groups: Arc<dyn UserGroupRepo>,
        memberships: Arc<dyn UserGroupMembershipRepo>,
        users: UserPointRead,
        grants: Arc<dyn GrantAuthority>,
        enforcer: PolicyEnforcer,
        listing_max_top: u32,
        enabled: bool,
    ) -> Self {
        Self {
            tenants,
            groups,
            memberships,
            users,
            grants,
            enforcer,
            page_limit: PageLimit::new(listing_max_top),
            enabled,
        }
    }

    /// Make the user a member of the group. `key` is the `Idempotency-Key`: the
    /// same request with the same key gets the first answer again, also when
    /// the user was removed in the meantime. The answer does not tell whether
    /// the user was a member before.
    ///
    /// # Errors
    ///
    /// * [`DomainError::Validation`] when the key is not valid.
    /// * [`DomainError::TenantNotActive`] when the tenant is not active.
    /// * [`DomainError::CrossTenantDenied`] when the policy refuses.
    /// * [`DomainError::NotFound`] when the tenant is absent or outside the
    ///   caller's scope.
    /// * [`DomainError::UserGroupsDisabled`] when the deployment does not use
    ///   the user groups of AM. A repeated request still gets its first answer.
    /// * [`DomainError::UserNotFound`] when the tenant has no such user.
    /// * [`DomainError::UserGroupGrantRefused`] when the caller may not hand
    ///   out a role of the group.
    /// * [`DomainError::UserGroupConflict`] with `GROUP_CHANGED` when the
    ///   checks were out of date at the commit. That answer is not stored, so
    ///   the caller can send the same request with the same key again.
    /// * The errors of [`UserPointRead`], [`GrantAuthority::admit_addition`],
    ///   [`UserGroupMembershipRepo::snapshot`] and
    ///   [`UserGroupMembershipRepo::commit_addition`].
    pub async fn add(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
        key: &str,
    ) -> Result<Written<()>, DomainError> {
        let event = GroupAuditEvent::new(ctx, Operation::AddMember, tenant_id, Some(group_id))
            .with_user(user_id);
        self.try_add(ctx, tenant_id, group_id, user_id, key, event.event_id)
            .await
            .inspect_err(|err| event.refused(err).log())
            .map_err(name_the_key)
    }

    async fn try_add(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
        key: &str,
        event_id: Uuid,
    ) -> Result<Written<()>, DomainError> {
        let operation = KeyedOperation::AddMember { group_id, user_id };
        let key = member_key(operation, key)?;
        let scope = self
            .enter(ctx, pep::actions::ADD, tenant_id, Some(group_id))
            .await?;
        let record = ChangeRecord {
            event_id,
            requested_by: ctx.into(),
            key: Some(key),
        };
        let request = record.request(operation);
        let request = request.as_ref();
        if !self.enabled {
            let answer = answer_while_disabled(&*self.groups, &scope, tenant_id, request);
            return answer.await?.into_member().map(Written::Replayed);
        }
        let mode = self.grants.mode();
        let Some(snapshot) = self
            .memberships
            .snapshot(&scope, tenant_id, group_id, user_id, mode, request)
            .await?
        else {
            return Ok(Written::Replayed(()));
        };
        // No transaction is open and no connection is held here.
        let tenant = self
            .users
            .resolve_tenant(ctx, &tenant_scope(&scope), tenant_id)
            .await?;
        self.users.require(ctx, &tenant, user_id).await?;
        self.grants
            .admit_addition(ctx, tenant_id, group_id, user_id)
            .await?;
        self.memberships
            .commit_addition(
                &scope, tenant_id, group_id, user_id, mode, &snapshot, &record,
            )
            .await
    }

    /// Make sure that the user is not a member of the group. An addition of this
    /// user to the group that is being checked at the moment ends with a
    /// conflict, so only a new request can make the user a member again.
    /// Additions of other users go on.
    ///
    /// Neither the identity provider nor the grant authority is asked, so it
    /// works while they are down and for a user who does not exist any more. It
    /// works while the user groups of AM are switched off and while the group
    /// is being deleted.
    ///
    /// # Errors
    ///
    /// * [`DomainError::Validation`] when the key is not valid.
    /// * [`DomainError::TenantNotActive`] when the tenant is not active.
    /// * [`DomainError::CrossTenantDenied`] when the policy refuses.
    /// * [`DomainError::NotFound`] when the tenant is absent or outside the
    ///   caller's scope.
    /// * The errors of [`UserGroupMembershipRepo::remove`].
    pub async fn remove(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
        key: Option<&str>,
    ) -> Result<Written<()>, DomainError> {
        let event = GroupAuditEvent::new(ctx, Operation::RemoveMember, tenant_id, Some(group_id))
            .with_user(user_id);
        self.try_remove(ctx, tenant_id, group_id, user_id, key, event.event_id)
            .await
            .inspect_err(|err| event.refused(err).log())
            .map_err(name_the_key)
    }

    async fn try_remove(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
        key: Option<&str>,
        event_id: Uuid,
    ) -> Result<Written<()>, DomainError> {
        let operation = KeyedOperation::RemoveMember { group_id, user_id };
        let key = key.map(|key| member_key(operation, key)).transpose()?;
        let scope = self
            .enter(ctx, pep::actions::REMOVE, tenant_id, Some(group_id))
            .await?;
        let record = ChangeRecord {
            event_id,
            requested_by: ctx.into(),
            key,
        };
        self.memberships
            .remove(&scope, tenant_id, group_id, user_id, &record)
            .await
    }

    /// Forget the removals that no addition can have missed any more, for the
    /// background task of the gear, until `stop` is cancelled. Returns their number.
    ///
    /// # Errors
    ///
    /// The errors of [`UserGroupMembershipRepo::delete_old_removals`].
    pub async fn delete_old_removals(&self, stop: &CancellationToken) -> Result<u64, DomainError> {
        sweep(stop, |limit| self.memberships.delete_old_removals(limit)).await
    }

    /// Read one page of the members of a group in any state, ordered by user.
    ///
    /// The names of the users are there if the caller may list users and the
    /// identity provider gives them.
    ///
    /// # Errors
    ///
    /// The errors of [`Self::list_memberships`].
    pub async fn list_members(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        query: ODataQuery,
    ) -> Result<Page<UserGroupMember>, DomainError> {
        let selector = MembershipSelector::Group(group_id);
        let links = self
            .links(ctx, tenant_id, selector, "list_user_group_members", query)
            .await?;
        let deadline = labels::deadline_of_page();
        let users = self.names_of_users(ctx, tenant_id, &links, deadline).await;
        Ok(links.map_items(|link| {
            let mut member = UserGroupMember::new(link.user_id);
            if let Some(user) = users.get(&link.user_id) {
                member.display_name.clone_from(&user.display_name);
                member.username = Some(user.username.clone());
            }
            member
        }))
    }

    /// Read one page of the links of 1 to 100 users or of one group, ordered by
    /// user and then by group.
    ///
    /// A link to a group outside the caller's scope is left out. A user without
    /// a visible link gives no row, whether or not the user exists.
    ///
    /// The names of the users are there as in [`Self::list_members`], and the
    /// name of a group if the caller may read that group.
    ///
    /// # Errors
    ///
    /// * [`DomainError::CrossTenantDenied`] when the policy refuses.
    /// * [`DomainError::NotFound`] when the tenant is absent or outside the
    ///   caller's scope.
    /// * [`DomainError::UserGroupNotFound`] when the group that the caller asks
    ///   for is absent or outside the caller's scope.
    /// * [`DomainError::TenantNotActive`] when the tenant is not active.
    /// * [`DomainError::Validation`] when the selector has no user or more than
    ///   100, the limit is not 1 to 100, `query` has a filter, an order or a
    ///   selection of fields, or the cursor was issued for another list.
    /// * [`DomainError::ServiceUnavailable`] when the policy service or the
    ///   database is not available.
    pub async fn list_memberships(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        selector: MembershipSelector,
        query: ODataQuery,
    ) -> Result<Page<UserGroupMembership>, DomainError> {
        let links = self
            .links(
                ctx,
                tenant_id,
                selector,
                "list_user_group_memberships",
                query,
            )
            .await?;
        let groups = links.items.iter().map(|link| link.group_id).collect();
        let deadline = labels::deadline_of_page();
        let (users, groups) = tokio::join!(
            self.names_of_users(ctx, tenant_id, &links, deadline),
            labels::read_group_names(
                &*self.groups,
                &self.enforcer,
                ctx,
                tenant_id,
                groups,
                deadline
            ),
        );
        Ok(links.map_items(|link| {
            let user = users.get(&link.user_id);
            let mut membership = UserGroupMembership::new(link.user_id, link.group_id);
            membership.group_name = groups.get(&link.group_id).cloned();
            membership.user_display_name = user.and_then(|user| user.display_name.clone());
            membership
        }))
    }

    /// The links of a lookup, without names. `list` names the operation in an
    /// error.
    async fn links(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        selector: MembershipSelector,
        list: &str,
        mut query: ODataQuery,
    ) -> Result<Page<MembershipLink>, DomainError> {
        let group_id = match &selector {
            MembershipSelector::Group(group_id) => Some(*group_id),
            _ => None,
        };
        let scope = self
            .enter(ctx, pep::actions::LIST, tenant_id, group_id)
            .await?;
        let filter = LinkFilter::try_from(selector)?;
        if query.has_filter() || !query.order.is_empty() {
            return Err(DomainError::Validation {
                detail: format!("{list} takes no other filter and no order"),
            });
        }
        refuse_select(&query, list)?;
        query.limit = Some(self.page_limit.size(query.limit)?);
        let query = bind_cursor(query, list, ctx, &scope, tenant_id, &format!("{filter:?}"))?;
        if let Some(group_id) = group_id {
            find_group(&*self.groups, &scope, tenant_id, group_id).await?;
        }
        self.memberships
            .list(&scope, tenant_id, &filter, &query)
            .await
    }

    async fn names_of_users(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        links: &Page<MembershipLink>,
        deadline: Instant,
    ) -> HashMap<Uuid, IdpUser> {
        let users: BTreeSet<_> = links.items.iter().map(|link| link.user_id).collect();
        labels::read_users(&self.users, &self.enforcer, ctx, tenant_id, users, deadline).await
    }

    /// See [`enter`]. Without a group it is about the members of all groups that the
    /// caller may see.
    async fn enter(
        &self,
        ctx: &SecurityContext,
        action: &str,
        tenant_id: Uuid,
        group_id: Option<Uuid>,
    ) -> Result<AccessScope, DomainError> {
        let (enforcer, tenants) = (&self.enforcer, &*self.tenants);
        let resource = &pep::USER_GROUP_MEMBERSHIP;
        enter(
            enforcer, tenants, ctx, resource, action, tenant_id, group_id,
        )
        .await
    }
}

/// The key of a request about one member. The request has no body.
fn member_key(operation: KeyedOperation, key: &str) -> Result<RequestKey, DomainError> {
    RequestKey::new(operation, key.to_owned(), &(), None)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
