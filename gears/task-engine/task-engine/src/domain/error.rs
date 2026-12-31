//! Errors of the domain layer and their place in the public contract.

use task_engine_sdk::{QueueResource, Reason, TaskEngineError, TaskResource};
use toolkit_canonical_errors::{CanonicalError, Http};
use toolkit_macros::domain_model;
use uuid::Uuid;

use crate::domain::authz::AuthzError;
use crate::domain::catalog::SettingError;

/// Reason codes of refusals that have no code in the SDK's closed list.
pub mod reason {
    /// The node works on as many requests as it may.
    pub const NODE_OVERLOADED: &str = "NODE_OVERLOADED";
    /// A value is malformed or outside its limits.
    pub const INVALID_VALUE: &str = "INVALID_VALUE";
    /// The task type does not exist or the caller cannot see it.
    pub const UNKNOWN_TASK_TYPE: &str = "UNKNOWN_TASK_TYPE";
    /// The queue does not exist.
    pub const UNKNOWN_QUEUE: &str = "UNKNOWN_QUEUE";
    /// The idempotency key was used before with another request.
    pub const IDEMPOTENCY_KEY_REUSED: &str = "IDEMPOTENCY_KEY_REUSED";
    /// A create without an idempotency key.
    pub const IDEMPOTENCY_KEY_REQUIRED: &str = "IDEMPOTENCY_KEY_REQUIRED";
    /// The payload is above the size limit.
    pub const PAYLOAD_TOO_LARGE: &str = "PAYLOAD_TOO_LARGE";
    /// The policy decision point refused.
    pub const ACCESS_DENIED: &str = "ACCESS_DENIED";
}

/// Which depth limit refused a task.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DepthDimension {
    /// Queued tasks of one tenant in one queue (exact counter).
    QueueTenant,
    /// Scheduled, blocked, waiting and paused tasks of one tenant (exact
    /// counter).
    TenantDeferred,
    /// Queued tasks of one queue, all tenants (sampled).
    Queue,
    /// Queued tasks of the whole engine (sampled).
    Engine,
}

impl DepthDimension {
    /// Stable name, used in errors and metrics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::QueueTenant => "queue_tenant",
            Self::TenantDeferred => "tenant_deferred",
            Self::Queue => "queue_global",
            Self::Engine => "domain_global",
        }
    }

    /// Stored code of the dimensions that have a counter row.
    #[must_use]
    pub const fn code(self) -> Option<i16> {
        match self {
            Self::QueueTenant => Some(1),
            Self::TenantDeferred => Some(2),
            Self::Queue | Self::Engine => None,
        }
    }
}

