//! [`TaskEngineApi`] over HTTP.

use std::time::Duration;

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use time::format_description::well_known::Rfc3339;
use toolkit_contract::runtime::config::ClientConfig;
use toolkit_contract::runtime::transport_error::TransportError;
use toolkit_http::{HttpClient, HttpError};
use toolkit_security::SecurityContext;
use tracing::Instrument as _;
use uuid::Uuid;

use super::transport::{Again, Answer, Transport};
use super::wire::{
    self, BeatWire, ClaimedWire, CountWire, EntryWire, EventWire, LookupWire, NotesWire, PageWire,
    QueueListWire, QueueWire, TaskWire, WaitWire, parse,
};
use crate::api::TaskEngineApi;
use crate::enums::SearchOrder;
use crate::error::{Reason, TaskEngineError};
use crate::lease::{
    ClaimRequest, Claimed, DomainId, Lease, LeaseReturned, RegisterRequest, Registered,
};
use crate::models::{
    CancelRequest, CreateTaskOutcome, HeartbeatOutcome, LookupRequest, NewEntry, NewTask,
    NotesUpdate, Page, PageRequest, Progress, QueueInfo, ReleaseRequest, SearchQuery, Task,
    TaskCount, TaskEntry, TaskError, TaskEvent, TaskLookup, TaskNotes, TaskResult,
};
use crate::wait::{WaitConditionInfo, WaitGroup};

pub use crate::rest_binding::BASE_PATH;

/// An HTTP verb of the API.
#[derive(Debug, Clone, Copy)]
enum Verb {
    Get,
    Post,
    Put,
}

impl Verb {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
        }
    }
}

/// One call: which method of the API it is, where it goes and what it
/// carries.
struct Call<'a> {
    /// The method of [`TaskEngineApi`], for the trace.
    method: &'static str,
    verb: Verb,
    path: String,
    body: Option<Value>,
    idempotency_key: Option<&'a str>,
    again: Again,
    extra_wait: Duration,
}

impl Call<'_> {
    fn get(method: &'static str, path: String) -> Self {
        Self::new(method, Verb::Get, path, None)
    }

    fn post(method: &'static str, path: String, body: Value) -> Self {
        Self::new(method, Verb::Post, path, Some(body))
    }

    fn put(method: &'static str, path: String, body: Value) -> Self {
        Self::new(method, Verb::Put, path, Some(body))
    }

    fn new(method: &'static str, verb: Verb, path: String, body: Option<Value>) -> Self {
        Self {
            method,
            verb,
            path,
            body,
            idempotency_key: None,
            again: Again::Safe,
            extra_wait: Duration::ZERO,
        }
    }
}

/// [`TaskEngineApi`] over the REST API of the engine.
///
/// One client serves every caller: it holds no request's context. Build
/// it once and share it.
pub struct TaskEngineApiRestClient {
    transport: Transport,
}

impl std::fmt::Debug for TaskEngineApiRestClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TaskEngineApiRestClient")
            .finish_non_exhaustive()
    }
}

impl TaskEngineApiRestClient {
    /// A client for the engine at `config.base_url`.
    ///
    /// # Errors
    ///
    /// The HTTP client cannot be built from the configuration.
    pub fn new(config: ClientConfig) -> Result<Self, HttpError> {
        Ok(Self {
            transport: Transport::new(BASE_PATH, config)?,
        })
    }

    /// A client over an HTTP client the caller built.
    ///
    /// That client is used for every call, also for a claim that waits at
    /// the engine for a task. So its own timeout must be at least
    /// `config.timeout` plus the longest wait a claim asks for (at most
    /// [`CLAIM_WAIT_MAX`](crate::CLAIM_WAIT_MAX)); with a shorter one a
    /// waiting claim ends as a timeout. Every call still gets its own
    /// deadline from `config.timeout`. [`new`](Self::new) builds a second
    /// HTTP client for waiting claims and needs no such care.
    #[must_use]
    pub fn with_http_client(http: HttpClient, config: ClientConfig) -> Self {
        Self {
            transport: Transport::with_http_client(http, BASE_PATH, config),
        }
    }

