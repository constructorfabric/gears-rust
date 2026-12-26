//! `UserGroupDeletionService`: delete a user group, and tell how a deletion
//! stands. See the module docs of [`crate::domain::user_group::deletion`].
//!
//! A deletion that is refused before it starts leaves one audit line here. The
//! line of a deletion that ended, blocked or not, comes from the outbox, see
//! [`crate::domain::user_group::audit`].

use std::sync::Arc;

use account_management_sdk::{UserGroupWriteOptions, reason};
use authz_resolver_sdk::PolicyEnforcer;
use tokio::time::Instant;
use toolkit_macros::domain_model;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use super::model::{
    Attempt, Begun, DeletionOutcome, DeletionRequest, GroupDeletion, REQUEST_LIMIT,
};
use super::repo::GroupDeletionRepo;
use crate::domain::error::DomainError;
use crate::domain::tenant::repo::TenantRepo;
use crate::domain::user_group::audit::{self, GroupAuditEvent};
use crate::domain::user_group::grants::{GrantAuthority, StoredGrantMode, report_other_mode};
use crate::domain::user_group::replay::{RequestIdentity, Written, group_path};
use crate::domain::user_group::service::{pep, require_active_tenant};

/// The deletion of user groups. It works also in a deployment that does not use
/// the user groups of AM any more.
#[domain_model]
pub struct UserGroupDeletionService {
    tenants: Arc<dyn TenantRepo>,
    deletions: Arc<dyn GroupDeletionRepo>,
    grants: Arc<dyn GrantAuthority>,
    enforcer: PolicyEnforcer,
}

impl UserGroupDeletionService {
    #[must_use]
    pub fn new(
        tenants: Arc<dyn TenantRepo>,
        deletions: Arc<dyn GroupDeletionRepo>,
        grants: Arc<dyn GrantAuthority>,
        enforcer: PolicyEnforcer,
    ) -> Self {
        Self {
            tenants,
            deletions,
            grants,
            enforcer,
        }
    }

    /// Delete a group that still has `expected_version`, unless something
    /// depends on it. The result has the outcome `Deleted`, or none yet: then
    /// the sweep goes on with the deletion.
    ///
    /// Once the deletion is stored, only a blocker is an error. Whatever else
    /// goes wrong leaves it unfinished, and so does the end of
    /// [`REQUEST_LIMIT`].
    ///
    /// # Errors
    ///
    /// * [`DomainError::CrossTenantDenied`] when the policy refuses.
    /// * [`DomainError::NotFound`] when the tenant is absent or outside the
    ///   caller's scope.
    /// * [`DomainError::Validation`] when the tenant is not active or the
    ///   idempotency key is not valid.
    /// * [`DomainError::UserGroupConflict`] with `USER_GROUP_HAS_ASSIGNMENTS`
    ///   when the group has a role or a reservation for one. It is active again
    ///   and has a new version.
    /// * The errors of [`GroupDeletionRepo::begin`].
    pub async fn delete(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        expected_version: i64,
        options: UserGroupWriteOptions,
    ) -> Result<Written<GroupDeletion>, DomainError> {
        let until = Instant::now() + REQUEST_LIMIT;
        let (begun, replay) = self
            .begin(ctx, tenant_id, group_id, expected_version, options)
            .await
            .inspect_err(|err| {
                GroupAuditEvent::new(ctx, audit::DELETE, tenant_id, Some(group_id))
                    .refused(err)
                    .log();
            })?;
        let deletion = match begun {
            Written::Replayed(answer) => return Ok(Written::Replayed(answer)),
            Written::Fresh(Begun::Running(deletion)) => return Ok(Written::Fresh(deletion)),
            Written::Fresh(Begun::Started(deletion)) => deletion,
        };
        let attempt = self.finish(&deletion, replay.as_ref());
        let attempt = tokio::time::timeout_at(until, attempt).await;
        let attempt = attempt.unwrap_or_else(|_elapsed| {
            // Its last transaction can still commit. Then the address tells it.
            Err(DomainError::service_unavailable(
                "the request has reached its time limit",
            ))
        });
        match attempt {
            Ok(Attempt::Ended {
                outcome: DeletionOutcome::Blocked,
                ..
            }) => return Err(has_assignments(group_id)),
            Ok(Attempt::Ended { outcome, .. }) => {
                return Ok(Written::Fresh(GroupDeletion {
                    outcome: Some(outcome),
                    ..deletion
                }));
            }
            Ok(Attempt::OtherMode(stored)) => self.report_other_mode(stored, tenant_id),
            Err(err) => report_unfinished(&deletion, &err),
        }
        Ok(Written::Fresh(deletion))
    }

