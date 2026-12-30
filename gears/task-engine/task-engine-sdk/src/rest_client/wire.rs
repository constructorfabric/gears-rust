//! The JSON of the REST API, as the client reads and writes it.
//!
//! A name of a closed enum the client does not know decodes to the
//! `Unknown` value of that enum, so a newer engine does not break an older
//! client.

use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio_util::sync::CancellationToken;
use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

use crate::enums::{
    Fault, QueueKind, QueueOrder, TaskEventType, TaskResultCode, TaskState, Urgency,
    WaitConditionState, WaitKind,
};
use crate::lease::{Claim, ClaimRequest, Claimed, DomainId, Lease, RegisterRequest, Registered};
use crate::models::{
    Assignment, CancelRequest, HeartbeatOutcome, LeaseHeartbeat, LeaseStatus, NewEntry, NewTask,
    Page, PauseInfo, Progress, QueueHold, QueueInfo, ReleaseRequest, StateCount, Task, TaskCount,
    TaskEntry, TaskError, TaskEvent, TaskLookup, TaskNotes, TaskResult, TaskWarning,
    VerifiedAction,
};
use crate::wait::{WaitConditionInfo, WaitGroup, WaitSpec};

/// Reads the body of an answer.
pub(super) fn parse<T: DeserializeOwned>(what: &str, body: &[u8]) -> Result<T, CanonicalError> {
    serde_json::from_slice(body).map_err(|error| {
        tracing::warn!(%error, what, "the task engine sent an answer the client cannot read");
        CanonicalError::internal(format!("the {what} of the task engine cannot be read")).create()
    })
}

fn rfc3339(at: OffsetDateTime) -> Value {
    at.format(&Rfc3339).map_or(Value::Null, Value::String)
}

fn put(body: &mut Map<String, Value>, name: &str, value: Option<Value>) {
    if let Some(value) = value {
        body.insert(name.to_owned(), value);
    }
}

/// The whole seconds of a duration. A part of a second counts as a whole
/// one: the wire knows no smaller unit, and a short time must not become
/// no time at all.
pub(super) fn whole_secs(duration: Duration) -> u64 {
    duration
        .as_secs()
        .saturating_add(u64::from(duration.subsec_nanos() > 0))
}

fn secs(duration: Duration) -> Value {
    json!(whole_secs(duration))
}

// ---------------------------------------------------------------------------
// Requests
// ---------------------------------------------------------------------------

/// The body of a create. The idempotency key travels in a header.
pub(super) fn new_task(task: &NewTask) -> Value {
    let mut body = Map::new();
    body.insert("type".to_owned(), json!(task.task_type));
    body.insert("input".to_owned(), task.input.clone());
    body.insert("urgency".to_owned(), json!(task.urgency.as_str()));
    body.insert("cancellable".to_owned(), json!(task.cancellable));
    body.insert(
        "wait_for_children".to_owned(),
        json!(task.wait_for_children),
    );
    body.insert("propagate_cancel".to_owned(), json!(task.propagate_cancel));
    put(&mut body, "queue", task.queue.as_ref().map(|v| json!(v)));
    put(&mut body, "name", task.name.as_ref().map(|v| json!(v)));
    put(&mut body, "owner_id", task.owner_id.map(|v| json!(v)));
    put(&mut body, "priority", task.priority.map(|v| json!(v)));
    put(&mut body, "run_after", task.run_after.map(rfc3339));
    put(&mut body, "sla_deadline", task.sla_deadline.map(rfc3339));
    if let Some(policy) = &task.retry_policy {
        body.insert(
            "retry_policy".to_owned(),
            json!({
                "max_retries": policy.max_retries,
                "backoff": policy.backoff.as_str(),
                "base_delay_secs": whole_secs(policy.base_delay),
                "max_delay_secs": whole_secs(policy.max_delay),
                "jitter": policy.jitter,
            }),
        );
    }
    let mut timeouts = Map::new();
    put(&mut timeouts, "queue_secs", task.timeouts.queue.map(secs));
    put(
        &mut timeouts,
        "assignment_secs",
        task.timeouts.assignment.map(secs),
    );
    put(
        &mut timeouts,
        "execution_secs",
        task.timeouts.execution.map(secs),
    );
    put(
        &mut timeouts,
        "lifetime_secs",
        task.timeouts.lifetime.map(secs),
    );
    if !timeouts.is_empty() {
        body.insert("timeouts".to_owned(), Value::Object(timeouts));
    }
    if let Some(parent) = &task.parent {
        body.insert("parent_task_id".to_owned(), json!(parent.parent_task_id));
        body.insert(
            "parent_lease_token".to_owned(),
            json!(parent.parent_lease_token),
        );
    }
    if let Some(predecessors) = &task.predecessors {
        body.insert(
            "predecessor_mode".to_owned(),
            json!(predecessors.mode.as_str()),
        );
        let tasks: Vec<Value> = predecessors
            .tasks
            .iter()
            .map(|task| json!({"task_id": task.task_id, "on_failure": task.on_failure.as_str()}))
            .collect();
        body.insert("predecessors".to_owned(), Value::Array(tasks));
    }
    put(
        &mut body,
        "max_active_children",
        task.max_active_children.map(|v| json!(v)),
    );
    Value::Object(body)
}

