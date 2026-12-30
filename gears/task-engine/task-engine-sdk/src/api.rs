//! The client trait of the Task Engine.

use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::error::TaskEngineError;
use crate::lease::{
    ClaimRequest, Claimed, DomainId, Lease, LeaseReturned, RegisterRequest, Registered,
};
use crate::models::{
    CancelRequest, CreateTaskOutcome, HeartbeatOutcome, LookupRequest, NewEntry, NewTask,
    NotesUpdate, Page, PageRequest, Progress, QueueInfo, ReleaseRequest, SearchQuery, Task,
    TaskCount, TaskEntry, TaskError, TaskEvent, TaskLookup, TaskNotes, TaskResult,
};
use crate::wait::{WaitConditionInfo, WaitGroup};

/// The Task Engine API.
///
/// Get it from `ClientHub`: `hub.get::<dyn TaskEngineApi>()`. In process it is
/// the local client; when the engine runs as its own process it is the REST
/// client. A gear declares `#[toolkit::consumes(contract =
/// task_engine_sdk::TaskEngineApi, from = "task-engine")]` and the framework
/// puts the right one into the hub. Both run the same checks: every call is authenticated by its
/// [`SecurityContext`], authorized by the PDP for one action, and limited to
/// the caller's tenant scope.
///
/// Worker calls take the [`Lease`], so the lease token cannot be left out. A
/// call with a stale lease fails with reason `LEASE_LOST`; the worker stops
/// the work and never retries the call.
#[toolkit_contract::contract(gear = "task-engine", version = "v1")]
pub trait TaskEngineApi: Send + Sync {
    // ----------------------------------------------------------------- producers

    /// Creates a task (action `create`; `expedite` too for a `critical` task).
    ///
    /// The same idempotency key with the same request returns the existing
    /// task as [`CreateTaskOutcome::Existing`].
    ///
    /// # Errors
    ///
    /// `invalid_argument` for bad input, a missing idempotency key, a payload
    /// over the limit, or a field of a later phase (`FEATURE_NOT_AVAILABLE`);
    /// `resource_exhausted` (`QUEUE_DEPTH_LIMIT`) when a depth limit is full;
    /// `permission_denied`; `service_unavailable` when the PDP cannot be reached.
    #[idempotency(IdempotentWrite)]
    async fn create_task(
        &self,
        ctx: &SecurityContext,
        task: NewTask,
    ) -> Result<CreateTaskOutcome, TaskEngineError>;

    /// Reads a task (action `read`).
    ///
    /// # Errors
    ///
    /// `not_found` for a task that does not exist or that the caller may not read.
    #[idempotency(SafeRead)]
    async fn get_task(&self, ctx: &SecurityContext, task_id: Uuid)
    -> Result<Task, TaskEngineError>;

