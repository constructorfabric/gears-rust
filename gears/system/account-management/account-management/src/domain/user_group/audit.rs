//! Audit of the requests that change user groups. Each of them leaves one
//! line on the `am.events` log target, and the deletion of a user leaves one
//! for each group that the user was in:
//!
//! * A change is recorded as a [`GroupAuditEvent`] that the repository commits
//!   together with the change. The outbox writes the line afterwards, at
//!   least once.
//! * The deletion of a group has its line when it ends, also when the group
//!   stays because it has a role. There is none for each member.
//! * A refused or failed request has no change to be committed with, so its
//!   line is written at once.
//! * A repeated request and a request that changes nothing leave no line.
//!
//! An event carries ids only. The name of a group is not part of it.

use std::borrow::Cow;

use account_management_sdk::{field, precondition, reason};
use serde::{Deserialize, Serialize};
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::domain::error::DomainError;

/// Operation: create a user group.
pub const CREATE: &str = "user_group_create";
/// Operation: rename a user group.
pub const UPDATE: &str = "user_group_update";
/// Operation: delete a user group.
pub const DELETE: &str = "user_group_delete";
/// Operation: add a user to a user group.
pub const ADD_MEMBER: &str = "member_added";
/// Operation: remove a user from a user group.
pub const REMOVE_MEMBER: &str = "member_removed";

/// Outcome: the change was committed.
const OK: &str = "ok";
/// Outcome: a rule or the policy refused the request.
const DENIED: &str = "denied";
/// Outcome: AM could not carry the request out.
const FAILED: &str = "failed";

/// The `actor` of a line that no caller stands behind.
const SYSTEM: &str = "system";

/// Whether AM gives this reason itself, in an answer, in an audit line or as a
/// guard of Resource Group. A grant authority must not give it: the answer and
/// the line would then say that something else has happened.
#[must_use]
pub fn is_own_reason(reason: &str) -> bool {
    use account_management_sdk::reason::{aborted, permission};
    matches!(
        reason,
        permission::CROSS_TENANT_DENIED
            | permission::REFUSED_BY_GRANT_AUTHORITY
            | permission::NATIVE_USER_GROUPS_ENABLED
            | aborted::METADATA_VERSION_MISMATCH
            | aborted::SERIALIZATION_CONFLICT
            | aborted::AMBIGUOUS_OUTCOME
            | aborted::GROUP_DELETING
            | aborted::USER_GROUP_HAS_ASSIGNMENTS
            | aborted::GROUP_NAME_TAKEN
            | aborted::GROUP_CHANGED
            | aborted::USER_DELETION_PENDING
            | aborted::IDEMPOTENCY_KEY_REUSED
            | precondition::TYPE_NOT_ALLOWED_TYPE
            | precondition::TENANT_DEPTH_EXCEEDED_TYPE
            | precondition::TENANT_HAS_CHILDREN_TYPE
            | precondition::TENANT_HAS_RESOURCES_TYPE
            | precondition::PRECONDITION_FAILED_TYPE
            | precondition::PRECONDITION_REQUIRED_TYPE
            | precondition::FEATURE_DISABLED_TYPE
            | precondition::USER_GROUPS_DISABLED_TYPE
            | precondition::INVALID_ACTOR_FOR_TRANSITION_TYPE
            | precondition::ALREADY_RESOLVED_TYPE
            | field::INVALID_TENANT_TYPE
            | field::VALIDATION
            | field::ROOT_TENANT_CANNOT_DELETE
            | field::ROOT_TENANT_CANNOT_CONVERT
            | field::ROOT_TENANT_CANNOT_CHANGE_STATUS
            | field::IDP_INVALID_INPUT
            | field::PASSWORD_POLICY
            | field::IDP_MANAGED_FIELD
            // Only in an audit line, see `GroupAuditEvent::refused`.
            | "TENANT_NOT_FOUND"
            | "USER_GROUP_NOT_FOUND"
            | "SERVICE_UNAVAILABLE"
            | "INTERNAL"
            | "USER_NOT_FOUND"
            | "MEMBERSHIP_QUOTA_EXCEEDED"
            | "REGISTRY_REFUSED_CALLER"
            | "IDP_UNAVAILABLE"
            | "UNSUPPORTED_OPERATION"
    )
}

