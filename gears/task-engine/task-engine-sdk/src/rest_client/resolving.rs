//! [`TaskEngineApi`] on whichever engine the directory names.
//!
//! `#[toolkit::consumes(contract = task_engine_sdk::TaskEngineApi, from =
//! "task-engine")]` registers this client for a gear the engine is not
//! linked into. Every call asks the directory where the engine is; the REST
//! client is built again only when that address changes. While no engine is
//! known a call fails with `service_unavailable`, and nothing is sent.

use std::sync::Arc;

use async_trait::async_trait;
use toolkit_contract::runtime::resolving::{DirectoryResolvingClient, EndpointResolver};
use toolkit_contract::runtime::transport_error::TransportError;
use toolkit_contract::wiring::ClientTuning;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::client::TaskEngineApiRestClient;
use crate::api::TaskEngineApi;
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

/// [`TaskEngineApi`] over REST, on the engine the directory names.
pub struct TaskEngineApiRestResolvingClient {
    inner: DirectoryResolvingClient<TaskEngineApiRestClient>,
}

impl std::fmt::Debug for TaskEngineApiRestResolvingClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskEngineApiRestResolvingClient")
            .field("from_gear", &self.inner.from_gear())
            .finish_non_exhaustive()
    }
}

impl TaskEngineApiRestResolvingClient {
    /// A client that finds the engine through `resolver`, as
    /// `#[toolkit::consumes]` builds it.
    #[must_use]
    pub fn new(
        resolver: Arc<dyn EndpointResolver>,
        from_gear: impl Into<String>,
        tuning: ClientTuning,
    ) -> Self {
        let inner = DirectoryResolvingClient::new(resolver, from_gear, tuning, |config| {
            TaskEngineApiRestClient::new(config).map_err(TransportError::network)
        });
        Self { inner }
    }

    async fn client(&self) -> Result<Arc<TaskEngineApiRestClient>, TaskEngineError> {
        Ok(self.inner.resolved().await?)
    }
}

#[async_trait]
impl TaskEngineApi for TaskEngineApiRestResolvingClient {
    async fn create_task(
        &self,
        ctx: &SecurityContext,
        task: NewTask,
    ) -> Result<CreateTaskOutcome, TaskEngineError> {
        self.client().await?.create_task(ctx, task).await
    }

    async fn get_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Task, TaskEngineError> {
        self.client().await?.get_task(ctx, task_id).await
    }

