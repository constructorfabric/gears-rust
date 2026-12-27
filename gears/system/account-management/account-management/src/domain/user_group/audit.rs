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
//! * When the answer to the COMMIT of a change got lost, the request leaves such a
//!   line too, with the reason `OUTCOME_UNKNOWN`. If the change was made, its own
//!   line follows.
//! * A repeated request and a request that changes nothing leave no line.
//!
//! An event carries ids only. The name of a group is not part of it.

use std::borrow::Cow;

use account_management_sdk::{field, precondition, reason};
use serde::{Deserialize, Serialize};
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::domain::error::{DomainError, UnfinishedChange, UserGroupConflictReason};
use crate::domain::util::correlation::correlation_id;

/// What the request asks for.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    CreateGroup,
    RenameGroup,
    DeleteGroup,
    AddMember,
    RemoveMember,
}

impl Operation {
    /// The `event` of the line. Stored answers have it too.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CreateGroup => "user_group_create",
            Self::RenameGroup => "user_group_update",
            Self::DeleteGroup => "user_group_delete",
            Self::AddMember => "member_added",
            Self::RemoveMember => "member_removed",
        }
    }
}

/// What became of the request. The reasons are stable tokens.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The change was committed.
    Ok,
    /// A rule or the policy refused the request. The reason can come from another
    /// gear.
    Denied(Cow<'static, str>),
    /// AM could not carry the request out.
    Failed(&'static str),
}

/// The `actor` of a line that no caller stands behind.
const SYSTEM: &str = "system";

/// Whether AM gives this reason itself, in an answer, in an audit line or as a
/// guard of Resource Group. A grant authority must not give it: the answer and
/// the line would then say that something else has happened.
#[must_use]
pub fn is_own_reason(reason: &str) -> bool {
    use account_management_sdk::reason::{aborted, permission, unavailable};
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
            | unavailable::USER_DELETED_CLEANUP_PENDING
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
            | "TENANT_NOT_ACTIVE"
            | "USER_GROUP_NOT_FOUND"
            | "SERVICE_UNAVAILABLE"
            | "OUTCOME_UNKNOWN"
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

/// Who has asked for a deletion, and in which request. It is stored with the deletion
/// of a user, because the sweep can come to its end.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestedBy {
    pub actor: AuditActor,
    /// See [`correlation_id`].
    pub correlation_id: Option<String>,
}

impl From<&SecurityContext> for RequestedBy {
    /// The current request, made by the caller in `ctx`.
    fn from(ctx: &SecurityContext) -> Self {
        Self {
            actor: ctx.into(),
            correlation_id: correlation_id(),
        }
    }
}

/// One audited request.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupAuditEvent {
    /// Lines with the same id describe the same event.
    pub event_id: Uuid,
    pub operation: Operation,
    pub outcome: Outcome,
    /// `None` when AM acts on its own and not for a caller.
    pub actor: Option<AuditActor>,
    /// The tenant that the request names.
    pub tenant_id: Uuid,
    pub group_id: Option<Uuid>,
    /// The user whose membership changes.
    pub user_id: Option<Uuid>,
    /// See [`correlation_id`].
    pub correlation_id: Option<String>,
}

impl GroupAuditEvent {
    /// A successful `operation` of the caller in `tenant_id`.
    #[must_use]
    pub fn new(
        ctx: &SecurityContext,
        operation: Operation,
        tenant_id: Uuid,
        group_id: Option<Uuid>,
    ) -> Self {
        Self::requested_by(Some(ctx.into()), operation, tenant_id, group_id)
    }

    /// A successful `operation`, for whoever has asked for it. `None` when nobody
    /// knows who that was.
    #[must_use]
    pub fn requested_by(
        requested_by: Option<RequestedBy>,
        operation: Operation,
        tenant_id: Uuid,
        group_id: Option<Uuid>,
    ) -> Self {
        let (actor, correlation_id) = match requested_by {
            Some(by) => (Some(by.actor), by.correlation_id),
            None => (None, None),
        };
        Self {
            event_id: Uuid::new_v4(),
            operation,
            outcome: Outcome::Ok,
            actor,
            tenant_id,
            group_id,
            user_id: None,
            correlation_id,
        }
    }

    /// The group is gone. `requested_by` is who asked for its deletion, also when
    /// that request got its answer long ago.
    #[must_use]
    pub fn group_deleted(requested_by: RequestedBy, tenant_id: Uuid, group_id: Uuid) -> Self {
        let operation = Operation::DeleteGroup;
        Self::requested_by(Some(requested_by), operation, tenant_id, Some(group_id))
    }