/// The verified caller. The home tenant is not always the tenant of the group.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[allow(
    clippy::struct_field_names,
    reason = "the names of `SecurityContext` and of the other `am.events` lines"
)]
pub struct AuditActor {
    pub subject_id: Uuid,
    /// `None` when the credential of the caller does not say it.
    pub subject_type: Option<String>,
    pub subject_tenant_id: Uuid,
}

impl From<&SecurityContext> for AuditActor {
    fn from(ctx: &SecurityContext) -> Self {
        Self {
            subject_id: ctx.subject_id(),
            subject_type: ctx.subject_type().map(ToOwned::to_owned),
            subject_tenant_id: ctx.subject_tenant_id(),
        }
    }
}

/// One audited request. `S` is `String` for an event that comes back from the
/// outbox: another version of AM may have written it.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupAuditEvent<S = &'static str> {
    /// Lines with the same id describe the same event.
    pub event_id: Uuid,
    pub operation: S,
    pub outcome: S,
    /// Why the request was not carried out. A stable token, which can come
    /// from another gear.
    pub reason: Option<Cow<'static, str>>,
    /// `None` when AM acts on its own and not for a caller.
    pub actor: Option<AuditActor>,
    /// The tenant that the request names.
    pub tenant_id: Uuid,
    pub group_id: Option<Uuid>,
    /// The user whose membership changes.
    pub user_id: Option<Uuid>,
    /// The `x-request-id` of the request.
    pub correlation_id: Option<String>,
}

impl GroupAuditEvent {
    /// A successful `operation` of the caller in `tenant_id`.
    #[must_use]
    pub fn new(
        ctx: &SecurityContext,
        operation: &'static str,
        tenant_id: Uuid,
        group_id: Option<Uuid>,
    ) -> Self {
        Self {
            event_id: Uuid::new_v4(),
            operation,
            outcome: OK,
            reason: None,
            actor: Some(ctx.into()),
            tenant_id,
            group_id,
            user_id: None,
            correlation_id: toolkit::api::current_request_id(),
        }
    }

    /// The group is gone. `actor` and `correlation_id` are those of the request
    /// that asked for its deletion, also when that request got its answer long
    /// ago.
    #[must_use]
    pub fn group_deleted(
        actor: AuditActor,
        tenant_id: Uuid,
        group_id: Uuid,
        correlation_id: Option<String>,
    ) -> Self {
        Self {
            event_id: Uuid::new_v4(),
            operation: DELETE,
            outcome: OK,
            reason: None,
            actor: Some(actor),
            tenant_id,
            group_id: Some(group_id),
            user_id: None,
            correlation_id,
        }
    }

    /// The user left the group because it was deleted. `actor` has deleted the
    /// user. `None` when AM found out by itself that the user is gone.
    #[must_use]
    pub fn left_by_deletion(
        actor: Option<AuditActor>,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
    ) -> Self {
        Self {
            event_id: Uuid::new_v4(),
            operation: REMOVE_MEMBER,
            outcome: OK,
            reason: None,
            actor,
            tenant_id,
            group_id: Some(group_id),
            user_id: Some(user_id),
            correlation_id: toolkit::api::current_request_id(),
        }
    }

    /// The same request, about the membership of this user.
    #[must_use]
    pub fn with_user(self, user_id: Uuid) -> Self {
        Self {
            user_id: Some(user_id),
            ..self
        }
    }

