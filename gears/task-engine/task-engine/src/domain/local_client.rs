//! The in-process client: [`TaskEngineApi`] over the domain services.
//!
//! A gear in the same process calls the engine through this client. It adds
//! nothing to the services: the same checks run as for a REST call.

use std::sync::Arc;

use async_trait::async_trait;
use task_engine_sdk::{
    CancelRequest, ClaimRequest, Claimed, CreateTaskOutcome, DomainId, HeartbeatOutcome, Lease,
    LeaseReturned, LookupRequest, NewEntry, NewTask, NotesUpdate, Page, PageRequest, Progress,
    QueueInfo, Reason, RegisterRequest, Registered, ReleaseRequest, SearchQuery, Task, TaskCount,
    TaskEngineApi, TaskEngineError, TaskEntry, TaskError, TaskEvent, TaskLookup, TaskNotes,
    TaskResult, WaitConditionInfo, WaitGroup,
};
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::repos::{ClaimStore, QueueStore, TaskStore, WorkStore};
use crate::domain::service::{ClaimService, QueueService, TaskService, WorkService};

/// [`TaskEngineApi`] for callers in the same process.
#[domain_model]
pub struct LocalClient<T, C, W, Q>
where
    T: TaskStore + 'static,
    C: ClaimStore + 'static,
    W: WorkStore + 'static,
    Q: QueueStore + 'static,
{
    tasks: Arc<TaskService<T>>,
    claims: Arc<ClaimService<C>>,
    work: Arc<WorkService<W>>,
    queues: Arc<QueueService<Q>>,
}

impl<T, C, W, Q> LocalClient<T, C, W, Q>
where
    T: TaskStore + 'static,
    C: ClaimStore + 'static,
    W: WorkStore + 'static,
    Q: QueueStore + 'static,
{
    /// A client over the services of the gear.
    #[must_use]
    pub fn new(
        tasks: Arc<TaskService<T>>,
        claims: Arc<ClaimService<C>>,
        work: Arc<WorkService<W>>,
        queues: Arc<QueueService<Q>>,
    ) -> Self {
        Self {
            tasks,
            claims,
            work,
            queues,
        }
    }
}

/// The error of a call that took the lease by value. The lease comes back
/// unless the error says that it is over.
fn returned(lease: Lease, error: DomainError) -> LeaseReturned {
    let error = TaskEngineError::from(error);
    let over = matches!(
        Reason::of(&error),
        Some(Reason::LeaseLost | Reason::ClaimRevoked)
    );
    LeaseReturned {
        lease: (!over).then_some(lease),
        error,
    }
}