pub(super) fn cancel(request: &CancelRequest) -> Value {
    json!({"mode": request.mode.as_str(), "reason": request.reason})
}

/// The body of a register call. The idempotency key travels in a header.
pub(super) fn register(request: &RegisterRequest) -> Value {
    let mut body = Map::new();
    body.insert("task".to_owned(), new_task(&request.task));
    body.insert("worker_id".to_owned(), json!(request.worker_id));
    put(&mut body, "lease_secs", request.lease.map(secs));
    Value::Object(body)
}

pub(super) fn claim(request: &ClaimRequest) -> Value {
    json!({
        "queues": request.queues,
        "max_tasks": request.max_tasks,
        "wait_secs": whole_secs(request.wait),
        "worker_id": request.worker_id,
        "domain": request.domain.as_ref().map(DomainId::as_str),
        "session_id": request.session_id,
    })
}

/// The part of every worker call: the lease.
pub(super) fn lease(lease: &Lease) -> Map<String, Value> {
    let mut body = Map::new();
    body.insert("lease_token".to_owned(), json!(lease.lease_token));
    body.insert("domain".to_owned(), json!(lease.domain.as_str()));
    body
}

pub(super) fn heartbeat(domain: &DomainId, session_id: Uuid, leases: &[&Lease]) -> Value {
    let leases: Vec<Value> = leases
        .iter()
        .map(|lease| json!({"task_id": lease.task_id, "lease_token": lease.lease_token}))
        .collect();
    json!({"session_id": session_id, "domain": domain.as_str(), "leases": leases})
}

fn task_error(error: &TaskError) -> Value {
    json!({
        "domain": error.domain,
        "code": error.code,
        "message": error.message,
        "retryable": error.retryable,
        "fault": error.fault.as_str(),
        "details": error.details,
    })
}

pub(super) fn progress(held: &Lease, progress: &Progress) -> Value {
    let mut report = Map::new();
    report.insert("percent".to_owned(), json!(progress.percent));
    put(
        &mut report,
        "milestone",
        progress.milestone.as_ref().map(|v| json!(v)),
    );
    put(
        &mut report,
        "completed",
        progress.completed.map(|v| json!(v)),
    );
    put(&mut report, "total", progress.total.map(|v| json!(v)));
    put(
        &mut report,
        "stage",
        progress.stage.as_ref().map(|v| json!(v)),
    );
    put(&mut report, "eta", progress.eta.map(rfc3339));
    let mut body = lease(held);
    body.insert("progress".to_owned(), Value::Object(report));
    Value::Object(body)
}