    /// Cancels a task (action `cancel`).
    ///
    /// # Errors
    ///
    /// `failed_precondition` for a terminal task, or for a task that is not
    /// cancellable unless the mode is `forced`; `not_found`; `permission_denied`.
    #[idempotency(IdempotentWrite)]
    async fn cancel_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        request: CancelRequest,
    ) -> Result<Task, TaskEngineError>;

    /// Pauses a task (action `pause`). Pausing a paused task changes nothing.
    ///
    /// # Errors
    ///
    /// `resource_exhausted` (`QUEUE_DEPTH_LIMIT`) when the tenant's deferred
    /// limit is full; `failed_precondition` for a terminal task; `not_found`;
    /// `permission_denied`.
    #[idempotency(IdempotentWrite)]
    async fn pause_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        reason: String,
    ) -> Result<Task, TaskEngineError>;

    /// Resumes a paused task (action `pause`). Resuming a task that is not
    /// paused changes nothing.
    ///
    /// # Errors
    ///
    /// `not_found`; `permission_denied`.
    #[idempotency(IdempotentWrite)]
    async fn resume_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        reason: String,
    ) -> Result<Task, TaskEngineError>;

    /// Runs a failed task again (actions `retry` and `create`).
    ///
    /// # Errors
    ///
    /// `failed_precondition` when the task is not `failed` or `dead_lettered`,
    /// or when its creator checks expired and the caller is not the creator
    /// (`AUTHORITY_EXPIRED`); `not_found`; `permission_denied`.
    #[idempotency(IdempotentWrite)]
    async fn retry_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Task, TaskEngineError>;

    /// Sets or clears the name of a task (action `update`).
    ///
    /// # Errors
    ///
    /// `invalid_argument` for a name that is too long; `not_found`;
    /// `permission_denied`.
    #[idempotency(IdempotentWrite)]
    async fn rename_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        name: Option<String>,
    ) -> Result<Task, TaskEngineError>;

    /// Reads the notes of a task (action `read`).
    ///
    /// # Errors
    ///
    /// `not_found`.
    #[idempotency(SafeRead)]
    async fn get_notes(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Option<TaskNotes>, TaskEngineError>;

    /// Edits the notes of a task (action `update`).
    ///
    /// # Errors
    ///
    /// `aborted` (`CONCURRENT_MODIFICATION`) when `expected_version` is old;
    /// `not_found`; `permission_denied`.
    #[idempotency(IdempotentWrite)]
    async fn update_notes(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        update: NotesUpdate,
    ) -> Result<TaskNotes, TaskEngineError>;

    // --------------------------------------------------------------------- reads

    /// Lists the events of a task, oldest first (action `read`).
    ///
    /// # Errors
    ///
    /// `not_found`; `invalid_argument` for a bad cursor.
    #[idempotency(SafeRead)]
    async fn list_events(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        page: PageRequest,
    ) -> Result<Page<TaskEvent>, TaskEngineError>;

    /// Lists the entries of a task, oldest first (action `read`).
    ///
    /// # Errors
    ///
    /// `not_found`; `invalid_argument` for a bad cursor.
    #[idempotency(SafeRead)]
    async fn list_entries(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        page: PageRequest,
    ) -> Result<Page<TaskEntry>, TaskEngineError>;

    /// Reads one entry of a task (action `read`).
    ///
    /// # Errors
    ///
    /// `not_found`.
    #[idempotency(SafeRead)]
    async fn get_entry(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        entry_id: Uuid,
    ) -> Result<TaskEntry, TaskEngineError>;

    /// Lists the wait conditions of a task (action `read`).
    ///
    /// # Errors
    ///
    /// `not_found`.
    #[idempotency(SafeRead)]
    async fn list_wait_conditions(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Vec<WaitConditionInfo>, TaskEngineError>;

    /// Searches tasks by their standard fields (action `read`).
    ///
    /// # Errors
    ///
    /// `invalid_argument` for a filter or sort the engine does not support, or
    /// for a time range wider than the search window.
    #[idempotency(SafeRead)]
    async fn search_tasks(
        &self,
        ctx: &SecurityContext,
        query: SearchQuery,
    ) -> Result<Page<Task>, TaskEngineError>;

    /// Counts the tasks the filter and the time range of a query find, up to
    /// the count cap (action `read`). A count has no order and no page: what
    /// the query says about them is not read. A search by the end of a task
    /// finds ended tasks only; to count those, name the ended states in the
    /// filter.
    ///
    /// # Errors
    ///
    /// As [`Self::search_tasks`].
    #[idempotency(SafeRead)]
    async fn count_tasks(
        &self,
        ctx: &SecurityContext,
        query: SearchQuery,
    ) -> Result<TaskCount, TaskEngineError>;

    /// Answers a resource gear's question about a running task (action `lookup`).
    ///
    /// # Errors
    ///
    /// `not_found`; `permission_denied`.
    #[idempotency(SafeRead)]
    async fn lookup_task(
        &self,
        ctx: &SecurityContext,
        request: LookupRequest,
    ) -> Result<TaskLookup, TaskEngineError>;

    // -------------------------------------------------------------------- queues

    /// Lists the queues the caller may read (queue action `read`).
    ///
    /// # Errors
    ///
    /// `permission_denied`.
    #[idempotency(SafeRead)]
    async fn list_queues(&self, ctx: &SecurityContext) -> Result<Vec<QueueInfo>, TaskEngineError>;

    /// Reads one queue (queue action `read`).
    ///
    /// # Errors
    ///
    /// `not_found`.
    #[idempotency(SafeRead)]
    async fn get_queue(
        &self,
        ctx: &SecurityContext,
        queue: &str,
    ) -> Result<QueueInfo, TaskEngineError>;

    /// Holds a queue: no task of it is claimed until it is released (queue
    /// action `configure`). Holding a held queue changes nothing.
    ///
    /// # Errors
    ///
    /// `invalid_argument` for an empty or too long reason, or for a
    /// dead-letter queue; `not_found`; `permission_denied`.
    #[idempotency(IdempotentWrite)]
    async fn hold_queue(
        &self,
        ctx: &SecurityContext,
        queue: &str,
        reason: String,
    ) -> Result<QueueInfo, TaskEngineError>;

    /// Releases a held queue (queue action `configure`).
    ///
    /// # Errors
    ///
    /// `not_found`; `permission_denied`.
    #[idempotency(IdempotentWrite)]
    async fn release_queue(
        &self,
        ctx: &SecurityContext,
        queue: &str,
        reason: String,
    ) -> Result<QueueInfo, TaskEngineError>;

    // ------------------------------------------------------------------- workers

    /// Registers work that already runs (actions `create` and `claim`):
    /// creates the task, gives its lease to the caller and starts it, as
    /// one step. Only for a task type with the trait `registered`. The
    /// task begins in `running`, in a worker session of its own, and never
    /// enters a queue: when its lease is lost it ends, it is not run again.
    ///
    /// The same idempotency key with the same request returns the task
    /// again, with its lease while the caller still holds it. The call
    /// never waits for a free slot.
    ///
    /// # Errors
    ///
    /// As [`Self::create_task`], and: `invalid_argument` for a type that
    /// is not registered, a `run_after`, a bad `worker_id` or a lease
    /// outside the limits of the type; `resource_exhausted`
    /// (`CONCURRENCY_LIMIT`) when the queue has no free slot;
    /// `failed_precondition` when the queue is on hold.
    #[idempotency(IdempotentWrite)]
    async fn register_task(
        &self,
        ctx: &SecurityContext,
        request: RegisterRequest,
    ) -> Result<Registered, TaskEngineError>;

    /// Claims tasks, waiting up to `request.wait` for work (action `claim`).
    ///
    /// An empty answer is not an error.
    ///
    /// # Errors
    ///
    /// `invalid_argument` for too many queues, queues of several domains, a
    /// dead-letter queue, or a wrong domain (`TASK_DOMAIN_MISMATCH`);
    /// `resource_exhausted` (`CONCURRENCY_LIMIT`) when only tasks blocked by a
    /// limit were found; `permission_denied`.
    #[idempotency(NonIdempotentWrite)]
    async fn claim_tasks(
        &self,
        ctx: &SecurityContext,
        request: ClaimRequest,
    ) -> Result<Claimed, TaskEngineError>;

    /// Starts a claimed task: `claimed` to `running`.
    ///
    /// # Errors
    ///
    /// `aborted` (`LEASE_LOST`); `permission_denied` (`CLAIM_REVOKED`).
    #[idempotency(IdempotentWrite)]
    async fn start_task(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
    ) -> Result<Task, TaskEngineError>;

    /// Renews a worker session and all leases listed. One call per worker
    /// process; it needs no PDP call.
    ///
    /// # Errors
    ///
    /// `not_found` for a session that expired or belongs to another subject;
    /// `invalid_argument` for more leases than the engine takes in one
    /// heartbeat (`heartbeat_batch_max`, at least 500). The session is not
    /// renewed then: send the leases in several heartbeats.
    #[idempotency(IdempotentWrite)]
    async fn heartbeat(
        &self,
        ctx: &SecurityContext,
        domain: &DomainId,
        session_id: Uuid,
        leases: &[&Lease],
    ) -> Result<HeartbeatOutcome, TaskEngineError>;

    /// Reports progress of a running task.
    ///
    /// # Errors
    ///
    /// `aborted` (`LEASE_LOST`); `permission_denied` (`CLAIM_REVOKED`);
    /// `invalid_argument` for a percent over 100.
    #[idempotency(IdempotentWrite)]
    async fn report_progress(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        progress: Progress,
    ) -> Result<(), TaskEngineError>;

    /// Writes an entry of a task the caller holds.
    ///
    /// # Errors
    ///
    /// `aborted` (`LEASE_LOST`); `invalid_argument` for data that does not
    /// match the entry type.
    #[idempotency(NonIdempotentWrite)]
    async fn create_entry(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        entry: NewEntry,
    ) -> Result<TaskEntry, TaskEngineError>;

    /// Completes a task with a result. Sending the same completion again is safe.
    ///
    /// # Errors
    ///
    /// `aborted` (`LEASE_LOST`); `invalid_argument` for a result code a worker
    /// may not report, or an output that does not match the type;
    /// `failed_precondition` (`CHILDREN_PENDING`).
    #[idempotency(IdempotentWrite)]
    async fn complete_task(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        result: TaskResult,
    ) -> Result<Task, TaskEngineError>;

    /// Reports a failure. A retryable failure runs again after a backoff while
    /// retries are left; otherwise the task ends as `failed`.
    ///
    /// A task that was asked to cancel does not run again: where it would
    /// be retried, it ends as `cancelled`, and that task is returned.
    ///
    /// # Errors
    ///
    /// `aborted` (`LEASE_LOST`); `permission_denied` (`CLAIM_REVOKED`).
    #[idempotency(IdempotentWrite)]
    async fn fail_task(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        error: TaskError,
    ) -> Result<Task, TaskEngineError>;

    /// Gives a task back to the queue. It uses no retry attempt.
    ///
    /// A task that was asked to cancel is not put back: it ends as
    /// `cancelled`, and that task is returned.
    ///
    /// The lease ends only on success; on an error that leaves it valid, it
    /// comes back in [`LeaseReturned::lease`].
    ///
    /// # Errors
    ///
    /// `aborted` (`LEASE_LOST`); `permission_denied` (`CLAIM_REVOKED`).
    #[idempotency(IdempotentWrite)]
    async fn release_task(
        &self,
        ctx: &SecurityContext,
        lease: Lease,
        request: ReleaseRequest,
    ) -> Result<Task, LeaseReturned>;

    /// Parks a task on a wait group and frees the worker.
    ///
    /// A task that was asked to cancel is not parked: it ends as
    /// `cancelled`, and that task is returned.
    ///
    /// The lease ends only on success; on an error that leaves it valid, it
    /// comes back in [`LeaseReturned::lease`].
    ///
    /// # Errors
    ///
    /// `invalid_argument` for an empty group, too many conditions, or a kind
    /// of a later phase (`FEATURE_NOT_AVAILABLE`); `resource_exhausted` when
    /// the tenant's deferred limit is full; `aborted` (`LEASE_LOST`).
    #[idempotency(IdempotentWrite)]
    async fn set_wait(
        &self,
        ctx: &SecurityContext,
        lease: Lease,
        group: WaitGroup,
    ) -> Result<Task, LeaseReturned>;
}
