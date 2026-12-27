//! `UserGroupDeletionService`: delete a user group, and tell how a deletion
//! stands. See the module docs of [`crate::domain::user_group::deletion`].
//!
//! A deletion that is refused before it starts leaves one audit line here. The
//! line of a deletion that ended, blocked or not, comes from the outbox, see
//! [`crate::domain::user_group::audit`].

use std::sync::Arc;

use account_management_sdk::UserGroupWriteOptions;
use authz_resolver_sdk::PolicyEnforcer;
use tokio::time::{Instant, timeout_at};
use toolkit_macros::domain_model;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use super::model::{
    Attempt, Begun, DeletionOutcome, DeletionRequest, DeletionResult, GroupDeletion, REQUEST_LIMIT,
};
use super::repo::GroupDeletionRepo;
use crate::domain::error::{DomainError, UserGroupConflictReason};
use crate::domain::tenant::repo::TenantRepo;
use crate::domain::user_group::audit::{GroupAuditEvent, Operation};
use crate::domain::user_group::grants::{GrantAuthority, StoredGrantMode, report_other_mode};
use crate::domain::user_group::replay::{KeyedOperation, RequestIdentity, Written, name_the_key};
use crate::domain::user_group::service::{enter, pep};
use crate::domain::util::correlation::correlation_id;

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
    /// depends on it.
    ///
    /// Once the deletion is stored, only a blocker is an error. Whatever else
    /// goes wrong leaves it unfinished, and so does the end of
    /// [`REQUEST_LIMIT`]. The limit counts from the call.
    ///
    /// # Errors
    ///
    /// * [`DomainError::CrossTenantDenied`] when the policy refuses.
    /// * [`DomainError::NotFound`] when the tenant is absent or outside the
    ///   caller's scope.
    /// * [`DomainError::TenantNotActive`] when the tenant is not active.
    /// * [`DomainError::Validation`] when the idempotency key is not valid.
    /// * [`DomainError::UserGroupConflict`] with `USER_GROUP_HAS_ASSIGNMENTS`
    ///   when the group has a role or a reservation for one. It is active again
    ///   and has a new version.
    /// * [`DomainError::ServiceUnavailable`] when the time is over before the
    ///   deletion is stored. It is [`DomainError::outcome_unknown`] if the store
    ///   was asked already: it goes on without the request, and if the deletion was
    ///   stored, the sweep ends it.
    /// * The errors of [`GroupDeletionRepo::begin`].
    pub async fn delete(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        expected_version: i64,
        options: UserGroupWriteOptions,
    ) -> Result<Written<DeletionResult>, DomainError> {
        let until = Instant::now() + REQUEST_LIMIT;
        let (begun, replay) = self
            .begin(ctx, tenant_id, group_id, expected_version, options, until)
            .await
            .inspect_err(|err| {
                GroupAuditEvent::new(ctx, Operation::DeleteGroup, tenant_id, Some(group_id))
                    .refused(err)
                    .log();
            })
            .map_err(name_the_key)?;
        let unfinished = |deletion: &GroupDeletion| {
            let operation_id = deletion.operation_id;
            Ok(Written::Fresh(DeletionResult::Unfinished { operation_id }))
        };
        let deletion = match begun {
            Begun::Repeated(result) => return Ok(Written::Replayed(result)),
            Begun::Running(deletion) => return unfinished(&deletion),
            Begun::Started(deletion) => deletion,
        };
        let attempt = self.finish(&deletion, replay.as_ref());
        let attempt = timeout_at(until, attempt).await;
        let attempt = attempt.unwrap_or_else(|_elapsed| {
            // Its last transaction can still commit. Then the address tells it.
            Err(DomainError::service_unavailable(
                "the request has reached its time limit",
            ))
        });
        match attempt {
            Ok(Attempt::Ended { outcome, .. }) => {
                let operation_id = deletion.operation_id;
                return match outcome {
                    DeletionOutcome::Blocked => Err(has_assignments(group_id)),
                    DeletionOutcome::Deleted => {
                        Ok(Written::Fresh(DeletionResult::Deleted { operation_id }))
                    }
                };
            }
            Ok(Attempt::OtherMode(stored)) => self.report_other_mode(stored, tenant_id),
            Err(err) => report_unfinished(&deletion, &err),
        }
        unfinished(&deletion)
    }

    /// Store the deletion, or find the one that is running, before `until`.
    async fn begin(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Uuid,
        expected_version: i64,
        options: UserGroupWriteOptions,
        until: Instant,
    ) -> Result<(Begun, Option<RequestIdentity>), DomainError> {
        let entered = timeout_at(until, self.enter(ctx, tenant_id, Some(group_id))).await;
        let scope = entered.unwrap_or_else(|_elapsed| {
            Err(DomainError::service_unavailable(
                "the request has reached its time limit; nothing was changed",
            ))
        })?;
        let replay = options
            .idempotency_key
            .map(|key| {
                let operation = KeyedOperation::DeleteGroup(group_id);
                RequestIdentity::new(ctx.into(), operation, key, &(), Some(expected_version))
            })
            .transpose()?;
        let request = DeletionRequest {
            tenant_id,
            group_id,
            expected_version,
            actor: ctx.into(),
            correlation_id: correlation_id(),
            replay,
        };
        let begun = timeout_at(until, self.deletions.begin(&scope, &request)).await;
        // Its transaction goes on without the request.
        let begun = begun.unwrap_or_else(|_elapsed| Err(DomainError::outcome_unknown()))?;
        Ok((begun, request.replay))
    }

    /// Ask the grant authority whether the group can go, and end the deletion.
    /// The request and the sweep both come here. `replay` is the request, if it
    /// has a key and waits for the outcome.
    ///
    /// No transaction is open while the authority is asked, and no connection
    /// is held.
    ///
    /// NOT cancel-safe: when this is dropped while [`GroupDeletionRepo::end`] runs,
    /// the transaction goes on without it and can still commit. Then only the stored
    /// deletion says what became of it. Both callers drop this at their time limit,
    /// and take that for a deletion that is not over.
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
        let outcome = match stored {
            // Somebody else was faster, and there is nothing to ask any more.
            // The request still has to put its stored answer right.
            Some(outcome) => outcome,
            None => {
                if self.grants.blocks_deletion(tenant_id, group_id).await? {
                    DeletionOutcome::Blocked
                } else {
                    DeletionOutcome::Deleted
                }
            }
        };
        let mode = self.grants.mode();
        self.deletions.end(deletion, outcome, mode, replay).await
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
    ///   [`DomainError::TenantNotActive`] as on [`Self::delete`].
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

    /// See [`enter`]. Whoever may delete a group may also see how its deletion stands.
    async fn enter(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        group_id: Option<Uuid>,
    ) -> Result<AccessScope, DomainError> {
        let (enforcer, tenants) = (&self.enforcer, &*self.tenants);
        let (resource, action) = (&pep::USER_GROUP, pep::actions::DELETE);
        enter(
            enforcer, tenants, ctx, resource, action, tenant_id, group_id,
        )
        .await
    }
}

/// Log why the deletion is not over. The request and the sweep both come here.
///
/// An authority or a database that gives no answer now can give one later. Every
/// other error is there again at each attempt, for example stored data that
/// contradict each other. So it is an error, and its diagnostic is in the log, which
/// no client sees.
pub(super) fn report_unfinished(deletion: &GroupDeletion, err: &DomainError) {
    let GroupDeletion {
        operation_id,
        tenant_id,
        group_id,
        ..
    } = deletion;
    let reason = err.for_log();
    if err.is_transient() {
        tracing::warn!(
            target: "am.lifecycle",
            %tenant_id,
            %group_id,
            %operation_id,
            error = %reason,
            "the deletion of a user group could not be finished now; the sweep tries again"
        );
    } else {
        tracing::error!(
            target: "am.lifecycle",
            %tenant_id,
            %group_id,
            %operation_id,
            error = %reason,
            "the deletion of a user group cannot be finished; the sweep tries again, but it will \
             fail until somebody has repaired the cause"
        );
    }
}

/// The caller may not be allowed to see the role, so the text names none.
fn has_assignments(group_id: Uuid) -> DomainError {
    DomainError::UserGroupConflict {
        reason: UserGroupConflictReason::HasAssignments,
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