pub(super) fn entry(held: &Lease, entry: &NewEntry) -> Value {
    let mut body = lease(held);
    body.insert("type".to_owned(), json!(entry.entry_type));
    body.insert("data".to_owned(), entry.data.clone());
    Value::Object(body)
}

pub(super) fn complete(held: &Lease, result: &TaskResult) -> Value {
    let warnings: Vec<Value> = result
        .warnings
        .iter()
        .map(|warning| json!({"code": warning.code, "message": warning.message}))
        .collect();
    let mut outcome = Map::new();
    outcome.insert("code".to_owned(), json!(result.code.as_str()));
    put(&mut outcome, "output", result.output.clone());
    put(&mut outcome, "error", result.error.as_ref().map(task_error));
    outcome.insert("warnings".to_owned(), Value::Array(warnings));
    let mut body = lease(held);
    body.insert("result".to_owned(), Value::Object(outcome));
    Value::Object(body)
}

pub(super) fn fail(held: &Lease, error: &TaskError) -> Value {
    let mut body = lease(held);
    body.insert("error".to_owned(), task_error(error));
    Value::Object(body)
}

pub(super) fn release(held: &Lease, request: &ReleaseRequest) -> Value {
    let mut body = lease(held);
    put(&mut body, "delay_secs", request.delay.map(secs));
    put(
        &mut body,
        "reason",
        request.reason.as_ref().map(|v| json!(v)),
    );
    Value::Object(body)
}

pub(super) fn wait(held: &Lease, group: &WaitGroup) -> Value {
    let conditions: Vec<Value> = group
        .conditions
        .iter()
        .map(|condition| {
            let mut item = Map::new();
            item.insert("kind".to_owned(), json!(condition.spec.kind().as_str()));
            put(&mut item, "key", condition.key.as_ref().map(|v| json!(v)));
            match &condition.spec {
                WaitSpec::Timer { resume_at } => {
                    item.insert("resume_at".to_owned(), rfc3339(*resume_at));
                }
                WaitSpec::Event {
                    event_type,
                    subject,
                    expression,
                } => {
                    item.insert("event_type".to_owned(), json!(event_type));
                    put(&mut item, "subject", subject.as_ref().map(|v| json!(v)));
                    put(
                        &mut item,
                        "expression",
                        expression.as_ref().map(|v| json!(v)),
                    );
                }
                WaitSpec::Input { schema, prompt } => {
                    put(&mut item, "schema", schema.clone());
                    put(&mut item, "prompt", prompt.as_ref().map(|v| json!(v)));
                }
                // The engine refuses a kind it does not know.
                WaitSpec::Children | WaitSpec::Unknown => {}
            }
            Value::Object(item)
        })
        .collect();
    let mut body = lease(held);
    body.insert("mode".to_owned(), json!(group.mode.as_str()));
    body.insert("conditions".to_owned(), Value::Array(conditions));
    if let Some(timeout) = &group.timeout {
        body.insert(
            "timeout".to_owned(),
            json!({"at": rfc3339(timeout.at), "action": timeout.action.as_str()}),
        );
    }
    Value::Object(body)
}

// ---------------------------------------------------------------------------
// Answers
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ErrorWire {
    #[serde(default)]
    domain: String,
    code: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    retryable: bool,
    #[serde(default)]
    fault: String,
    #[serde(default)]
    details: Option<Value>,
}