    async fn cancel_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        request: CancelRequest,
    ) -> Result<Task, TaskEngineError> {
        self.client()
            .await?
            .cancel_task(ctx, task_id, request)
            .await
    }

    async fn pause_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        reason: String,
    ) -> Result<Task, TaskEngineError> {
        self.client().await?.pause_task(ctx, task_id, reason).await
    }

    async fn resume_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        reason: String,
    ) -> Result<Task, TaskEngineError> {
        self.client().await?.resume_task(ctx, task_id, reason).await
    }

    async fn retry_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Task, TaskEngineError> {
        self.client().await?.retry_task(ctx, task_id).await
    }

    async fn rename_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        name: Option<String>,
    ) -> Result<Task, TaskEngineError> {
        self.client().await?.rename_task(ctx, task_id, name).await
    }

    async fn get_notes(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Option<TaskNotes>, TaskEngineError> {
        self.client().await?.get_notes(ctx, task_id).await
    }

    async fn update_notes(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        update: NotesUpdate,
    ) -> Result<TaskNotes, TaskEngineError> {
        self.client()
            .await?
            .update_notes(ctx, task_id, update)
            .await
    }

    async fn list_events(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        page: PageRequest,
    ) -> Result<Page<TaskEvent>, TaskEngineError> {
        self.client().await?.list_events(ctx, task_id, page).await
    }

    async fn list_entries(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        page: PageRequest,
    ) -> Result<Page<TaskEntry>, TaskEngineError> {
        self.client().await?.list_entries(ctx, task_id, page).await
    }

    async fn get_entry(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        entry_id: Uuid,
    ) -> Result<TaskEntry, TaskEngineError> {
        self.client().await?.get_entry(ctx, task_id, entry_id).await
    }

    async fn list_wait_conditions(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Vec<WaitConditionInfo>, TaskEngineError> {
        self.client()
            .await?
            .list_wait_conditions(ctx, task_id)
            .await
    }

    async fn search_tasks(
        &self,
        ctx: &SecurityContext,
        query: SearchQuery,
    ) -> Result<Page<Task>, TaskEngineError> {
        self.client().await?.search_tasks(ctx, query).await
    }

    async fn count_tasks(
        &self,
        ctx: &SecurityContext,
        query: SearchQuery,
    ) -> Result<TaskCount, TaskEngineError> {
        self.client().await?.count_tasks(ctx, query).await
    }

    async fn lookup_task(
        &self,
        ctx: &SecurityContext,
        request: LookupRequest,
    ) -> Result<TaskLookup, TaskEngineError> {
        self.client().await?.lookup_task(ctx, request).await
    }

    async fn list_queues(&self, ctx: &SecurityContext) -> Result<Vec<QueueInfo>, TaskEngineError> {
        self.client().await?.list_queues(ctx).await
    }

    async fn get_queue(
        &self,
        ctx: &SecurityContext,
        queue: &str,
    ) -> Result<QueueInfo, TaskEngineError> {
        self.client().await?.get_queue(ctx, queue).await
    }

    async fn hold_queue(
        &self,
        ctx: &SecurityContext,
        queue: &str,
        reason: String,
    ) -> Result<QueueInfo, TaskEngineError> {
        self.client().await?.hold_queue(ctx, queue, reason).await
    }

    async fn release_queue(
        &self,
        ctx: &SecurityContext,
        queue: &str,
        reason: String,
    ) -> Result<QueueInfo, TaskEngineError> {
        self.client().await?.release_queue(ctx, queue, reason).await
    }

    async fn register_task(
        &self,
        ctx: &SecurityContext,
        request: RegisterRequest,
    ) -> Result<Registered, TaskEngineError> {
        self.client().await?.register_task(ctx, request).await
    }

    async fn claim_tasks(
        &self,
        ctx: &SecurityContext,
        request: ClaimRequest,
    ) -> Result<Claimed, TaskEngineError> {
        self.client().await?.claim_tasks(ctx, request).await
    }

    async fn start_task(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
    ) -> Result<Task, TaskEngineError> {
        self.client().await?.start_task(ctx, lease).await
    }

    async fn heartbeat(
        &self,
        ctx: &SecurityContext,
        domain: &DomainId,
        session_id: Uuid,
        leases: &[&Lease],
    ) -> Result<HeartbeatOutcome, TaskEngineError> {
        self.client()
            .await?
            .heartbeat(ctx, domain, session_id, leases)
            .await
    }

    async fn report_progress(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        progress: Progress,
    ) -> Result<(), TaskEngineError> {
        self.client()
            .await?
            .report_progress(ctx, lease, progress)
            .await
    }

    async fn create_entry(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        entry: NewEntry,
    ) -> Result<TaskEntry, TaskEngineError> {
        self.client().await?.create_entry(ctx, lease, entry).await
    }

    async fn complete_task(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        result: TaskResult,
    ) -> Result<Task, TaskEngineError> {
        self.client().await?.complete_task(ctx, lease, result).await
    }

    async fn fail_task(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        error: TaskError,
    ) -> Result<Task, TaskEngineError> {
        self.client().await?.fail_task(ctx, lease, error).await
    }

    async fn release_task(
        &self,
        ctx: &SecurityContext,
        lease: Lease,
        request: ReleaseRequest,
    ) -> Result<Task, LeaseReturned> {
        match self.client().await {
            Ok(client) => client.release_task(ctx, lease, request).await,
            // Nothing was sent, so the lease is as valid as it was.
            Err(error) => Err(LeaseReturned {
                lease: Some(lease),
                error,
            }),
        }
    }

    async fn set_wait(
        &self,
        ctx: &SecurityContext,
        lease: Lease,
        group: WaitGroup,
    ) -> Result<Task, LeaseReturned> {
        match self.client().await {
            Ok(client) => client.set_wait(ctx, lease, group).await,
            // Nothing was sent, so the lease is as valid as it was.
            Err(error) => Err(LeaseReturned {
                lease: Some(lease),
                error,
            }),
        }
    }
}