    async fn send(&self, ctx: &SecurityContext, call: Call<'_>) -> Result<Answer, TaskEngineError> {
        let url = self.transport.url(&call.path);
        // The parent of the span of the HTTP client, as in a generated
        // client: the trace of the caller goes on in the engine.
        let span = tracing::info_span!(
            "TaskEngineApi",
            otel.name = %format_args!("TaskEngineApi.{}", call.method),
            otel.kind = "client",
            rpc.system = "rest",
            rpc.service = "TaskEngineApi",
            rpc.method = call.method,
            http.method = call.verb.as_str(),
            error = tracing::field::Empty,
        );
        let sent = self
            .transport
            .exchange(ctx, call.again, call.extra_wait, |http| {
                let mut request = match call.verb {
                    Verb::Get => http.get(&url),
                    Verb::Post => http.post(&url),
                    Verb::Put => http.put(&url),
                };
                if let Some(key) = call.idempotency_key {
                    request = request.header("Idempotency-Key", key);
                }
                match &call.body {
                    Some(body) => request.json(body).map_err(TransportError::serialization),
                    None => Ok(request),
                }
            })
            .instrument(span.clone())
            .await;
        if sent.is_err() {
            span.record("error", true);
        }
        sent
    }

    async fn read<T: DeserializeOwned>(
        &self,
        ctx: &SecurityContext,
        what: &str,
        call: Call<'_>,
    ) -> Result<T, TaskEngineError> {
        let answer = self.send(ctx, call).await?;
        parse(what, &answer.body)
    }

    async fn task(&self, ctx: &SecurityContext, call: Call<'_>) -> Result<Task, TaskEngineError> {
        Ok(self.read::<TaskWire>(ctx, "task", call).await?.decode())
    }
}

fn enc(value: &str) -> String {
    urlencoding::encode(value).into_owned()
}

fn query(pairs: &[(&str, Option<String>)]) -> String {
    let mut out = String::new();
    for (name, value) in pairs {
        if let Some(value) = value {
            out.push(if out.is_empty() { '?' } else { '&' });
            out.push_str(&enc(name));
            out.push('=');
            out.push_str(&enc(value));
        }
    }
    out
}

fn page_query(page: &PageRequest) -> String {
    query(&[
        ("cursor", page.cursor.clone()),
        ("limit", page.limit.map(|limit| limit.to_string())),
    ])
}

/// The `$orderby` of a sort order.
fn order_by(order: SearchOrder) -> &'static str {
    match order {
        SearchOrder::FinishedDesc => "terminal_at desc",
        _ => "created_at desc",
    }
}

fn search_query(search: &SearchQuery, with_page: bool) -> String {
    let time = |at: Option<time::OffsetDateTime>| at.and_then(|at| at.format(&Rfc3339).ok());
    let mut pairs = vec![
        ("$filter", search.filter.clone()),
        ("from", time(search.from)),
        ("to", time(search.to)),
    ];
    if with_page {
        // A cursor keeps the order of its search, and the engine takes a
        // sort order or a cursor, not both.
        if search.page.cursor.is_none() {
            pairs.push(("$orderby", Some(order_by(search.order).to_owned())));
        }
        pairs.push(("view", Some(search.detail.as_str().to_owned())));
        pairs.push(("cursor", search.page.cursor.clone()));
        pairs.push(("limit", search.page.limit.map(|limit| limit.to_string())));
    }
    query(&pairs)
}

/// The error of a call that took the lease by value: the lease comes back
/// unless the error ended it.
fn returned(lease: Lease, error: TaskEngineError) -> LeaseReturned {
    let over = Reason::of(&error).is_some_and(Reason::ends_lease);
    LeaseReturned {
        lease: (!over).then_some(lease),
        error,
    }
}