#[derive(Deserialize)]
struct WarningWire {
    code: String,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct ResultWire {
    code: String,
    #[serde(default)]
    output: Option<Value>,
    #[serde(default)]
    error: Option<ErrorWire>,
    #[serde(default)]
    warnings: Vec<WarningWire>,
}

#[derive(Deserialize)]
struct ProgressWire {
    percent: u8,
    #[serde(default)]
    milestone: Option<String>,
    #[serde(default)]
    completed: Option<u64>,
    #[serde(default)]
    total: Option<u64>,
    #[serde(default)]
    stage: Option<String>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    eta: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    reported_at: Option<OffsetDateTime>,
}

#[derive(Deserialize)]
struct PauseWire {
    root_id: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    paused_at: OffsetDateTime,
    paused_by: Uuid,
    #[serde(default)]
    reason: String,
}

#[derive(Deserialize)]
struct AssignmentWire {
    assignee_subject: Uuid,
    worker_id: String,
    #[serde(with = "time::serde::rfc3339")]
    claimed_at: OffsetDateTime,
    lease_epoch: i64,
}

/// A task.
#[derive(Deserialize)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the shape of the task on the wire"
)]
pub(super) struct TaskWire {
    id: Uuid,
    #[serde(rename = "type")]
    task_type: String,
    queue: String,
    owner_tenant_id: Uuid,
    #[serde(default)]
    owner_id: Option<Uuid>,
    created_by: Uuid,
    #[serde(default)]
    name: Option<String>,
    state: String,
    urgency: String,
    priority: i32,
    cancellable: bool,
    #[serde(default)]
    cancel_requested: bool,
    #[serde(default)]
    pause: Option<PauseWire>,
    #[serde(default)]
    attempt: u32,
    #[serde(default)]
    retry_count: u32,
    #[serde(default, with = "time::serde::rfc3339::option")]
    run_after: Option<OffsetDateTime>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    sla_deadline: Option<OffsetDateTime>,
    #[serde(default)]
    parent_task_id: Option<Uuid>,
    #[serde(default)]
    wait_for_children: bool,
    #[serde(default)]
    propagate_cancel: bool,
    #[serde(default)]
    max_active_children: Option<u32>,
    #[serde(default)]
    assignment: Option<AssignmentWire>,
    #[serde(default)]
    input: Option<Value>,
    #[serde(default)]
    context: Option<Value>,
    #[serde(default)]
    progress: Option<ProgressWire>,
    #[serde(default)]
    result: Option<ResultWire>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    updated_at: OffsetDateTime,
    #[serde(default, with = "time::serde::rfc3339::option")]
    terminal_at: Option<OffsetDateTime>,
}

impl TaskWire {
    pub(super) fn decode(self) -> Task {
        Task {
            id: self.id,
            task_type: self.task_type,
            queue: self.queue,
            owner_tenant_id: self.owner_tenant_id,
            owner_id: self.owner_id,
            created_by: self.created_by,
            name: self.name,
            state: TaskState::parse(&self.state),
            urgency: Urgency::parse(&self.urgency),
            priority: self.priority,
            cancellable: self.cancellable,
            cancel_requested: self.cancel_requested,
            pause: self.pause.map(|pause| PauseInfo {
                root_id: pause.root_id,
                paused_at: pause.paused_at,
                paused_by: pause.paused_by,
                reason: pause.reason,
            }),
            attempt: self.attempt,
            retry_count: self.retry_count,
            run_after: self.run_after,
            sla_deadline: self.sla_deadline,
            parent_task_id: self.parent_task_id,
            wait_for_children: self.wait_for_children,
            propagate_cancel: self.propagate_cancel,
            max_active_children: self.max_active_children,
            assignment: self.assignment.map(|assignment| Assignment {
                assignee_subject: assignment.assignee_subject,
                worker_id: assignment.worker_id,
                claimed_at: assignment.claimed_at,
                lease_epoch: assignment.lease_epoch,
            }),
            input: self.input,
            context: self.context,
            progress: self.progress.map(|progress| Progress {
                percent: progress.percent,
                milestone: progress.milestone,
                completed: progress.completed,
                total: progress.total,
                stage: progress.stage,
                eta: progress.eta,
                reported_at: progress.reported_at,
            }),
            result: self.result.map(|result| TaskResult {
                code: TaskResultCode::parse(&result.code),
                output: result.output,
                error: result.error.map(|error| TaskError {
                    domain: error.domain,
                    code: error.code,
                    message: error.message,
                    retryable: error.retryable,
                    fault: Fault::parse(&error.fault),
                    details: error.details,
                }),
                warnings: result
                    .warnings
                    .into_iter()
                    .map(|warning| TaskWarning {
                        code: warning.code,
                        message: warning.message,
                    })
                    .collect(),
            }),
            created_at: self.created_at,
            updated_at: self.updated_at,
            terminal_at: self.terminal_at,
        }
    }
}