#[async_trait]
impl<T, C, W, Q> TaskEngineApi for LocalClient<T, C, W, Q>
where
    T: TaskStore + 'static,
    C: ClaimStore + 'static,
    W: WorkStore + 'static,
    Q: QueueStore + 'static,
{
    async fn create_task(
        &self,
        ctx: &SecurityContext,
        task: NewTask,
    ) -> Result<CreateTaskOutcome, TaskEngineError> {
        Ok(self.tasks.create(ctx, task).await?)
    }

    async fn get_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Task, TaskEngineError> {
        Ok(self.tasks.get(ctx, task_id).await?)
    }

    async fn cancel_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        request: CancelRequest,
    ) -> Result<Task, TaskEngineError> {
        Ok(self.tasks.cancel(ctx, task_id, request).await?)
    }

    async fn pause_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        reason: String,
    ) -> Result<Task, TaskEngineError> {
        Ok(self.tasks.pause(ctx, task_id, reason).await?)
    }

    async fn resume_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        reason: String,
    ) -> Result<Task, TaskEngineError> {
        Ok(self.tasks.resume(ctx, task_id, reason).await?)
    }

    async fn retry_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Task, TaskEngineError> {
        Ok(self.tasks.retry(ctx, task_id).await?)
    }

    async fn rename_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        name: Option<String>,
    ) -> Result<Task, TaskEngineError> {
        Ok(self.tasks.rename(ctx, task_id, name).await?)
    }

    async fn get_notes(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Option<TaskNotes>, TaskEngineError> {
        Ok(self.tasks.notes(ctx, task_id).await?)
    }

    async fn update_notes(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        update: NotesUpdate,
    ) -> Result<TaskNotes, TaskEngineError> {
        Ok(self.tasks.set_notes(ctx, task_id, update).await?)
    }

    async fn list_events(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        page: PageRequest,
    ) -> Result<Page<TaskEvent>, TaskEngineError> {
        Ok(self.tasks.events(ctx, task_id, page).await?)
    }

    async fn list_entries(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        page: PageRequest,
    ) -> Result<Page<TaskEntry>, TaskEngineError> {
        Ok(self.tasks.entries(ctx, task_id, page).await?)
    }

    async fn get_entry(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        entry_id: Uuid,
    ) -> Result<TaskEntry, TaskEngineError> {
        Ok(self.tasks.entry(ctx, task_id, entry_id).await?)
    }

    async fn list_wait_conditions(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Vec<WaitConditionInfo>, TaskEngineError> {
        Ok(self.tasks.wait_conditions(ctx, task_id).await?)
    }

    async fn search_tasks(
        &self,
        ctx: &SecurityContext,
        query: SearchQuery,
    ) -> Result<Page<Task>, TaskEngineError> {
        Ok(self.tasks.search(ctx, query).await?)
    }

    async fn count_tasks(
        &self,
        ctx: &SecurityContext,
        query: SearchQuery,
    ) -> Result<TaskCount, TaskEngineError> {
        Ok(self.tasks.count(ctx, query).await?)
    }

    async fn lookup_task(
        &self,
        ctx: &SecurityContext,
        request: LookupRequest,
    ) -> Result<TaskLookup, TaskEngineError> {
        Ok(self.tasks.lookup(ctx, request).await?)
    }

    async fn list_queues(&self, ctx: &SecurityContext) -> Result<Vec<QueueInfo>, TaskEngineError> {
        Ok(self.queues.list(ctx).await?)
    }

    async fn get_queue(
        &self,
        ctx: &SecurityContext,
        queue: &str,
    ) -> Result<QueueInfo, TaskEngineError> {
        Ok(self.queues.get(ctx, queue).await?)
    }

    async fn hold_queue(
        &self,
        ctx: &SecurityContext,
        queue: &str,
        reason: String,
    ) -> Result<QueueInfo, TaskEngineError> {
        Ok(self.queues.hold(ctx, queue, reason).await?)
    }

    async fn release_queue(
        &self,
        ctx: &SecurityContext,
        queue: &str,
        reason: String,
    ) -> Result<QueueInfo, TaskEngineError> {
        Ok(self.queues.release(ctx, queue, reason).await?)
    }

    async fn register_task(
        &self,
        ctx: &SecurityContext,
        request: RegisterRequest,
    ) -> Result<Registered, TaskEngineError> {
        Ok(self.tasks.register(ctx, request).await?)
    }

    async fn claim_tasks(
        &self,
        ctx: &SecurityContext,
        request: ClaimRequest,
    ) -> Result<Claimed, TaskEngineError> {
        Ok(self.claims.claim(ctx, request).await?)
    }

    async fn start_task(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
    ) -> Result<Task, TaskEngineError> {
        Ok(self.work.start(ctx, lease).await?)
    }

    async fn heartbeat(
        &self,
        ctx: &SecurityContext,
        domain: &DomainId,
        session_id: Uuid,
        leases: &[&Lease],
    ) -> Result<HeartbeatOutcome, TaskEngineError> {
        Ok(self.work.heartbeat(ctx, domain, session_id, leases).await?)
    }

    async fn report_progress(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        progress: Progress,
    ) -> Result<(), TaskEngineError> {
        Ok(self.work.progress(ctx, lease, progress).await?)
    }

    async fn create_entry(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        entry: NewEntry,
    ) -> Result<TaskEntry, TaskEngineError> {
        Ok(self.work.add_entry(ctx, lease, entry).await?)
    }

    async fn complete_task(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        result: TaskResult,
    ) -> Result<Task, TaskEngineError> {
        Ok(self.work.complete(ctx, lease, result).await?)
    }

    async fn fail_task(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        error: TaskError,
    ) -> Result<Task, TaskEngineError> {
        Ok(self.work.fail(ctx, lease, error).await?)
    }

    async fn release_task(
        &self,
        ctx: &SecurityContext,
        lease: Lease,
        request: ReleaseRequest,
    ) -> Result<Task, LeaseReturned> {
        match self.work.release(ctx, &lease, request).await {
            Ok(task) => Ok(task),
            Err(error) => Err(returned(lease, error)),
        }
    }

    async fn set_wait(
        &self,
        ctx: &SecurityContext,
        lease: Lease,
        group: WaitGroup,
    ) -> Result<Task, LeaseReturned> {
        match self.work.park(ctx, &lease, &group).await {
            Ok(task) => Ok(task),
            Err(error) => Err(returned(lease, error)),
        }
    }
}

#[cfg(test)]
#[path = "local_client_tests.rs"]
mod local_client_tests;

#[cfg(test)]
#[path = "worker_tests.rs"]
mod worker_tests;