/// Why a call of the engine failed.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DomainError {
    /// A value of the request is refused. `field` names it.
    #[error("{field}: {problem}")]
    Invalid {
        /// The field or setting.
        field: String,
        /// What is wrong with it.
        problem: String,
        /// Reason code.
        reason: String,
    },
    /// A create without an idempotency key (`428`).
    #[error("an idempotency key is required")]
    IdempotencyKeyRequired,
    /// A payload above the size limit (`413`).
    #[error("the payload is {size} bytes, above the limit of {limit}")]
    PayloadTooLarge {
        /// The field that carries the payload.
        field: &'static str,
        /// Size in bytes of JSON.
        size: usize,
        /// The limit.
        limit: usize,
    },
    /// A request body above the size limit (`413`). Its whole size is not
    /// known: reading stops at the limit.
    #[error("the request body is above the limit of {limit} bytes")]
    BodyTooLarge {
        /// The limit.
        limit: usize,
    },
    /// The task does not exist, or the caller may not read it. The two are
    /// not told apart.
    #[error("no such task")]
    TaskNotFound(Uuid),
    /// The task has no such entry.
    #[error("no such entry")]
    EntryNotFound(Uuid),
    /// The queue does not exist.
    #[error("no such queue")]
    QueueNotFound(String),
    /// The caller may not do this.
    #[error("access denied")]
    Denied,
    /// The caller holds the queue action, and is of no operator tenant of
    /// the deployment (`queue_holds.operator_tenant_ids`): it may not hold
    /// or release a queue (`403`).
    #[error("only an operator tenant may hold or release a queue")]
    OperatorTenantRequired,
    /// A depth limit is reached (`429`).
    #[error("the depth limit {} is reached", dimension.as_str())]
    DepthLimit {
        /// The limit that refused.
        dimension: DepthDimension,
        /// When to try again, in seconds.
        retry_after_secs: u32,
    },
    /// The caller's lease on the task is over (`409`). Final: the worker
    /// stops the work.
    #[error("the lease is lost")]
    LeaseLost,
    /// The worker's access no longer covers the task; the engine gave the
    /// task back to the queue (`403`).
    #[error("the claim was revoked")]
    ClaimRevoked,
    /// Two writes raced (`409`). Read again and retry.
    #[error("the task was changed by another call")]
    ConcurrentModification,
    /// The creator checks of the task are too old to act on (`400`).
    #[error("the creator checks of the task have expired")]
    AuthorityExpired,
    /// The task is not in a state that allows the call (`400`).
    #[error("{0}")]
    InvalidState(String),
    /// The worker session expired, or belongs to another worker (`404`).
    #[error("no such worker session")]
    SessionNotFound(Uuid),
    /// Work exists, but a concurrency limit is reached (`429`).
    #[error("a concurrency limit is reached")]
    ConcurrencyLimit {
        /// When to try again, in seconds.
        retry_after_secs: u32,
    },
    /// The node works on as many requests as it may (`429`). Nothing was
    /// changed.
    #[error("the node is at its request limit")]
    Overloaded {
        /// When to try again, in seconds.
        retry_after_secs: u32,
    },
    /// A service the call needs did not answer (`503`). Nothing was changed.
    #[error("{0} is not available")]
    Unavailable(String),
    /// The worker session ended while a claim ran; the claim took nothing.
    /// The engine handles it itself and never answers with it.
    #[error("the worker session expired")]
    SessionExpired,
    /// The database rolled a transaction back because another transaction
    /// was in its way (a deadlock, a serialization failure, a busy
    /// `SQLite`). Nothing was changed. The engine runs such a transaction
    /// again by itself; a caller gets this only when that did not help
    /// (`503`), and may send the request again.
    #[error("the database is busy with other writes")]
    Contention,
    /// The database could not be reached: no connection was free in time,
    /// the connection was lost, or the database takes no statement now
    /// (`503`). It is no fault of the engine and none of the request.
    /// A read changed nothing. A write whose connection was lost while it
    /// was committed may or may not be stored: the caller sends the
    /// request again, and the answer to that says which.
    #[error("the database is not available")]
    DatabaseUnavailable,
    /// A failure of the engine itself.
    #[error("internal error: {0}")]
    Internal(String),
}

impl DomainError {
    /// A refused value with the general reason code.
    #[must_use]
    pub fn invalid(field: impl Into<String>, problem: impl Into<String>) -> Self {
        Self::invalid_with(field, problem, reason::INVALID_VALUE)
    }

    /// A refused value with a reason code.
    #[must_use]
    pub fn invalid_with(
        field: impl Into<String>,
        problem: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self::Invalid {
            field: field.into(),
            problem: problem.into(),
            reason: reason.into(),
        }
    }

    /// A feature of a later phase. The request is refused, never accepted
    /// and ignored.
    #[must_use]
    pub fn not_available(field: impl Into<String>, feature: &str) -> Self {
        Self::invalid_with(
            field,
            format!("{feature} is not available in this version"),
            Reason::FeatureNotAvailable.as_str(),
        )
    }
}

impl From<SettingError> for DomainError {
    fn from(error: SettingError) -> Self {
        Self::invalid(error.setting, error.problem)
    }
}

impl From<AuthzError> for DomainError {
    fn from(error: AuthzError) -> Self {
        match error {
            AuthzError::Denied => Self::Denied,
            AuthzError::Unavailable => Self::Unavailable("the authorization service".to_owned()),
            AuthzError::Failed => Self::Internal(
                "an answer of the authorization service could not be used".to_owned(),
            ),
        }
    }
}