    /// The same request, not carried out because of `err`. The text of the
    /// error stays out of the event, because it can contain input.
    #[must_use]
    pub fn refused(self, err: &DomainError) -> Self {
        let (outcome, reason) = match err {
            DomainError::CrossTenantDenied { .. } => {
                (DENIED, reason::permission::CROSS_TENANT_DENIED)
            }
            DomainError::NotFound { .. } => (DENIED, "TENANT_NOT_FOUND"),
            DomainError::UserGroupNotFound { .. } => (DENIED, "USER_GROUP_NOT_FOUND"),
            DomainError::Validation { .. } => (DENIED, field::VALIDATION),
            DomainError::UserGroupPreconditionFailed { .. } => {
                (DENIED, precondition::PRECONDITION_FAILED_TYPE)
            }
            DomainError::UserGroupPreconditionRequired { .. } => {
                (DENIED, precondition::PRECONDITION_REQUIRED_TYPE)
            }
            // Nobody refused it. The checks were out of date at the commit.
            DomainError::UserGroupConflict {
                reason: reason::aborted::GROUP_CHANGED,
                ..
            } => (FAILED, reason::aborted::GROUP_CHANGED),
            DomainError::UserGroupConflict { reason, .. } => (DENIED, *reason),
            DomainError::UserGroupGrantRefused { reason, .. } => {
                return self.denied(reason.clone());
            }
            DomainError::UserGroupsDisabled => (DENIED, precondition::USER_GROUPS_DISABLED_TYPE),
            DomainError::UserNotFound { .. } => (DENIED, "USER_NOT_FOUND"),
            DomainError::UserGroupMembershipQuotaExceeded { .. } => {
                (DENIED, "MEMBERSHIP_QUOTA_EXCEEDED")
            }
            // The registry did not accept the credential of the caller.
            DomainError::RegistryRefusedCaller(_) => (DENIED, "REGISTRY_REFUSED_CALLER"),
            DomainError::IdpUnavailable { .. } => (FAILED, "IDP_UNAVAILABLE"),
            // The identity provider cannot read a single user.
            DomainError::UnsupportedOperation { .. } => (FAILED, "UNSUPPORTED_OPERATION"),
            DomainError::Aborted { .. } => (FAILED, reason::aborted::SERIALIZATION_CONFLICT),
            DomainError::ServiceUnavailable { .. } => (FAILED, "SERVICE_UNAVAILABLE"),
            // Besides an internal error these are the errors that no operation
            // on user groups returns. There is no wildcard on purpose: whoever
            // adds an error decides here what an audit line says about it.
            DomainError::Internal { .. }
            | DomainError::InvalidTenantType { .. }
            | DomainError::MetadataValidation { .. }
            | DomainError::RootTenantCannotDelete
            | DomainError::RootTenantCannotConvert
            | DomainError::RootTenantCannotChangeStatus
            | DomainError::IdpInvalidInput { .. }
            | DomainError::IdpPasswordPolicy { .. }
            | DomainError::IdpFieldNotWritable { .. }
            | DomainError::ServiceAccountInvalidInput { .. }
            | DomainError::ServiceAccountAmbiguous { .. }
            | DomainError::ServiceAccountNotFound { .. }
            | DomainError::ConversionRequestNotFound { .. }
            | DomainError::MetadataEntryNotFound { .. }
            | DomainError::MetadataVersionMismatch { .. }
            | DomainError::AlreadyExists { .. }
            | DomainError::UserAlreadyExists { .. }
            | DomainError::TypeNotAllowed { .. }
            | DomainError::TenantDepthExceeded { .. }
            | DomainError::TenantHasChildren
            | DomainError::TenantHasResources { .. }
            | DomainError::PendingExists { .. }
            | DomainError::InvalidActorForTransition { .. }
            | DomainError::AlreadyResolved
            | DomainError::Conflict { .. }
            | DomainError::FeatureDisabled { .. }
            | DomainError::IntegrityCheckInProgress
            | DomainError::IntegrityCheckLeaseLost
            | DomainError::ServiceAccountQuotaExceeded { .. }
            | DomainError::RootBindingMismatch { .. } => (FAILED, "INTERNAL"),
        };
        Self {
            outcome,
            reason: Some(reason.into()),
            ..self
        }
    }

    /// The same request, refused for `reason`: before it became an operation, or
    /// because the group turned out to have a role when it was to be deleted.
    #[must_use]
    pub fn denied(self, reason: impl Into<Cow<'static, str>>) -> Self {
        Self {
            outcome: DENIED,
            reason: Some(reason.into()),
            ..self
        }
    }
}

impl<S: AsRef<str>> GroupAuditEvent<S> {
    /// Write the `am.events` line. The fields `subject_*` name the caller. An
    /// event without one has `actor="system"` in their place.
    pub fn log(&self) {
        let actor = self.actor.as_ref();
        tracing::info!(
            target: "am.events",
            event = self.operation.as_ref(),
            event_id = %self.event_id,
            outcome = self.outcome.as_ref(),
            reason = self.reason.as_deref(),
            actor = actor.is_none().then_some(SYSTEM),
            subject_id = actor.map(|actor| tracing::field::display(actor.subject_id)),
            subject_type = actor.and_then(|actor| actor.subject_type.as_deref()),
            subject_tenant_id = actor.map(|actor| tracing::field::display(actor.subject_tenant_id)),
            tenant_id = %self.tenant_id,
            group_id = self.group_id.map(tracing::field::display),
            user_id = self.user_id.map(tracing::field::display),
            correlation_id = self.correlation_id.as_deref(),
            "am user group request"
        );
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "audit_tests.rs"]
mod audit_tests;
