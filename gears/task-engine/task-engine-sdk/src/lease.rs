//! Claims and leases.

use std::time::Duration;

use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::error::TaskEngineError;
use crate::models::Task;
use crate::wait::WaitConditionInfo;

/// The name of a task domain. A task never changes its domain.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DomainId(pub String);

impl DomainId {
    /// The name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for DomainId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// A request for work.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimRequest {
    /// GTS identifiers of the queues to claim from. All must be in one domain.
    pub queues: Vec<String>,
    /// The most tasks wanted.
    pub max_tasks: u32,
    /// How long to wait for work (long-poll).
    pub wait: Duration,
    /// The name of this worker process; with the subject it is the worker identity.
    pub worker_id: String,
    /// The domain to claim in; `None` when the queues are in one domain.
    pub domain: Option<DomainId>,
    /// The session of this worker process; `None` opens a new session.
    pub session_id: Option<Uuid>,
}

/// The right of one worker to run one task for a limited time.
///
/// Every worker call takes the lease, so the token cannot be left out. The
/// lease does not implement `Clone`: there is one holder.
///
/// `Debug` does not print the token: whoever has it can write to the task.
/// So it is safe to print a lease, and every type that holds one ([`Claim`],
/// [`Claimed`], [`Registered`], [`LeaseReturned`]).
#[allow(
    clippy::struct_field_names,
    reason = "`lease_token` and `lease_epoch` are the names of the contract"
)]
pub struct Lease {
    /// The task.
    pub task_id: Uuid,
    /// The domain of the task; the SDK sends every worker call there.
    pub domain: DomainId,
    /// The worker session that keeps this lease alive.
    pub session_id: Uuid,
    /// The fence for writes to the engine. Never log it.
    pub lease_token: Uuid,
    /// The fence for systems outside the engine. Never decreases.
    pub lease_epoch: i64,
    /// The number of this claim.
    pub attempt: u32,
    /// Until when the lease lives without another heartbeat.
    pub deadline: OffsetDateTime,
    /// Cancelled when the lease is lost. Handlers stop on it.
    pub lost: CancellationToken,
}

/// What `Debug` prints in the place of a lease token.
pub(crate) const REDACTED: &str = "[redacted]";

impl std::fmt::Debug for Lease {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lease")
            .field("task_id", &self.task_id)
            .field("domain", &self.domain)
            .field("session_id", &self.session_id)
            .field("lease_token", &format_args!("{REDACTED}"))
            .field("lease_epoch", &self.lease_epoch)
            .field("attempt", &self.attempt)
            .field("deadline", &self.deadline)
            .field("lost", &self.lost.is_cancelled())
            .finish()
    }
}

impl Lease {
    /// `true` once the lease is lost.
    #[must_use]
    pub fn is_lost(&self) -> bool {
        self.lost.is_cancelled()
    }
}

/// One claimed task.
#[derive(Debug)]
pub struct Claim {
    /// The task, with its input and context.
    pub task: Task,
    /// The lease on it.
    pub lease: Lease,
    /// The wait conditions that resumed the task, with their data.
    pub resolved_waits: Vec<WaitConditionInfo>,
}

/// The answer of a claim.
#[derive(Debug)]
pub struct Claimed {
    /// The worker session of the claimed tasks; send it with the next
    /// claim and with heartbeats. `None` when nothing was claimed: a worker
    /// that holds no task has no session, and one that holds tasks keeps
    /// the session it has.
    pub session_id: Option<Uuid>,
    /// The domain the tasks are in.
    pub domain: DomainId,
    /// How often the engine wants a heartbeat of the session: a third of
    /// its lease, and at least one second. A worker beats at least that
    /// often. `None` when nothing was claimed. A later claim can make it
    /// shorter, never longer.
    pub heartbeat_interval: Option<Duration>,
    /// The claimed tasks; empty when no work arrived in time.
    pub claims: Vec<Claim>,
    /// When nothing was claimed and the engine did not let the claim wait:
    /// how long to wait before the next claim.
    pub retry_after: Option<std::time::Duration>,
}

/// A request to register work that already runs (a task type with the
/// trait `registered`). The engine creates the task, gives its lease to
/// the caller and starts it, in one step.
#[derive(Debug, Clone, PartialEq)]
pub struct RegisterRequest {
    /// The task. `idempotency_key` is required; `run_after` is not allowed.
    pub task: crate::models::NewTask,
    /// The name of this worker process; with the subject it is the worker
    /// identity.
    pub worker_id: String,
    /// The lease the caller wants, inside the limits of the task type;
    /// `None` takes the lease of the type.
    pub lease: Option<Duration>,
}

/// The answer of a register call.
#[derive(Debug)]
pub struct Registered {
    /// The task.
    pub task: Task,
    /// The lease on it, in a worker session that holds this task only:
    /// send `lease.session_id` with heartbeats. `None` when the call
    /// repeated an earlier one and the task has finished, or its lease is
    /// lost.
    pub lease: Option<Lease>,
    /// `true` when an earlier call with the same idempotency key made the
    /// task.
    pub replayed: bool,
}

/// The error of a call that takes the lease by value.
///
/// Such a call ends the lease only when it succeeds. When it fails and the
/// lease is still valid, the lease comes back in `lease`, and the handler can
/// go on. `lease` is `None` when the error ended the lease.
#[derive(Debug)]
pub struct LeaseReturned {
    /// The lease, if it is still valid.
    pub lease: Option<Lease>,
    /// What went wrong.
    pub error: TaskEngineError,
}

impl std::fmt::Display for LeaseReturned {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.error)
    }
}

impl std::error::Error for LeaseReturned {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}