impl From<DomainError> for TaskEngineError {
    fn from(error: DomainError) -> Self {
        match error {
            DomainError::Invalid {
                field,
                problem,
                reason,
            } => TaskResource::invalid_argument()
                .with_field_violation(field, problem, reason)
                .create(),
            DomainError::IdempotencyKeyRequired => TaskResource::invalid_argument()
                .with_field_violation(
                    "idempotency_key",
                    "a create request needs an idempotency key",
                    reason::IDEMPOTENCY_KEY_REQUIRED,
                )
                .with_override(Http::status_code(428))
                .create(),
            DomainError::PayloadTooLarge { field, size, limit } => TaskResource::invalid_argument()
                .with_field_violation(
                    field,
                    format!("the payload is {size} bytes, above the limit of {limit}"),
                    reason::PAYLOAD_TOO_LARGE,
                )
                .with_override(Http::status_code(413))
                .create(),
            DomainError::BodyTooLarge { limit } => TaskResource::invalid_argument()
                .with_field_violation(
                    "body",
                    format!("the request body is above the limit of {limit} bytes"),
                    reason::PAYLOAD_TOO_LARGE,
                )
                .with_override(Http::status_code(413))
                .create(),
            DomainError::TaskNotFound(id) => TaskResource::not_found("no such task")
                .with_resource(id.to_string())
                .create(),
            DomainError::EntryNotFound(id) => TaskResource::not_found("no such entry")
                .with_resource(id.to_string())
                .create(),
            DomainError::QueueNotFound(id) => QueueResource::not_found("no such queue")
                .with_resource(id)
                .create(),
            DomainError::Denied => TaskResource::permission_denied()
                .with_reason(reason::ACCESS_DENIED)
                .create(),
            DomainError::OperatorTenantRequired => QueueResource::permission_denied()
                .with_reason(Reason::OperatorTenantRequired.as_str())
                .create(),
            DomainError::DepthLimit {
                dimension,
                retry_after_secs,
            } => QueueResource::resource_exhausted("the queue depth limit is reached")
                .with_quota_violation(
                    Reason::QueueDepthLimit.as_str(),
                    format!("the limit {} is reached", dimension.as_str()),
                )
                .with_quota_violation_retry_after_seconds(u64::from(retry_after_secs))
                .create(),
            DomainError::LeaseLost => TaskResource::aborted("the lease on the task is lost")
                .with_reason(Reason::LeaseLost.as_str())
                .create(),
            DomainError::ClaimRevoked => TaskResource::permission_denied()
                .with_reason(Reason::ClaimRevoked.as_str())
                .create(),
            DomainError::ConcurrentModification => {
                TaskResource::aborted("the task was changed by another call")
                    .with_reason(Reason::ConcurrentModification.as_str())
                    .create()
            }
            DomainError::AuthorityExpired => TaskResource::failed_precondition()
                .with_precondition_violation(
                    "authority",
                    "the creator checks of the task have expired; its creator can retry it",
                    Reason::AuthorityExpired.as_str(),
                )
                .create(),
            DomainError::InvalidState(problem) => TaskResource::failed_precondition()
                .with_precondition_violation("state", problem, Reason::InvalidState.as_str())
                .create(),
            DomainError::SessionNotFound(id) => TaskResource::not_found("no such worker session")
                .with_resource(id.to_string())
                .create(),
            DomainError::ConcurrencyLimit { retry_after_secs } => {
                QueueResource::resource_exhausted("a concurrency limit is reached")
                    .with_quota_violation(
                        Reason::ConcurrencyLimit.as_str(),
                        "every ready task was passed over because a concurrency limit is reached",
                    )
                    .with_quota_violation_retry_after_seconds(u64::from(retry_after_secs))
                    .create()
            }
            DomainError::Overloaded { retry_after_secs } => {
                TaskResource::resource_exhausted("the node is at its request limit")
                    .with_quota_violation(
                        reason::NODE_OVERLOADED,
                        "too many requests are in work on this node; try again shortly",
                    )
                    .with_quota_violation_retry_after_seconds(u64::from(retry_after_secs))
                    .create()
            }
            DomainError::Unavailable(what) => CanonicalError::service_unavailable()
                .with_detail(format!("{what} is not available"))
                .create(),
            DomainError::SessionExpired => {
                CanonicalError::internal("the worker session expired").create()
            }
            DomainError::Contention => CanonicalError::service_unavailable()
                .with_detail("the database is busy with other writes; send the request again")
                .create(),
            DomainError::DatabaseUnavailable => CanonicalError::service_unavailable()
                .with_detail("the database is not available; send the request again")
                .create(),
            DomainError::Internal(detail) => {
                tracing::error!(%detail, "task-engine internal error");
                CanonicalError::internal("internal error").create()
            }
        }
    }
}

#[cfg(test)]
#[path = "error_tests.rs"]
mod error_tests;