    /// The user left the group because it was deleted. `requested_by` is who has
    /// deleted the user, also when that request got its answer long ago. `None` when
    /// nobody knows.
    #[must_use]
    pub fn left_by_deletion(
        requested_by: Option<RequestedBy>,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
    ) -> Self {
        let operation = Operation::RemoveMember;
        Self::requested_by(requested_by, operation, tenant_id, Some(group_id)).with_user(user_id)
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
        let denied = |reason: &'static str| Outcome::Denied(reason.into());
        let outcome = match err {
            DomainError::CrossTenantDenied { .. } => {
                denied(reason::permission::CROSS_TENANT_DENIED)
            }
            DomainError::NotFound { .. } => denied("TENANT_NOT_FOUND"),
            DomainError::UserGroupNotFound { .. } => denied("USER_GROUP_NOT_FOUND"),
            DomainError::Validation { .. } => denied(field::VALIDATION),
            DomainError::TenantNotActive { .. } => denied("TENANT_NOT_ACTIVE"),
            DomainError::UserGroupPreconditionFailed { .. } => {
                denied(precondition::PRECONDITION_FAILED_TYPE)
            }
            // Nobody refused it. The checks were out of date at the commit.
            DomainError::UserGroupConflict {
                reason: reason @ UserGroupConflictReason::GroupChanged,
                ..
            } => Outcome::Failed(reason.as_wire()),
            DomainError::UserGroupConflict { reason, .. } => denied(reason.as_wire()),
            DomainError::UserGroupGrantRefused { reason, .. } => {
                Outcome::Denied(reason.clone().into())
            }
            DomainError::UserGroupsDisabled => denied(precondition::USER_GROUPS_DISABLED_TYPE),
            DomainError::UserNotFound { .. } => denied("USER_NOT_FOUND"),
            DomainError::UserGroupMembershipQuotaExceeded { .. } => {
                denied("MEMBERSHIP_QUOTA_EXCEEDED")
            }
            // The registry did not accept the credential of the caller.
            DomainError::RegistryRefusedCaller(_) => denied("REGISTRY_REFUSED_CALLER"),
            DomainError::IdpUnavailable { .. } => Outcome::Failed("IDP_UNAVAILABLE"),
            // The identity provider cannot read a single user.
            DomainError::UnsupportedOperation { .. } => Outcome::Failed("UNSUPPORTED_OPERATION"),
            DomainError::Aborted { .. } => Outcome::Failed(reason::aborted::SERIALIZATION_CONFLICT),
            // If the change was made, an `ok` line follows from the outbox.
            DomainError::ServiceUnavailable { .. }
                if err.unfinished_change() == Some(UnfinishedChange::OutcomeUnknown) =>
            {
                Outcome::Failed("OUTCOME_UNKNOWN")
            }
            DomainError::ServiceUnavailable { .. } => Outcome::Failed("SERVICE_UNAVAILABLE"),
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
            | DomainError::UserCleanupPending { .. }
            | DomainError::RootBindingMismatch { .. } => Outcome::Failed("INTERNAL"),
        };
        Self { outcome, ..self }
    }

    /// The same request, refused for `reason`: before it became an operation, or
    /// because the group turned out to have a role when it was to be deleted.
    #[must_use]
    pub fn denied(self, reason: impl Into<Cow<'static, str>>) -> Self {
        Self {
            outcome: Outcome::Denied(reason.into()),
            ..self
        }
    }

    /// Write the line at once, for a request without a change that it could be
    /// committed with.
    pub fn log(self) {
        AuditLine::from(self).log();
    }
}

/// The line of an event, as the outbox stores it. All tokens are plain text: another
/// version of AM may have written it.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditLine {
    pub event_id: Uuid,
    pub operation: String,
    pub outcome: String,
    /// Why the request was not carried out.
    pub reason: Option<String>,
    pub actor: Option<AuditActor>,
    pub tenant_id: Uuid,
    pub group_id: Option<Uuid>,
    pub user_id: Option<Uuid>,
    pub correlation_id: Option<String>,
}

impl From<GroupAuditEvent> for AuditLine {
    fn from(event: GroupAuditEvent) -> Self {
        let (outcome, reason) = match event.outcome {
            Outcome::Ok => ("ok", None),
            Outcome::Denied(reason) => ("denied", Some(reason.into_owned())),
            Outcome::Failed(reason) => ("failed", Some(reason.to_owned())),
        };
        Self {
            event_id: event.event_id,
            operation: event.operation.as_str().to_owned(),
            outcome: outcome.to_owned(),
            reason,
            actor: event.actor,
            tenant_id: event.tenant_id,
            group_id: event.group_id,
            user_id: event.user_id,
            correlation_id: event.correlation_id,
        }
    }
}

impl AuditLine {
    /// Write the `am.events` line. The fields `subject_*` name the caller. An
    /// event without one has `actor="system"` in their place.
    pub fn log(&self) {
        let actor = self.actor.as_ref();
        tracing::info!(
            target: "am.events",
            event = self.operation,
            event_id = %self.event_id,
            outcome = self.outcome,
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
