//! `UserGroupMembershipService`: add a user to a user group and remove one.
//!
//! An addition needs a clear yes from the identity provider and from the grant
//! authority, for this user, this group and this state of the group. The steps
//! are in the module docs of [`crate::domain::user_group::membership`]. If the
//! snapshot is out of date at the commit, both are asked again with a new
//! snapshot, once.
//!
//! A refusal and a failure leave one audit line here. The line of a change
//! comes from the outbox, see [`crate::domain::user_group::audit`].

use std::sync::Arc;

use account_management_sdk::reason;
use authz_resolver_sdk::PolicyEnforcer;
use authz_resolver_sdk::pep::ResourceType;
use toolkit_gts::gts_id;
use toolkit_macros::domain_model;
use toolkit_security::{AccessScope, SecurityContext, pep_properties};
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::tenant::repo::TenantRepo;
use crate::domain::user::point_read::UserPointRead;
use crate::domain::user_group::audit::{self, GroupAuditEvent};
use crate::domain::user_group::grants::GrantAuthority;
use crate::domain::user_group::membership::model::AdditionOutcome;
use crate::domain::user_group::membership::repo::UserGroupMembershipRepo;
use crate::domain::user_group::replay::{RequestIdentity, Written, member_path};
use crate::domain::user_group::repo::{ChangeRecord, UserGroupRepo};
use crate::domain::user_group::service::{
    answer_while_disabled, require_active_tenant, tenant_scope,
};

/// How often an addition takes a snapshot and asks, at most.
const ADMISSION_ATTEMPTS: u32 = 2;

/// What the policy is asked.
pub(crate) mod pep {
    use super::{ResourceType, gts_id, pep_properties};

    /// The members of a user group. `OWNER_TENANT_ID` is the tenant of the path
    /// and `RESOURCE_ID` is the group, so that a grant can cover one group.
    pub const USER_GROUP_MEMBERSHIP: ResourceType = ResourceType::from_static(
        gts_id!("cf.core.am.user_group_membership.v1~"),
        &[pep_properties::OWNER_TENANT_ID, pep_properties::RESOURCE_ID],
    );

