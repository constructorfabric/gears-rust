//! The error type and the engine's reason codes.
//!
//! The Task Engine defines no error types of its own. Every method returns the
//! platform [`CanonicalError`]; the engine narrows the cause with a reason code
//! inside the error context.

use toolkit_canonical_errors::{CanonicalError, InvalidArgument, resource_error};

/// Builder of canonical errors about a task.
///
/// The gear and the REST client use it, so both name the same resource type.
#[resource_error(gts_id!("cf.core.tasks.task.v1~"))]
pub struct TaskResource;

/// Builder of canonical errors about a queue.
#[resource_error(gts_id!("cf.core.tasks.queue.v1~"))]
pub struct QueueResource;

/// The error of every [`crate::TaskEngineApi`] method.
pub type TaskEngineError = CanonicalError;

/// Defines [`Reason`] with its wire names.
macro_rules! reasons {
    ( $( $(#[$meta:meta])* $variant:ident => $wire:literal, )+ ) => {
        /// A reason code of the Task Engine (`context.reason`).
        ///
        /// New codes may be added in a minor version.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[non_exhaustive]
        pub enum Reason {
            $( $(#[$meta])* $variant, )+
        }

        impl Reason {
            /// Every reason code.
            pub const ALL: &'static [Self] = &[ $( Self::$variant, )+ ];

            /// The stable wire value, for example `"LEASE_LOST"`.
            #[must_use]
            pub const fn as_str(self) -> &'static str {
                match self { $( Self::$variant => $wire, )+ }
            }

            /// Decodes a wire value; `None` for a value that is not known.
            #[must_use]
            pub fn parse(value: &str) -> Option<Self> {
                match value {
                    $( $wire => Some(Self::$variant), )+
                    _ => None,
                }
            }
        }
    };
}

reasons! {
    /// `aborted`: the lease token is stale. Final: stop the work, never retry.
    LeaseLost => "LEASE_LOST",
    /// `aborted`: two writes raced. Read again and retry.
    ConcurrentModification => "CONCURRENT_MODIFICATION",
    /// `permission_denied`: the worker's access no longer covers the task; the
    /// engine gave the task back to the queue. The lease is over.
    ClaimRevoked => "CLAIM_REVOKED",
    /// `permission_denied`: the caller may configure queues, and only a
    /// subject of an operator tenant of the deployment may hold or release
    /// one.
    OperatorTenantRequired => "OPERATOR_TENANT_REQUIRED",
    /// `permission_denied`: the task type needs a license the tenant does not have.
    LicenseFeatureRequired => "LICENSE_FEATURE_REQUIRED",
    /// `invalid_argument`: the field or route belongs to a later phase.
    FeatureNotAvailable => "FEATURE_NOT_AVAILABLE",
    /// `invalid_argument`: the claim names a domain the queues are not in.
    TaskDomainMismatch => "TASK_DOMAIN_MISMATCH",
    /// `failed_precondition`: the creator checks of the task are too old.
    AuthorityExpired => "AUTHORITY_EXPIRED",
    /// `failed_precondition`: the wait condition timed out or was cancelled.
    ConditionClosed => "CONDITION_CLOSED",
    /// `failed_precondition`: a child of the task is not terminal yet.
    ChildrenPending => "CHILDREN_PENDING",
    /// `failed_precondition`: the order value is older than the stored one.
    StaleOrder => "STALE_ORDER",
    /// `failed_precondition`: the task is not in a state that allows the call.
    InvalidState => "INVALID_STATE",
    /// `already_exists`: the wait condition already has another answer.
    AlreadyResolved => "ALREADY_RESOLVED",
    /// `resource_exhausted`: a queue, tenant or deferred depth limit is full.
    QueueDepthLimit => "QUEUE_DEPTH_LIMIT",
    /// `resource_exhausted`: the claim found only tasks blocked by a concurrency limit.
    ConcurrencyLimit => "CONCURRENCY_LIMIT",
    /// Reported by the SDK: the handler ended without an outcome.
    HandlerDropped => "HANDLER_DROPPED",
    /// Reported by the SDK: the handler missed its touch interval.
    HandlerStuck => "HANDLER_STUCK",
}

impl Reason {
    /// Reads the reason code of an error, if it carries one the SDK knows.
    ///
    /// The code is taken from the place the category keeps it: the `reason` of
    /// `aborted` and `permission_denied`, the type of the first precondition
    /// violation, the reason of the first field violation, and the subject of
    /// the first quota violation.
    #[must_use]
    pub fn of(error: &CanonicalError) -> Option<Self> {
        match error {
            CanonicalError::Aborted { ctx, .. } => Self::parse(&ctx.reason),
            CanonicalError::PermissionDenied { ctx, .. } => Self::parse(&ctx.reason),
            CanonicalError::FailedPrecondition { ctx, .. } => {
                ctx.violations.first().and_then(|v| Self::parse(&v.type_))
            }
            CanonicalError::ResourceExhausted { ctx, .. } => {
                ctx.violations.first().and_then(|v| Self::parse(&v.subject))
            }
            CanonicalError::InvalidArgument { ctx, .. } => match ctx {
                InvalidArgument::FieldViolations { field_violations } => field_violations
                    .first()
                    .and_then(|v| Self::parse(&v.reason)),
                InvalidArgument::Format { .. } | InvalidArgument::Constraint { .. } => None,
            },
            _ => None,
        }
    }

    /// `true` if a caller must not send the same request again.
    ///
    /// `LEASE_LOST` and `CLAIM_REVOKED` end the lease: the worker stops the
    /// work. A generic retry layer must check this before it retries a `409`.
    #[must_use]
    pub const fn ends_lease(self) -> bool {
        matches!(self, Self::LeaseLost | Self::ClaimRevoked)
    }
}

impl std::fmt::Display for Reason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}