    /// Store the deletion, or find the one that is running.
    async fn begin(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        expected_version: i64,
        options: UserGroupWriteOptions,
    ) -> Result<(Written<Begun>, Option<RequestIdentity>), DomainError> {
        let scope = self.enter(ctx, tenant_id, Some(group_id)).await?;
        let target = group_path(tenant_id, group_id);
        let replay = options
            .idempotency_key
            .map(|key| {
                let version = Some(expected_version);
                RequestIdentity::new(ctx.into(), "DELETE", target, key, &(), version)
            })
            .transpose()?;
        let request = DeletionRequest {
            tenant_id,
            group_id,
            expected_version,
            actor: ctx.into(),
            correlation_id: toolkit::api::current_request_id(),
            replay,
        };
        let begun = self.deletions.begin(&scope, &request).await?;
        Ok((begun, request.replay))
    }

    /// Ask the grant authority whether the group can go, and end the deletion.
    /// The request and the sweep both come here. `replay` is the request, if it
    /// has a key and waits for the outcome.
    ///
    /// No transaction is open while the authority is asked, and no connection
    /// is held.
    ///
    /// # Errors
    ///
    /// Nothing is decided, as with [`Attempt::OtherMode`], and the deletion can
    /// be tried again. An authority that does not answer is an error too: it
    /// has not said that the group can go.
    pub(crate) async fn finish(
        &self,
        deletion: &GroupDeletion,
        replay: Option<&RequestIdentity>,
    ) -> Result<Attempt, DomainError> {
        let GroupDeletion {
            operation_id,
            tenant_id,
            group_id,
            ..
        } = *deletion;
        let scope = AccessScope::for_tenant(tenant_id);
        let stored = self
            .deletions
            .find(&scope, tenant_id, operation_id)
            .await?
            .and_then(|stored| stored.outcome);
        let blocked = match stored {
            // Somebody else was faster, and there is nothing to ask any more.
            // The request still has to put its stored answer right.
            Some(outcome) => outcome == DeletionOutcome::Blocked,
            None => self.grants.blocks_deletion(tenant_id, group_id).await?,
        };
        let mode = self.grants.mode();
        self.deletions.end(deletion, blocked, mode, replay).await
    }

    /// Log both modes after an [`Attempt::OtherMode`].
    pub(crate) fn report_other_mode(&self, stored: Option<StoredGrantMode>, tenant_id: Uuid) {
        report_other_mode(self.grants.mode(), stored, tenant_id);
    }

    /// How a deletion stands, also when the group is gone.
    ///
    /// # Errors
    ///
    /// * [`DomainError::CrossTenantDenied`], [`DomainError::NotFound`] and
    ///   [`DomainError::Validation`] as on [`Self::delete`].
    /// * [`DomainError::UserGroupNotFound`] when the caller may not delete the
    ///   group, the deletion was over more than 24 hours ago, or there is none
    ///   with this id in the tenant. The error does not tell which.
    pub async fn get(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        operation_id: Uuid,
    ) -> Result<GroupDeletion, DomainError> {
        let scope = self.enter(ctx, tenant_id, None).await?;
        self.deletions
            .find(&scope, tenant_id, operation_id)
            .await?
            .ok_or_else(|| DomainError::UserGroupNotFound {
                detail: format!("user group deletion {operation_id} not found"),
                resource: operation_id.to_string(),
            })
    }

    /// Authorize the caller to delete groups and resolve the tenant. Returns
    /// the scope that the repository applies to the group. `group_id` is `None`
    /// when the request does not name the group.
    async fn enter(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Option<Uuid>,
    ) -> Result<AccessScope, DomainError> {
        let scope = crate::domain::authz::authz_scope(
            &self.enforcer,
            ctx,
            &pep::USER_GROUP,
            pep::actions::DELETE,
            tenant_id,
            group_id,
            |request| request,
        )
        .await?;
        require_active_tenant(&*self.tenants, &scope, tenant_id).await?;
        Ok(scope)
    }
}

/// Log why the deletion is not over. The request and the sweep both come here.
///
/// An internal error is no authority and no database that is down: the stored
/// data contradict each other, and every later attempt meets it again. So it is
/// an error, and its diagnostic is in the log, which no client sees.
pub(super) fn report_unfinished(deletion: &GroupDeletion, err: &DomainError) {
    let GroupDeletion {
        operation_id,
        tenant_id,
        group_id,
        ..
    } = deletion;
    let reason = err.for_log();
    if matches!(err, DomainError::Internal { .. }) {
        tracing::error!(
            target: "am.lifecycle",
            %tenant_id,
            %group_id,
            %operation_id,
            error = %reason,
            "the deletion of a user group cannot be finished; the sweep tries again, but it will \
             fail until somebody has repaired the cause"
        );
    } else {
        tracing::warn!(
            target: "am.lifecycle",
            %tenant_id,
            %group_id,
            %operation_id,
            error = %reason,
            "the deletion of a user group could not be finished now; the sweep tries again"
        );
    }
}

/// The caller may not be allowed to see the role, so the text names none.
fn has_assignments(group_id: Uuid) -> DomainError {
    DomainError::UserGroupConflict {
        reason: reason::aborted::USER_GROUP_HAS_ASSIGNMENTS,
        detail: format!(
            "a role is assigned to user group {group_id}, or is about to be. The group was not \
             deleted. It is active again and has a new version"
        ),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "service_tests.rs"]
mod service_tests;