#[async_trait]
impl TaskEngineApi for TaskEngineApiRestClient {
    async fn create_task(
        &self,
        ctx: &SecurityContext,
        task: NewTask,
    ) -> Result<CreateTaskOutcome, TaskEngineError> {
        let mut call = Call::post("create_task", "/tasks".to_owned(), wire::new_task(&task));
        call.idempotency_key = task.idempotency_key.as_deref();
        let answer = self.send(ctx, call).await?;
        let created = parse::<TaskWire>("task", &answer.body)?.decode();
        // `200` is the answer to a replay: the task was there already.
        Ok(if answer.status == 201 {
            CreateTaskOutcome::Created(Box::new(created))
        } else {
            CreateTaskOutcome::Existing(Box::new(created))
        })
    }

    async fn get_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Task, TaskEngineError> {
        self.task(ctx, Call::get("get_task", format!("/tasks/{task_id}")))
            .await
    }

    async fn cancel_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        request: CancelRequest,
    ) -> Result<Task, TaskEngineError> {
        let call = Call::post(
            "cancel_task",
            format!("/tasks/{task_id}/cancel"),
            wire::cancel(&request),
        );
        self.task(ctx, call).await
    }

    async fn pause_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        reason: String,
    ) -> Result<Task, TaskEngineError> {
        let call = Call::post(
            "pause_task",
            format!("/tasks/{task_id}/pause"),
            json!({"reason": reason}),
        );
        self.task(ctx, call).await
    }

    async fn resume_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        reason: String,
    ) -> Result<Task, TaskEngineError> {
        let call = Call::post(
            "resume_task",
            format!("/tasks/{task_id}/resume"),
            json!({"reason": reason}),
        );
        self.task(ctx, call).await
    }

    async fn retry_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Task, TaskEngineError> {
        // A second retry of a task that is queued again is refused, so
        // the answer to a repeat is not the answer to the first call.
        let mut call = Call::new(
            "retry_task",
            Verb::Post,
            format!("/tasks/{task_id}/retry"),
            None,
        );
        call.again = Again::OnlyWhenRefused;
        self.task(ctx, call).await
    }

    async fn rename_task(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        name: Option<String>,
    ) -> Result<Task, TaskEngineError> {
        let call = Call::put(
            "rename_task",
            format!("/tasks/{task_id}/name"),
            json!({"name": name}),
        );
        self.task(ctx, call).await
    }

    async fn get_notes(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Option<TaskNotes>, TaskEngineError> {
        let call = Call::get("get_notes", format!("/tasks/{task_id}/notes"));
        Ok(self.read::<NotesWire>(ctx, "notes", call).await?.decode())
    }

    async fn update_notes(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        update: NotesUpdate,
    ) -> Result<TaskNotes, TaskEngineError> {
        let body = json!({"text": update.text, "expected_version": update.expected_version});
        // The version check refuses a repeat of a write that went through.
        let mut call = Call::put("update_notes", format!("/tasks/{task_id}/notes"), body);
        call.again = Again::OnlyWhenRefused;
        let notes = self.read::<NotesWire>(ctx, "notes", call).await?;
        let version = notes.version();
        Ok(notes.decode().unwrap_or_else(|| TaskNotes {
            text: String::new(),
            version,
            updated_by: ctx.subject_id(),
            updated_at: time::OffsetDateTime::now_utc(),
        }))
    }

    async fn list_events(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        page: PageRequest,
    ) -> Result<Page<TaskEvent>, TaskEngineError> {
        let call = Call::get(
            "list_events",
            format!("/tasks/{task_id}/events{}", page_query(&page)),
        );
        let events = self
            .read::<PageWire<EventWire>>(ctx, "events", call)
            .await?;
        Ok(events.decode(EventWire::decode))
    }

    async fn list_entries(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        page: PageRequest,
    ) -> Result<Page<TaskEntry>, TaskEngineError> {
        let call = Call::get(
            "list_entries",
            format!("/tasks/{task_id}/entries{}", page_query(&page)),
        );
        let entries = self
            .read::<PageWire<EntryWire>>(ctx, "entries", call)
            .await?;
        Ok(entries.decode(EntryWire::decode))
    }

    async fn get_entry(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        entry_id: Uuid,
    ) -> Result<TaskEntry, TaskEngineError> {
        let call = Call::get("get_entry", format!("/tasks/{task_id}/entries/{entry_id}"));
        Ok(self.read::<EntryWire>(ctx, "entry", call).await?.decode())
    }

    async fn list_wait_conditions(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Vec<WaitConditionInfo>, TaskEngineError> {
        let call = Call::get(
            "list_wait_conditions",
            format!("/tasks/{task_id}/wait-conditions"),
        );
        let conditions = self
            .read::<Vec<WaitWire>>(ctx, "wait conditions", call)
            .await?;
        Ok(conditions.into_iter().map(WaitWire::decode).collect())
    }

    async fn search_tasks(
        &self,
        ctx: &SecurityContext,
        query: SearchQuery,
    ) -> Result<Page<Task>, TaskEngineError> {
        let call = Call::get(
            "search_tasks",
            format!("/tasks{}", search_query(&query, true)),
        );
        let page = self.read::<PageWire<TaskWire>>(ctx, "tasks", call).await?;
        Ok(page.decode(TaskWire::decode))
    }

    async fn count_tasks(
        &self,
        ctx: &SecurityContext,
        query: SearchQuery,
    ) -> Result<TaskCount, TaskEngineError> {
        let call = Call::get(
            "count_tasks",
            format!("/tasks/count{}", search_query(&query, false)),
        );
        Ok(self.read::<CountWire>(ctx, "count", call).await?.decode())
    }

    async fn lookup_task(
        &self,
        ctx: &SecurityContext,
        request: LookupRequest,
    ) -> Result<TaskLookup, TaskEngineError> {
        let call = Call::get(
            "lookup_task",
            format!(
                "/tasks/{}/lookup{}",
                request.task_id,
                query(&[
                    ("lease_epoch", Some(request.lease_epoch.to_string())),
                    ("worker_subject", Some(request.worker_subject.to_string())),
                ])
            ),
        );
        Ok(self.read::<LookupWire>(ctx, "lookup", call).await?.decode())
    }

    async fn list_queues(&self, ctx: &SecurityContext) -> Result<Vec<QueueInfo>, TaskEngineError> {
        let call = Call::get("list_queues", "/queues".to_owned());
        let queues = self.read::<QueueListWire>(ctx, "queues", call).await?;
        Ok(queues.items.into_iter().map(QueueWire::decode).collect())
    }

    async fn get_queue(
        &self,
        ctx: &SecurityContext,
        queue: &str,
    ) -> Result<QueueInfo, TaskEngineError> {
        let call = Call::get("get_queue", format!("/queues/{}", enc(queue)));
        Ok(self.read::<QueueWire>(ctx, "queue", call).await?.decode())
    }

    async fn hold_queue(
        &self,
        ctx: &SecurityContext,
        queue: &str,
        reason: String,
    ) -> Result<QueueInfo, TaskEngineError> {
        let path = format!("/admin/queues/{}/hold", enc(queue));
        let call = Call::post("hold_queue", path, json!({"reason": reason}));
        Ok(self.read::<QueueWire>(ctx, "queue", call).await?.decode())
    }

    async fn release_queue(
        &self,
        ctx: &SecurityContext,
        queue: &str,
        reason: String,
    ) -> Result<QueueInfo, TaskEngineError> {
        let path = format!("/admin/queues/{}/release", enc(queue));
        let call = Call::post("release_queue", path, json!({"reason": reason}));
        Ok(self.read::<QueueWire>(ctx, "queue", call).await?.decode())
    }

    async fn register_task(
        &self,
        ctx: &SecurityContext,
        request: RegisterRequest,
    ) -> Result<Registered, TaskEngineError> {
        let mut call = Call::post(
            "register_task",
            "/tasks/register".to_owned(),
            wire::register(&request),
        );
        call.idempotency_key = request.task.idempotency_key.as_deref();
        let answer = self.send(ctx, call).await?;
        let registered = parse::<wire::RegisteredWire>("registered task", &answer.body)?;
        // `200` is the answer to a replay: the task was there already.
        Ok(registered.decode(answer.status != 201))
    }

    async fn claim_tasks(
        &self,
        ctx: &SecurityContext,
        request: ClaimRequest,
    ) -> Result<Claimed, TaskEngineError> {
        let mut call = Call::post(
            "claim_tasks",
            "/tasks/claim".to_owned(),
            wire::claim(&request),
        );
        // The engine may hold the request open for the wait it was sent,
        // and for no longer than `CLAIM_WAIT_MAX` whatever was asked.
        call.extra_wait = Duration::from_secs(wire::whole_secs(request.wait));
        call.again = Again::OnlyWhenRefused;
        Ok(self.read::<ClaimedWire>(ctx, "claim", call).await?.decode())
    }

    async fn start_task(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
    ) -> Result<Task, TaskEngineError> {
        let body = Value::Object(wire::lease(lease));
        self.task(
            ctx,
            Call::post(
                "start_task",
                format!("/tasks/{}/start", lease.task_id),
                body,
            ),
        )
        .await
    }

    async fn heartbeat(
        &self,
        ctx: &SecurityContext,
        domain: &DomainId,
        session_id: Uuid,
        leases: &[&Lease],
    ) -> Result<HeartbeatOutcome, TaskEngineError> {
        let body = wire::heartbeat(domain, session_id, leases);
        let call = Call::post("heartbeat", "/tasks/heartbeat".to_owned(), body);
        Ok(self
            .read::<BeatWire>(ctx, "heartbeat", call)
            .await?
            .decode())
    }

    async fn report_progress(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        progress: Progress,
    ) -> Result<(), TaskEngineError> {
        let path = format!("/tasks/{}/progress", lease.task_id);
        self.send(
            ctx,
            Call::post("report_progress", path, wire::progress(lease, &progress)),
        )
        .await?;
        Ok(())
    }

    async fn create_entry(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        entry: NewEntry,
    ) -> Result<TaskEntry, TaskEngineError> {
        // A repeat would attach the entry twice.
        let mut call = Call::post(
            "create_entry",
            format!("/tasks/{}/entries", lease.task_id),
            wire::entry(lease, &entry),
        );
        call.again = Again::OnlyWhenRefused;
        Ok(self.read::<EntryWire>(ctx, "entry", call).await?.decode())
    }

    async fn complete_task(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        result: TaskResult,
    ) -> Result<Task, TaskEngineError> {
        let path = format!("/tasks/{}/complete", lease.task_id);
        self.task(
            ctx,
            Call::post("complete_task", path, wire::complete(lease, &result)),
        )
        .await
    }

    async fn fail_task(
        &self,
        ctx: &SecurityContext,
        lease: &Lease,
        error: TaskError,
    ) -> Result<Task, TaskEngineError> {
        // After a failure that is tried again the lease is over, and a
        // repeat would answer `LEASE_LOST`.
        let mut call = Call::post(
            "fail_task",
            format!("/tasks/{}/fail", lease.task_id),
            wire::fail(lease, &error),
        );
        call.again = Again::OnlyWhenRefused;
        self.task(ctx, call).await
    }

    async fn release_task(
        &self,
        ctx: &SecurityContext,
        lease: Lease,
        request: ReleaseRequest,
    ) -> Result<Task, LeaseReturned> {
        let mut call = Call::post(
            "release_task",
            format!("/tasks/{}/release", lease.task_id),
            wire::release(&lease, &request),
        );
        call.again = Again::OnlyWhenRefused;
        match self.task(ctx, call).await {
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
        let mut call = Call::post(
            "set_wait",
            format!("/tasks/{}/wait-conditions", lease.task_id),
            wire::wait(&lease, &group),
        );
        call.again = Again::OnlyWhenRefused;
        match self.task(ctx, call).await {
            Ok(task) => Ok(task),
            Err(error) => Err(returned(lease, error)),
        }
    }
}

#[cfg(test)]
#[path = "client_tests.rs"]
mod client_tests;