/// A page of something, as every list of the platform answers it.
///
/// `page_info` must be there. An answer in another shape is refused: read
/// with a default, it would look like a last page, and a caller would
/// stop after the first page with no error.
#[derive(Deserialize)]
pub(super) struct PageWire<T> {
    items: Vec<T>,
    page_info: PageInfoWire,
}

#[derive(Deserialize)]
struct PageInfoWire {
    #[serde(default)]
    next_cursor: Option<String>,
    limit: u64,
}

impl<T> PageWire<T> {
    pub(super) fn decode<M>(self, item: impl Fn(T) -> M) -> Page<M> {
        Page {
            items: self.items.into_iter().map(item).collect(),
            next_cursor: self.page_info.next_cursor,
            limit: u32::try_from(self.page_info.limit).unwrap_or(u32::MAX),
        }
    }
}

#[derive(Deserialize)]
pub(super) struct CountWire {
    count: u64,
    #[serde(default)]
    capped: bool,
}

impl CountWire {
    pub(super) fn decode(self) -> TaskCount {
        TaskCount {
            count: self.count,
            capped: self.capped,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct NotesWire {
    #[serde(default)]
    text: String,
    version: u64,
    #[serde(default)]
    updated_by: Option<Uuid>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    updated_at: Option<OffsetDateTime>,
}

impl NotesWire {
    pub(super) fn version(&self) -> u64 {
        self.version
    }

    /// The notes; `None` for a task that has none yet.
    pub(super) fn decode(self) -> Option<TaskNotes> {
        Some(TaskNotes {
            text: self.text,
            version: self.version,
            updated_by: self.updated_by?,
            updated_at: self.updated_at?,
        })
    }
}

#[derive(Deserialize)]
pub(super) struct EventWire {
    id: Uuid,
    task_id: Uuid,
    sequence: u64,
    event_type: String,
    #[serde(default)]
    actor: Option<Uuid>,
    #[serde(with = "time::serde::rfc3339")]
    occurred_at: OffsetDateTime,
    #[serde(default)]
    data: Value,
}

impl EventWire {
    pub(super) fn decode(self) -> TaskEvent {
        TaskEvent {
            id: self.id,
            task_id: self.task_id,
            sequence: self.sequence,
            event_type: TaskEventType::parse(&self.event_type),
            actor: self.actor,
            occurred_at: self.occurred_at,
            data: self.data,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct EntryWire {
    id: Uuid,
    task_id: Uuid,
    #[serde(rename = "type")]
    entry_type: String,
    #[serde(default)]
    data: Value,
    #[serde(default)]
    attempt: u32,
    created_by: Uuid,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

impl EntryWire {
    pub(super) fn decode(self) -> TaskEntry {
        TaskEntry {
            id: self.id,
            task_id: self.task_id,
            entry_type: self.entry_type,
            data: self.data,
            attempt: self.attempt,
            created_by: self.created_by,
            created_at: self.created_at,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct WaitWire {
    id: Uuid,
    task_id: Uuid,
    #[serde(default)]
    key: Option<String>,
    kind: String,
    state: String,
    #[serde(default, with = "time::serde::rfc3339::option")]
    resume_at: Option<OffsetDateTime>,
    #[serde(default)]
    resolved_data: Option<Value>,
    #[serde(default)]
    resolved_by: Option<Uuid>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    resolved_at: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339")]
    created_at: OffsetDateTime,
}

impl WaitWire {
    pub(super) fn decode(self) -> WaitConditionInfo {
        let kind = WaitKind::parse(&self.kind);
        // The list carries the data of a timer only; the other kinds
        // belong to a later phase.
        let spec = match (kind, self.resume_at) {
            (WaitKind::Timer, Some(resume_at)) => WaitSpec::Timer { resume_at },
            (WaitKind::Event, _) => WaitSpec::Event {
                event_type: String::new(),
                subject: None,
                expression: None,
            },
            (WaitKind::Input, _) => WaitSpec::Input {
                schema: None,
                prompt: None,
            },
            (WaitKind::Children, _) => WaitSpec::Children,
            // A kind of a newer engine, or a timer without its time.
            _ => WaitSpec::Unknown,
        };
        WaitConditionInfo {
            id: self.id,
            task_id: self.task_id,
            key: self.key,
            kind,
            state: WaitConditionState::parse(&self.state),
            spec,
            resolved_data: self.resolved_data,
            resolved_by: self.resolved_by,
            resolved_at: self.resolved_at,
            created_at: self.created_at,
        }
    }
}

#[derive(Deserialize)]
struct VerifiedWire {
    resource_type: String,
    resource_id: String,
    action: String,
}

#[derive(Deserialize)]
pub(super) struct LookupWire {
    active: bool,
    created_by: Uuid,
    #[serde(default)]
    owner_id: Option<Uuid>,
    owner_tenant_id: Uuid,
    #[serde(default)]
    verified_actions: Vec<VerifiedWire>,
    #[serde(default, with = "time::serde::rfc3339::option")]
    verified_until: Option<OffsetDateTime>,
}

impl LookupWire {
    pub(super) fn decode(self) -> TaskLookup {
        TaskLookup {
            active: self.active,
            created_by: self.created_by,
            owner_id: self.owner_id,
            owner_tenant_id: self.owner_tenant_id,
            verified_actions: self
                .verified_actions
                .into_iter()
                .map(|action| VerifiedAction {
                    resource_type: action.resource_type,
                    resource_id: action.resource_id,
                    action: action.action,
                })
                .collect(),
            verified_until: self.verified_until,
        }
    }
}

#[derive(Deserialize)]
struct StateCountWire {
    state: String,
    count: u64,
}

#[derive(Deserialize)]
struct HoldWire {
    #[serde(with = "time::serde::rfc3339")]
    held_at: OffsetDateTime,
    held_by: Uuid,
    #[serde(default)]
    reason: String,
}

#[derive(Deserialize)]
pub(super) struct QueueWire {
    id: String,
    kind: String,
    order: String,
    #[serde(default)]
    depth: u64,
    #[serde(default)]
    running: u64,
    #[serde(default)]
    max_concurrency: Option<u32>,
    #[serde(default)]
    max_concurrency_per_tenant: Option<u32>,
    #[serde(default)]
    max_depth: Option<u64>,
    #[serde(default)]
    max_depth_per_tenant: Option<u64>,
    #[serde(default)]
    states: Vec<StateCountWire>,
    #[serde(default)]
    hold: Option<HoldWire>,
    #[serde(default)]
    domains: Vec<String>,
}

impl QueueWire {
    pub(super) fn decode(self) -> QueueInfo {
        QueueInfo {
            id: self.id,
            kind: QueueKind::parse(&self.kind),
            order: QueueOrder::parse(&self.order),
            depth: self.depth,
            running: self.running,
            max_concurrency: self.max_concurrency,
            max_concurrency_per_tenant: self.max_concurrency_per_tenant,
            max_depth: self.max_depth,
            max_depth_per_tenant: self.max_depth_per_tenant,
            states: self
                .states
                .into_iter()
                .map(|count| StateCount {
                    state: TaskState::parse(&count.state),
                    count: count.count,
                })
                .collect(),
            hold: self.hold.map(|hold| QueueHold {
                held_at: hold.held_at,
                held_by: hold.held_by,
                reason: hold.reason,
            }),
            domains: self.domains,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct QueueListWire {
    pub(super) items: Vec<QueueWire>,
}

#[derive(Deserialize)]
struct LeaseWire {
    lease_token: Uuid,
    lease_epoch: i64,
    #[serde(default)]
    attempt: u32,
    #[serde(with = "time::serde::rfc3339")]
    deadline: OffsetDateTime,
}

#[derive(Deserialize)]
struct ClaimWire {
    task: TaskWire,
    lease: LeaseWire,
    #[serde(default)]
    resolved_waits: Vec<WaitWire>,
}

#[derive(Deserialize)]
pub(super) struct RegisteredWire {
    task: TaskWire,
    #[serde(default)]
    lease: Option<LeaseWire>,
    #[serde(default)]
    session_id: Option<Uuid>,
    domain: String,
}

impl RegisteredWire {
    pub(super) fn decode(self, replayed: bool) -> Registered {
        let task = self.task.decode();
        // A lease always comes with its session.
        let lease = self
            .lease
            .zip(self.session_id)
            .map(|(lease, session_id)| Lease {
                task_id: task.id,
                domain: DomainId(self.domain),
                session_id,
                lease_token: lease.lease_token,
                lease_epoch: lease.lease_epoch,
                attempt: lease.attempt,
                deadline: lease.deadline,
                lost: CancellationToken::new(),
            });
        Registered {
            task,
            lease,
            replayed,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct ClaimedWire {
    #[serde(default)]
    session_id: Option<Uuid>,
    #[serde(default)]
    retry_after_ms: Option<u64>,
    #[serde(default)]
    heartbeat_interval_secs: Option<u64>,
    domain: String,
    #[serde(default)]
    claims: Vec<ClaimWire>,
}

impl ClaimedWire {
    pub(super) fn decode(self) -> Claimed {
        let session_id = self.session_id;
        let domain = DomainId(self.domain);
        let claims = self
            .claims
            .into_iter()
            .map(|claim| {
                let task = claim.task.decode();
                let lease = Lease {
                    task_id: task.id,
                    domain: domain.clone(),
                    // An answer with tasks always names their session.
                    session_id: session_id.unwrap_or_else(Uuid::nil),
                    lease_token: claim.lease.lease_token,
                    lease_epoch: claim.lease.lease_epoch,
                    attempt: claim.lease.attempt,
                    deadline: claim.lease.deadline,
                    lost: CancellationToken::new(),
                };
                Claim {
                    task,
                    lease,
                    resolved_waits: claim
                        .resolved_waits
                        .into_iter()
                        .map(WaitWire::decode)
                        .collect(),
                }
            })
            .collect();
        Claimed {
            session_id,
            domain,
            heartbeat_interval: self
                .heartbeat_interval_secs
                .map(std::time::Duration::from_secs),
            claims,
            retry_after: self.retry_after_ms.map(std::time::Duration::from_millis),
        }
    }
}

#[derive(Deserialize)]
struct BeatLeaseWire {
    task_id: Uuid,
    status: String,
    #[serde(default)]
    pause_requested: bool,
    #[serde(default)]
    cancel_requested: bool,
}

#[derive(Deserialize)]
pub(super) struct BeatWire {
    #[serde(with = "time::serde::rfc3339")]
    session_deadline: OffsetDateTime,
    /// Not there in the answer of an engine that is older than this
    /// client: the worker then keeps the pace it has.
    #[serde(default)]
    heartbeat_interval_secs: Option<u64>,
    #[serde(default)]
    leases: Vec<BeatLeaseWire>,
}

impl BeatWire {
    pub(super) fn decode(self) -> HeartbeatOutcome {
        HeartbeatOutcome {
            session_deadline: self.session_deadline,
            heartbeat_interval: self
                .heartbeat_interval_secs
                .map(std::time::Duration::from_secs),
            leases: self
                .leases
                .into_iter()
                .map(|lease| LeaseHeartbeat {
                    task_id: lease.task_id,
                    // Anything but `active` means: stop the work.
                    status: if lease.status == "active" {
                        LeaseStatus::Active {
                            pause_requested: lease.pause_requested,
                            cancel_requested: lease.cancel_requested,
                        }
                    } else {
                        LeaseStatus::Lost
                    },
                })
                .collect(),
        }
    }
}

#[cfg(test)]
#[path = "wire_tests.rs"]
mod wire_tests;