    /// One action per operation, so that each can be granted alone.
    pub mod actions {
        /// Add a user to a group.
        pub const ADD: &str = "add";
        /// Remove a user from a group.
        pub const REMOVE: &str = "remove";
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
    /// Whether the deployment uses the user groups of AM. While it does not,
    /// nobody is added. Removals work.
    enabled: bool,
}

impl UserGroupMembershipService {
    /// `enabled` is `user_groups.enabled` of the configuration.
    #[must_use]
    pub fn new(
        tenants: Arc<dyn TenantRepo>,
        groups: Arc<dyn UserGroupRepo>,
        memberships: Arc<dyn UserGroupMembershipRepo>,
        users: UserPointRead,
        grants: Arc<dyn GrantAuthority>,
        enforcer: PolicyEnforcer,
        enabled: bool,
    ) -> Self {
        Self {
            tenants,
            groups,
            memberships,
            users,
            grants,
            enforcer,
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
    /// * [`DomainError::Validation`] when the key is not valid or the tenant is
    ///   not active.
    /// * [`DomainError::CrossTenantDenied`] when the policy refuses.
    /// * [`DomainError::NotFound`] when the tenant is absent or outside the
    ///   caller's scope.
    /// * [`DomainError::UserGroupsDisabled`] when the deployment does not use
    ///   the user groups of AM. A repeated request still gets its first answer.
    /// * [`DomainError::UserNotFound`] when the tenant has no such user.
    /// * [`DomainError::UserGroupGrantRefused`] when the caller may not hand
    ///   out a role of the group.
    /// * [`DomainError::UserGroupConflict`] with `GROUP_CHANGED` when the
    ///   checks were out of date twice.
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
        let event = GroupAuditEvent::new(ctx, audit::ADD_MEMBER, tenant_id, Some(group_id))
            .with_user(user_id);
        self.try_add(ctx, tenant_id, group_id, user_id, key, event.clone())
            .await
            .inspect_err(|err| event.refused(err).log())
    }

    async fn try_add(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
        key: &str,
        event: GroupAuditEvent,
    ) -> Result<Written<()>, DomainError> {
        let request = member_request(ctx, "PUT", tenant_id, group_id, user_id, key)?;
        let scope = self
            .enter(ctx, pep::actions::ADD, tenant_id, group_id)
            .await?;
        let record = ChangeRecord {
            event,
            replay: Some(request),
        };
        if !self.enabled {
            return answer_while_disabled(&*self.groups, tenant_id, record.replay.as_ref())
                .await
                .map(Written::Replayed);
        }
        for _ in 0..ADMISSION_ATTEMPTS {
            let mode = self.grants.mode();
            let snapshot = match self
                .memberships
                .snapshot(&scope, tenant_id, group_id, user_id, mode, &record)
                .await?
            {
                Written::Fresh(snapshot) => snapshot,
                Written::Replayed(answer) => return Ok(Written::Replayed(answer)),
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
            let outcome = self
                .memberships
                .commit_addition(
                    &scope, tenant_id, group_id, user_id, mode, &snapshot, &record,
                )
                .await?;
            match outcome {
                AdditionOutcome::Committed => return Ok(Written::Fresh(())),
                AdditionOutcome::Replayed(answer) => return Ok(Written::Replayed(answer)),
                AdditionOutcome::OutOfDate => {}
            }
        }
        Err(DomainError::UserGroupConflict {
            reason: reason::aborted::GROUP_CHANGED,
            detail: format!(
                "user group {group_id} changed while the new member was checked, or the checks \
                 took too long"
            ),
        })
    }

    /// Make sure that the user is not a member of the group. An addition of the
    /// user that is in progress cannot commit any more.
    ///
    /// Neither the identity provider nor the grant authority is asked, so it
    /// works while they are down and for a user who does not exist any more. It
    /// works while the user groups of AM are switched off and while the group
    /// is being deleted.
    ///
    /// # Errors
    ///
    /// * [`DomainError::Validation`] when the key is not valid or the tenant is
    ///   not active.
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
        let event = GroupAuditEvent::new(ctx, audit::REMOVE_MEMBER, tenant_id, Some(group_id))
            .with_user(user_id);
        self.try_remove(ctx, tenant_id, group_id, user_id, key, event.clone())
            .await
            .inspect_err(|err| event.refused(err).log())
    }

    async fn try_remove(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
        key: Option<&str>,
        event: GroupAuditEvent,
    ) -> Result<Written<()>, DomainError> {
        let replay = key
            .map(|key| member_request(ctx, "DELETE", tenant_id, group_id, user_id, key))
            .transpose()?;
        let scope = self
            .enter(ctx, pep::actions::REMOVE, tenant_id, group_id)
            .await?;
        let record = ChangeRecord { event, replay };
        self.memberships
            .remove(&scope, tenant_id, group_id, user_id, &record)
            .await
    }

    /// Authorize `action` on the members of the group and resolve the tenant.
    /// Returns the scope that the repository applies to the group.
    async fn enter(
        &self,
        ctx: &SecurityContext,
        action: &str,
        tenant_id: Uuid,
        group_id: Uuid,
    ) -> Result<AccessScope, DomainError> {
        let scope = crate::domain::authz::authz_scope(
            &self.enforcer,
            ctx,
            &pep::USER_GROUP_MEMBERSHIP,
            action,
            tenant_id,
            Some(group_id),
            |request| request,
        )
        .await?;
        require_active_tenant(&*self.tenants, &scope, tenant_id).await?;
        Ok(scope)
    }
}

/// The identity of a request about one member. It has no body.
fn member_request(
    ctx: &SecurityContext,
    method: &'static str,
    tenant_id: Uuid,
    group_id: Uuid,
    user_id: Uuid,
    key: &str,
) -> Result<RequestIdentity, DomainError> {
    let target = member_path(tenant_id, group_id, user_id);
    RequestIdentity::new(ctx.into(), method, target, key.to_owned(), &(), None)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
