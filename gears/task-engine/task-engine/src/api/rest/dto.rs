//! The JSON shapes of the REST API and their mapping to the SDK models.

use std::time::Duration;

use serde_json::Value;
use task_engine_sdk::{
    Assignment, BackoffKind, CancelMode, CancelRequest, Claim, ClaimRequest, Claimed,
    DependencyMode, DetailLevel, DomainId, Fault, HeartbeatOutcome, Lease, LeaseStatus, NewEntry,
    NewTask, NotesUpdate, Page, ParentLink, PauseInfo, Predecessor, PredecessorFailureAction,
    Predecessors, Progress, QueueInfo, RegisterRequest, Registered, ReleaseRequest, RetryPolicy,
    Task, TaskCount, TaskEntry, TaskError, TaskEvent, TaskLookup, TaskNotes, TaskResult,
    TaskResultCode, TaskWarning, Timeouts, Urgency, WaitCondition, WaitConditionInfo, WaitGroup,
    WaitMode, WaitSpec, WaitTimeout, WaitTimeoutAction,
};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use toolkit_canonical_errors::CanonicalError;
use uuid::Uuid;

use crate::domain::dispatch::DEFAULT_DOMAIN;
use crate::domain::error::DomainError;

/// Reads the wire name of a closed enum; a name the engine does not know
/// is an invalid argument.
macro_rules! named {
    ($ty:ty, $field:literal, $value:expr) => {{
        let parsed = <$ty>::parse($value);
        if parsed.is_known() {
            Ok(parsed)
        } else {
            Err(CanonicalError::from(DomainError::invalid(
                $field,
                format!("`{}` is not a known value", $value),
            )))
        }
    }};
}

fn secs(value: Option<u64>) -> Option<Duration> {
    value.map(Duration::from_secs)
}

// ---------------------------------------------------------------------------
// Tasks
// ---------------------------------------------------------------------------

/// How a failed attempt is tried again.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineRetryPolicyDto)]
pub struct RetryPolicyDto {
    /// Retries after the first attempt.
    pub max_retries: u32,
    /// `fixed`, `linear` or `exponential`.
    pub backoff: String,
    /// The first delay, in seconds.
    pub base_delay_secs: u64,
    /// The longest delay, in seconds.
    pub max_delay_secs: u64,
    /// Spread the delays at random.
    #[serde(default)]
    pub jitter: bool,
}

/// Time limits of a task, in seconds.
#[derive(Debug, Clone, Default)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineTimeoutsDto)]
#[allow(
    clippy::struct_field_names,
    reason = "every limit is a number of seconds, and the name says so on the wire"
)]
pub struct TimeoutsDto {
    /// The longest time in a queue.
    pub queue_secs: Option<u64>,
    /// The longest time between claim and start.
    pub assignment_secs: Option<u64>,
    /// The longest time of one attempt.
    pub execution_secs: Option<u64>,
    /// The longest time from creation to the end.
    pub lifetime_secs: Option<u64>,
}

/// A task that must end before this one starts (p2).
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEnginePredecessorDto)]
pub struct PredecessorDto {
    /// The earlier task.
    pub task_id: Uuid,
    /// `cancel` or `ignore`.
    #[serde(default = "default_on_failure")]
    pub on_failure: String,
}

fn default_on_failure() -> String {
    PredecessorFailureAction::Cancel.as_str().to_owned()
}

/// A request to create a task. The idempotency key travels in the
/// `Idempotency-Key` header.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineCreateTaskReq)]
pub struct CreateTaskReq {
    /// The GTS identifier of the task type.
    #[serde(rename = "type")]
    pub task_type: String,
    /// The GTS identifier of the queue; the default queue when absent.
    pub queue: Option<String>,
    /// The input of the handler, checked against the schema of the type.
    #[serde(default)]
    pub input: Value,
    /// A name for people.
    pub name: Option<String>,
    /// The owner, when it is not the caller.
    pub owner_id: Option<Uuid>,
    /// `normal` or `critical`.
    pub urgency: Option<String>,
    /// Higher runs first inside one urgency.
    pub priority: Option<i32>,
    /// Do not run before this time.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub run_after: Option<OffsetDateTime>,
    /// Whether the task can be cancelled. Default `true`.
    pub cancellable: Option<bool>,
    /// Overrides the retry rule of the type.
    pub retry_policy: Option<RetryPolicyDto>,
    /// Overrides the time limits of the type.
    pub timeouts: Option<TimeoutsDto>,
    /// When the task should be finished.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub sla_deadline: Option<OffsetDateTime>,
    /// The parent task (p2).
    pub parent_task_id: Option<Uuid>,
    /// The lease of the parent task (p2).
    pub parent_lease_token: Option<Uuid>,
    /// The task waits for its children (p2).
    pub wait_for_children: Option<bool>,
    /// A cancel reaches the children (p2).
    pub propagate_cancel: Option<bool>,
    /// `all` or `any` of `predecessors` (p2).
    pub predecessor_mode: Option<String>,
    /// Tasks that must end first (p2).
    pub predecessors: Option<Vec<PredecessorDto>>,
    /// How many children may be active at once (p2).
    pub max_active_children: Option<u32>,
}

impl CreateTaskReq {
    /// The SDK request.
    ///
    /// # Errors
    ///
    /// An enum name the engine does not know, or half of a parent link.
    pub fn into_new_task(self, idempotency_key: Option<String>) -> Result<NewTask, CanonicalError> {
        let mut task = NewTask::new(self.task_type, self.input);
        task.queue = self.queue;
        task.idempotency_key = idempotency_key;
        task.name = self.name;
        task.owner_id = self.owner_id;
        if let Some(urgency) = &self.urgency {
            task.urgency = named!(Urgency, "urgency", urgency)?;
        }
        task.priority = self.priority;
        task.run_after = self.run_after;
        task.cancellable = self.cancellable.unwrap_or(true);
        if let Some(policy) = self.retry_policy {
            task.retry_policy = Some(RetryPolicy {
                max_retries: policy.max_retries,
                backoff: named!(BackoffKind, "retry_policy.backoff", &policy.backoff)?,
                base_delay: Duration::from_secs(policy.base_delay_secs),
                max_delay: Duration::from_secs(policy.max_delay_secs),
                jitter: policy.jitter,
            });
        }
        if let Some(timeouts) = self.timeouts {
            task.timeouts = Timeouts {
                queue: secs(timeouts.queue_secs),
                assignment: secs(timeouts.assignment_secs),
                execution: secs(timeouts.execution_secs),
                lifetime: secs(timeouts.lifetime_secs),
            };
        }
        task.sla_deadline = self.sla_deadline;
        task.parent = match (self.parent_task_id, self.parent_lease_token) {
            (Some(parent_task_id), Some(parent_lease_token)) => Some(ParentLink {
                parent_task_id,
                parent_lease_token,
            }),
            (None, None) => None,
            _ => {
                return Err(DomainError::invalid(
                    "parent_task_id",
                    "`parent_task_id` and `parent_lease_token` come together",
                )
                .into());
            }
        };
        task.wait_for_children = self.wait_for_children.unwrap_or(false);
        task.propagate_cancel = self.propagate_cancel.unwrap_or(true);
        if let Some(predecessors) = self.predecessors {
            let mode = self
                .predecessor_mode
                .as_deref()
                .unwrap_or(DependencyMode::All.as_str());
            let mut tasks = Vec::with_capacity(predecessors.len());
            for predecessor in predecessors {
                tasks.push(Predecessor {
                    task_id: predecessor.task_id,
                    on_failure: named!(
                        PredecessorFailureAction,
                        "predecessors.on_failure",
                        &predecessor.on_failure
                    )?,
                });
            }
            task.predecessors = Some(Predecessors {
                mode: named!(DependencyMode, "predecessor_mode", mode)?,
                tasks,
            });
        }
        task.max_active_children = self.max_active_children;
        Ok(task)
    }
}

/// The error of a failed task.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request, response)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineTaskErrorDto)]
pub struct TaskErrorDto {
    /// Who defines the code; the gear of the handler.
    #[serde(default)]
    pub domain: String,
    /// A stable code.
    pub code: String,
    /// A text for people.
    #[serde(default)]
    pub message: String,
    /// Whether another attempt may succeed.
    #[serde(default)]
    pub retryable: bool,
    /// `task` or `worker`.
    #[serde(default = "default_fault")]
    pub fault: String,
    /// More data about the error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

fn default_fault() -> String {
    Fault::Task.as_str().to_owned()
}

impl TaskErrorDto {
    fn into_model(self) -> Result<TaskError, CanonicalError> {
        Ok(TaskError {
            domain: self.domain,
            code: self.code,
            message: self.message,
            retryable: self.retryable,
            fault: named!(Fault, "error.fault", &self.fault)?,
            details: self.details,
        })
    }
}

impl From<TaskError> for TaskErrorDto {
    fn from(error: TaskError) -> Self {
        Self {
            domain: error.domain,
            code: error.code,
            message: error.message,
            retryable: error.retryable,
            fault: error.fault.as_str().to_owned(),
            details: error.details,
        }
    }
}

/// A warning of a task that ended well.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request, response)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineTaskWarningDto)]
pub struct TaskWarningDto {
    /// A stable code.
    pub code: String,
    /// A text for people.
    #[serde(default)]
    pub message: String,
}

/// How a task ended.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request, response)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineTaskResultDto)]
pub struct TaskResultDto {
    /// `success`, `warning`, `error`, `cancelled`, `timed_out`, ...
    pub code: String,
    /// What the handler returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
    /// Why the task failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<TaskErrorDto>,
    /// Warnings of the handler.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<TaskWarningDto>,
}

impl TaskResultDto {
    fn into_model(self) -> Result<TaskResult, CanonicalError> {
        Ok(TaskResult {
            code: named!(TaskResultCode, "result.code", &self.code)?,
            output: self.output,
            error: self.error.map(TaskErrorDto::into_model).transpose()?,
            warnings: self
                .warnings
                .into_iter()
                .map(|warning| TaskWarning {
                    code: warning.code,
                    message: warning.message,
                })
                .collect(),
        })
    }
}

impl From<TaskResult> for TaskResultDto {
    fn from(result: TaskResult) -> Self {
        Self {
            code: result.code.as_str().to_owned(),
            output: result.output,
            error: result.error.map(TaskErrorDto::from),
            warnings: result
                .warnings
                .into_iter()
                .map(|warning| TaskWarningDto {
                    code: warning.code,
                    message: warning.message,
                })
                .collect(),
        }
    }
}

/// How far a task is.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request, response)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineProgressDto)]
pub struct ProgressDto {
    /// 0 to 100.
    pub percent: u8,
    /// The last milestone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub milestone: Option<String>,
    /// Units done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed: Option<u64>,
    /// Units in all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<u64>,
    /// The current stage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    /// When the handler expects to finish.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub eta: Option<OffsetDateTime>,
    /// When the engine took the report. Set by the engine.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub reported_at: Option<OffsetDateTime>,
}

impl From<Progress> for ProgressDto {
    fn from(progress: Progress) -> Self {
        Self {
            percent: progress.percent,
            milestone: progress.milestone,
            completed: progress.completed,
            total: progress.total,
            stage: progress.stage,
            eta: progress.eta,
            reported_at: progress.reported_at,
        }
    }
}

impl From<ProgressDto> for Progress {
    fn from(progress: ProgressDto) -> Self {
        Self {
            percent: progress.percent,
            milestone: progress.milestone,
            completed: progress.completed,
            total: progress.total,
            stage: progress.stage,
            eta: progress.eta,
            // The engine sets the time of a report.
            reported_at: None,
        }
    }
}

/// The pause of a task.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEnginePauseDto)]
pub struct PauseDto {
    /// The task the pause was asked for.
    pub root_id: Uuid,
    /// When.
    #[serde(with = "time::serde::rfc3339")]
    pub paused_at: OffsetDateTime,
    /// Who.
    pub paused_by: Uuid,
    /// Why.
    pub reason: String,
}

impl From<PauseInfo> for PauseDto {
    fn from(pause: PauseInfo) -> Self {
        Self {
            root_id: pause.root_id,
            paused_at: pause.paused_at,
            paused_by: pause.paused_by,
            reason: pause.reason,
        }
    }
}

/// Who holds a task.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineAssignmentDto)]
pub struct AssignmentDto {
    /// The subject of the worker.
    pub assignee_subject: Uuid,
    /// The name the worker gave itself.
    pub worker_id: String,
    /// When it claimed the task.
    #[serde(with = "time::serde::rfc3339")]
    pub claimed_at: OffsetDateTime,
    /// Grows with every claim of the task.
    pub lease_epoch: i64,
}

impl From<Assignment> for AssignmentDto {
    fn from(assignment: Assignment) -> Self {
        Self {
            assignee_subject: assignment.assignee_subject,
            worker_id: assignment.worker_id,
            claimed_at: assignment.claimed_at,
            lease_epoch: assignment.lease_epoch,
        }
    }
}

/// A task.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineTaskDto)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "the shape of the task on the wire"
)]
pub struct TaskDto {
    /// The identifier (UUID v7).
    pub id: Uuid,
    /// The GTS identifier of the task type.
    #[serde(rename = "type")]
    pub task_type: String,
    /// The GTS identifier of the queue.
    pub queue: String,
    /// The tenant that owns the task.
    pub owner_tenant_id: Uuid,
    /// The owner, when it is not the creator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<Uuid>,
    /// Who created the task.
    pub created_by: Uuid,
    /// A name for people.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The state of the task.
    pub state: String,
    /// `normal` or `critical`.
    pub urgency: String,
    /// Higher runs first inside one urgency.
    pub priority: i32,
    /// Whether the task can be cancelled.
    pub cancellable: bool,
    /// A cancel waits for the worker.
    pub cancel_requested: bool,
    /// The pause, while the task is paused.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pause: Option<PauseDto>,
    /// The number of the current attempt.
    pub attempt: u32,
    /// How many times the task was tried again.
    pub retry_count: u32,
    /// Not before this time.
    #[serde(
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub run_after: Option<OffsetDateTime>,
    /// When the task should be finished.
    #[serde(
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub sla_deadline: Option<OffsetDateTime>,
    /// The parent task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_task_id: Option<Uuid>,
    /// The task waits for its children before it ends.
    pub wait_for_children: bool,
    /// A cancel of the task reaches its children.
    pub propagate_cancel: bool,
    /// How many children may be active at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_active_children: Option<u32>,
    /// Who holds the task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignment: Option<AssignmentDto>,
    /// The input; absent in the short views.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    /// The context of the task; absent in the short views.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<Value>,
    /// The last progress report.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub progress: Option<ProgressDto>,
    /// How the task ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<TaskResultDto>,
    /// When the task was created.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// When the task last changed.
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    /// When the task ended.
    #[serde(
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub terminal_at: Option<OffsetDateTime>,
}

impl From<Task> for TaskDto {
    fn from(task: Task) -> Self {
        Self {
            id: task.id,
            task_type: task.task_type,
            queue: task.queue,
            owner_tenant_id: task.owner_tenant_id,
            owner_id: task.owner_id,
            created_by: task.created_by,
            name: task.name,
            state: task.state.as_str().to_owned(),
            urgency: task.urgency.as_str().to_owned(),
            priority: task.priority,
            cancellable: task.cancellable,
            cancel_requested: task.cancel_requested,
            pause: task.pause.map(PauseDto::from),
            attempt: task.attempt,
            retry_count: task.retry_count,
            run_after: task.run_after,
            sla_deadline: task.sla_deadline,
            parent_task_id: task.parent_task_id,
            wait_for_children: task.wait_for_children,
            propagate_cancel: task.propagate_cancel,
            max_active_children: task.max_active_children,
            assignment: task.assignment.map(AssignmentDto::from),
            input: task.input,
            context: task.context,
            progress: task.progress.map(ProgressDto::from),
            result: task.result.map(TaskResultDto::from),
            created_at: task.created_at,
            updated_at: task.updated_at,
            terminal_at: task.terminal_at,
        }
    }
}

/// A page as every list of the platform answers it: the items, and in
/// `page_info` the cursor of the next page and the size of a page.
///
/// The lists of the engine page forward only, so `prev_cursor` is never
/// set.
#[must_use]
pub fn page_of<T, D: From<T>>(page: Page<T>) -> toolkit_odata::Page<D> {
    toolkit_odata::Page {
        items: page.items.into_iter().map(D::from).collect(),
        page_info: toolkit_odata::PageInfo {
            next_cursor: page.next_cursor,
            prev_cursor: None,
            limit: u64::from(page.limit),
        },
    }
}

/// How many tasks a search would return.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineTaskCountDto)]
pub struct TaskCountDto {
    /// The number of tasks, up to the cap.
    pub count: u64,
    /// `true` when there are more tasks than `count`.
    pub capped: bool,
}

impl From<TaskCount> for TaskCountDto {
    fn from(count: TaskCount) -> Self {
        Self {
            count: count.count,
            capped: count.capped,
        }
    }
}

/// The query of a search or of a count.
///
/// The `OData` options of the platform (`$filter`, `$orderby`, `$select`,
/// `$top`, `$skiptoken`) are read and checked by the extractor of the
/// platform. The parameters of the engine alone (`view`, `from`, `to`)
/// are read here, and so are the two texts the engine reads in its own
/// words: the filter and the cursor.
#[derive(Debug, Clone)]
pub struct SearchRequest {
    /// What the extractor of the platform read.
    pub odata: toolkit_odata::ODataQuery,
    /// What the engine read.
    pub params: SearchParams,
}

impl<S: Send + Sync> axum::extract::FromRequestParts<S> for SearchRequest {
    type Rejection = CanonicalError;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let axum::extract::Query(pairs) =
            axum::extract::Query::<Vec<(String, String)>>::from_request_parts(parts, state)
                .await
                .map_err(|error| DomainError::invalid("query", error.to_string()))?;
        // The extractor parses the filter, and the parser must not be
        // given a text that nests too deep: the check comes first.
        for (_, filter) in pairs.iter().filter(|(name, _)| name == "$filter") {
            crate::domain::search::check_shape(filter.trim())?;
        }
        // Refuses the `OData` options it does not take, an option given
        // twice, a sort order next to a cursor and a page size of zero.
        let odata = toolkit::api::odata::extract_odata_query(parts, state).await?;
        Ok(Self {
            odata,
            params: SearchParams::read(pairs)?,
        })
    }
}

/// What a search or a count takes next to the `OData` options the
/// extractor of the platform reads, see [`SearchRequest`].
#[derive(Debug, Clone, Default)]
pub struct SearchParams {
    /// The `$filter`, as it was sent.
    pub filter: Option<String>,
    /// Tasks created at or after this time.
    pub from: Option<OffsetDateTime>,
    /// Tasks created at or before this time.
    pub to: Option<OffsetDateTime>,
    /// `tiny`, `short`, `long` or `full`.
    pub view: Option<String>,
    /// The cursor of the page before (`cursor` or `$skiptoken`).
    pub cursor: Option<String>,
    /// The parameters of a page and of an order the request names, as it
    /// names them: `$orderby`, `$select`, `limit` or `$top`, `cursor` or
    /// `$skiptoken`, `view`. A count takes none of them, and a name with
    /// an empty value is still a name.
    pub of_a_page: Vec<String>,
}

fn time_of(name: &'static str, value: &str) -> Result<OffsetDateTime, CanonicalError> {
    OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .map_err(|_| DomainError::invalid(name, "must be an RFC 3339 time").into())
}

/// Sets a parameter that a request may name once.
fn once<T>(slot: &mut Option<T>, name: &str, value: T) -> Result<(), CanonicalError> {
    if slot.replace(value).is_some() {
        return Err(DomainError::invalid("query", format!("`{name}` is given twice")).into());
    }
    Ok(())
}

impl SearchParams {
    /// Reads the parameters of the query string.
    ///
    /// # Errors
    ///
    /// A parameter the engine does not know, one that is given twice, or
    /// a value it cannot read.
    pub fn read(pairs: Vec<(String, String)>) -> Result<Self, CanonicalError> {
        let mut params = Self::default();
        for (name, value) in pairs {
            match name.as_str() {
                "$filter" => once(&mut params.filter, &name, value)?,
                "from" => once(&mut params.from, &name, time_of("from", &value)?)?,
                "to" => once(&mut params.to, &name, time_of("to", &value)?)?,
                "view" => {
                    once(&mut params.view, &name, value)?;
                    params.of_a_page.push(name);
                }
                "cursor" | "$skiptoken" => {
                    once(&mut params.cursor, &name, value)?;
                    params.of_a_page.push(name);
                }
                // Read by the extractor of the platform.
                "limit" | "$top" | "$orderby" | "$select" => params.of_a_page.push(name),
                other => {
                    return Err(DomainError::invalid(
                        "query",
                        format!("`{other}` is not a parameter of this operation"),
                    )
                    .into());
                }
            }
        }
        Ok(params)
    }

    /// The query of a search.
    ///
    /// # Errors
    ///
    /// An order or a view the engine does not know, and `$select`, which
    /// is not built yet.
    pub fn into_query(
        self,
        odata: &toolkit_odata::ODataQuery,
    ) -> Result<task_engine_sdk::SearchQuery, CanonicalError> {
        if odata.has_select() {
            return Err(DomainError::not_available("$select", "a selection of fields").into());
        }
        // With a cursor there is no order here: the platform refuses a
        // request that names both, and the search reads on in the order
        // of the cursor.
        let order = crate::domain::search::order_of(&odata.order)?;
        let mut query = task_engine_sdk::SearchQuery {
            filter: self.filter,
            order,
            from: self.from,
            to: self.to,
            ..task_engine_sdk::SearchQuery::default()
        };
        if let Some(view) = &self.view {
            query.detail = named!(DetailLevel, "view", view)?;
        }
        query.page.cursor = self.cursor;
        query.page.limit = odata
            .limit
            .map(|limit| u32::try_from(limit).unwrap_or(u32::MAX));
        Ok(query)
    }

    /// The query of a count: the filter and the time range of a search,
    /// and nothing of its paging.
    ///
    /// # Errors
    ///
    /// A sort order, a selection, a page size, a cursor or a view: a
    /// count has none of them.
    pub fn into_count(self) -> Result<task_engine_sdk::SearchQuery, CanonicalError> {
        if let Some(name) = self.of_a_page.first() {
            return Err(DomainError::invalid(
                "query",
                format!("`{name}` is not a parameter of a count"),
            )
            .into());
        }
        Ok(task_engine_sdk::SearchQuery {
            filter: self.filter,
            from: self.from,
            to: self.to,
            ..task_engine_sdk::SearchQuery::default()
        })
    }
}

/// The query of a paged list.
#[derive(Debug, Clone, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageParams {
    /// The cursor of the page before; `$skiptoken` is the same.
    #[serde(alias = "$skiptoken")]
    pub cursor: Option<String>,
    /// The size of a page; `$top` is the same.
    #[serde(alias = "$top")]
    pub limit: Option<u32>,
}

impl From<PageParams> for task_engine_sdk::PageRequest {
    fn from(params: PageParams) -> Self {
        Self {
            cursor: params.cursor,
            limit: params.limit,
        }
    }
}

/// A reason for a change of a task or of a queue.
#[derive(Debug, Clone, Default)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineReasonReq)]
pub struct ReasonReq {
    /// Why; written to the history. At most 256 characters for a pause
    /// and 1024 for the hold of a queue, which keep it in a column; at
    /// most 4096 for a resume, a cancel and a release. A longer reason
    /// is refused with `400`.
    pub reason: Option<String>,
}

/// A request to cancel a task.
#[derive(Debug, Clone, Default)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineCancelReq)]
pub struct CancelReq {
    /// `requested` (default), `graceful` or `forced`.
    pub mode: Option<String>,
    /// Why; written to the history.
    pub reason: Option<String>,
}

impl CancelReq {
    /// The SDK request.
    ///
    /// # Errors
    ///
    /// A mode the engine does not know.
    pub fn into_model(self) -> Result<CancelRequest, CanonicalError> {
        let mode = match &self.mode {
            Some(mode) => named!(CancelMode, "mode", mode)?,
            None => CancelMode::Requested,
        };
        Ok(CancelRequest {
            mode,
            reason: self.reason,
        })
    }
}

/// A new name of a task.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineRenameReq)]
pub struct RenameReq {
    /// The name; empty or absent clears it.
    pub name: Option<String>,
}

/// The notes of a task.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineNotesDto)]
pub struct NotesDto {
    /// The text.
    pub text: String,
    /// Grows with every change; send it back as `expected_version`.
    pub version: u64,
    /// Who changed the notes last.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_by: Option<Uuid>,
    /// When.
    #[serde(
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub updated_at: Option<OffsetDateTime>,
}

impl From<TaskNotes> for NotesDto {
    fn from(notes: TaskNotes) -> Self {
        Self {
            text: notes.text,
            version: notes.version,
            updated_by: Some(notes.updated_by),
            updated_at: Some(notes.updated_at),
        }
    }
}

impl NotesDto {
    /// The notes of a task that has none yet.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            text: String::new(),
            version: 0,
            updated_by: None,
            updated_at: None,
        }
    }
}

/// A change of the notes.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineNotesReq)]
pub struct NotesReq {
    /// The new text; empty clears the notes.
    pub text: String,
    /// The version the caller read; `0` for a task without notes.
    #[serde(default)]
    pub expected_version: u64,
}

impl From<NotesReq> for NotesUpdate {
    fn from(request: NotesReq) -> Self {
        Self {
            text: request.text,
            expected_version: request.expected_version,
        }
    }
}

/// One event of the history of a task.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineEventDto)]
pub struct EventDto {
    /// The identifier of the event.
    pub id: Uuid,
    /// The task.
    pub task_id: Uuid,
    /// The place of the event in the history of the task.
    pub sequence: u64,
    /// The type of the event.
    pub event_type: String,
    /// Who caused it; absent for the engine itself.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<Uuid>,
    /// When.
    #[serde(with = "time::serde::rfc3339")]
    pub occurred_at: OffsetDateTime,
    /// The data of the event.
    pub data: Value,
}

impl From<TaskEvent> for EventDto {
    fn from(event: TaskEvent) -> Self {
        Self {
            id: event.id,
            task_id: event.task_id,
            sequence: event.sequence,
            event_type: event.event_type.as_str().to_owned(),
            actor: event.actor,
            occurred_at: event.occurred_at,
            data: event.data,
        }
    }
}

/// An entry a worker attached to a task.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineEntryDto)]
pub struct EntryDto {
    /// The identifier of the entry.
    pub id: Uuid,
    /// The task.
    pub task_id: Uuid,
    /// The GTS identifier of the entry type.
    #[serde(rename = "type")]
    pub entry_type: String,
    /// The data of the entry.
    pub data: Value,
    /// The attempt that wrote it.
    pub attempt: u32,
    /// Who wrote it.
    pub created_by: Uuid,
    /// When.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

impl From<TaskEntry> for EntryDto {
    fn from(entry: TaskEntry) -> Self {
        Self {
            id: entry.id,
            task_id: entry.task_id,
            entry_type: entry.entry_type,
            data: entry.data,
            attempt: entry.attempt,
            created_by: entry.created_by,
            created_at: entry.created_at,
        }
    }
}

/// The query of a task lookup.
#[derive(Debug, Clone, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LookupParams {
    /// The lease epoch the worker presented.
    pub lease_epoch: i64,
    /// The subject of the worker.
    pub worker_subject: Uuid,
}

/// One thing the creator of a task was allowed to do.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineVerifiedActionDto)]
pub struct VerifiedActionDto {
    /// The type of the resource.
    pub resource_type: String,
    /// The resource.
    pub resource_id: String,
    /// The action.
    pub action: String,
}

/// What a resource gear learns about a task before it serves a worker.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineLookupDto)]
pub struct LookupDto {
    /// The worker holds the task with this lease epoch, and the creator's
    /// authority is still good.
    pub active: bool,
    /// Who created the task.
    pub created_by: Uuid,
    /// The owner, when it is not the creator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_id: Option<Uuid>,
    /// The tenant that owns the task.
    pub owner_tenant_id: Uuid,
    /// What the creator was allowed to do when the task was created.
    pub verified_actions: Vec<VerifiedActionDto>,
    /// Until when that is taken as true.
    #[serde(
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub verified_until: Option<OffsetDateTime>,
}

impl From<TaskLookup> for LookupDto {
    fn from(lookup: TaskLookup) -> Self {
        Self {
            active: lookup.active,
            created_by: lookup.created_by,
            owner_id: lookup.owner_id,
            owner_tenant_id: lookup.owner_tenant_id,
            verified_actions: lookup
                .verified_actions
                .into_iter()
                .map(|action| VerifiedActionDto {
                    resource_type: action.resource_type,
                    resource_id: action.resource_id,
                    action: action.action,
                })
                .collect(),
            verified_until: lookup.verified_until,
        }
    }
}

// ---------------------------------------------------------------------------
// Waits
// ---------------------------------------------------------------------------

/// One condition of a wait.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineWaitConditionReq)]
pub struct WaitConditionReq {
    /// A name of the condition for the handler.
    pub key: Option<String>,
    /// `timer` (p1); `event`, `input`, `children` (later phases).
    pub kind: String,
    /// `timer`: resume at this time.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub resume_at: Option<OffsetDateTime>,
    /// `event`: the type of the event.
    pub event_type: Option<String>,
    /// `event`: the subject of the event.
    pub subject: Option<String>,
    /// `event`: a filter over the event.
    pub expression: Option<String>,
    /// `input`: the schema of the input.
    pub schema: Option<Value>,
    /// `input`: a text for the person who answers.
    pub prompt: Option<String>,
}

/// What to do when a wait takes too long.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineWaitTimeoutReq)]
pub struct WaitTimeoutReq {
    /// When the wait ends.
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    /// `resume` or `fail`.
    pub action: String,
}

/// A request to park a task until its conditions are met.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineSetWaitReq)]
pub struct SetWaitReq {
    /// The lease of the task.
    pub lease_token: Uuid,
    /// The task domain of the lease; the default domain when absent.
    pub domain: Option<String>,
    /// `all` (default) or `any`.
    pub mode: Option<String>,
    /// The conditions.
    pub conditions: Vec<WaitConditionReq>,
    /// A limit for the whole wait.
    pub timeout: Option<WaitTimeoutReq>,
}

impl SetWaitReq {
    /// The SDK group.
    ///
    /// # Errors
    ///
    /// A name the engine does not know, or a condition without its data.
    pub fn into_group(self) -> Result<WaitGroup, CanonicalError> {
        let mode = match &self.mode {
            Some(mode) => named!(WaitMode, "mode", mode)?,
            None => WaitMode::All,
        };
        let mut conditions = Vec::with_capacity(self.conditions.len());
        for condition in self.conditions {
            let spec = match condition.kind.as_str() {
                "timer" => WaitSpec::Timer {
                    resume_at: condition.resume_at.ok_or_else(|| {
                        CanonicalError::from(DomainError::invalid(
                            "conditions.resume_at",
                            "a timer needs `resume_at`",
                        ))
                    })?,
                },
                "event" => WaitSpec::Event {
                    event_type: condition.event_type.unwrap_or_default(),
                    subject: condition.subject,
                    expression: condition.expression,
                },
                "input" => WaitSpec::Input {
                    schema: condition.schema,
                    prompt: condition.prompt,
                },
                "children" => WaitSpec::Children,
                other => {
                    return Err(DomainError::invalid(
                        "conditions.kind",
                        format!("`{other}` is not a known value"),
                    )
                    .into());
                }
            };
            conditions.push(WaitCondition {
                key: condition.key,
                spec,
            });
        }
        let timeout = match self.timeout {
            Some(timeout) => Some(WaitTimeout {
                at: timeout.at,
                action: named!(WaitTimeoutAction, "timeout.action", &timeout.action)?,
            }),
            None => None,
        };
        Ok(WaitGroup {
            mode,
            conditions,
            timeout,
        })
    }
}

/// A condition a task waits for, or waited for.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineWaitConditionDto)]
pub struct WaitConditionDto {
    /// The identifier of the condition.
    pub id: Uuid,
    /// The task.
    pub task_id: Uuid,
    /// The name the handler gave it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The kind of the condition.
    pub kind: String,
    /// `pending`, `resolved`, ...
    pub state: String,
    /// `timer`: when the task resumes.
    #[serde(
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub resume_at: Option<OffsetDateTime>,
    /// The data that met the condition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_data: Option<Value>,
    /// Who met it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_by: Option<Uuid>,
    /// When it was met.
    #[serde(
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub resolved_at: Option<OffsetDateTime>,
    /// When it was set.
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

impl From<WaitConditionInfo> for WaitConditionDto {
    fn from(condition: WaitConditionInfo) -> Self {
        let resume_at = match &condition.spec {
            WaitSpec::Timer { resume_at } => Some(*resume_at),
            _ => None,
        };
        Self {
            id: condition.id,
            task_id: condition.task_id,
            key: condition.key,
            kind: condition.kind.as_str().to_owned(),
            state: condition.state.as_str().to_owned(),
            resume_at,
            resolved_data: condition.resolved_data,
            resolved_by: condition.resolved_by,
            resolved_at: condition.resolved_at,
            created_at: condition.created_at,
        }
    }
}

// ---------------------------------------------------------------------------
// Workers
// ---------------------------------------------------------------------------

/// The lease of one task, as a worker presents it.
fn lease_of(task_id: Uuid, lease_token: Uuid, domain: Option<String>) -> Lease {
    Lease {
        task_id,
        domain: DomainId(domain.unwrap_or_else(|| DEFAULT_DOMAIN.to_owned())),
        // The engine reads the task, the domain and the token of a lease;
        // the rest is what the worker keeps for itself.
        session_id: Uuid::nil(),
        lease_token,
        lease_epoch: 0,
        attempt: 0,
        deadline: OffsetDateTime::UNIX_EPOCH,
        lost: CancellationToken::new(),
    }
}

/// A request to claim tasks.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineClaimReq)]
pub struct ClaimReq {
    /// The queues to take tasks from.
    pub queues: Vec<String>,
    /// How many tasks at most. Default 1.
    pub max_tasks: Option<u32>,
    /// How long to wait for a task, in seconds. Default 0.
    pub wait_secs: Option<u64>,
    /// The name the worker gives itself.
    pub worker_id: String,
    /// The task domain; the default domain when absent.
    pub domain: Option<String>,
    /// The session of the worker; a new one is opened when absent.
    pub session_id: Option<Uuid>,
}

impl From<ClaimReq> for ClaimRequest {
    fn from(request: ClaimReq) -> Self {
        Self {
            queues: request.queues,
            max_tasks: request.max_tasks.unwrap_or(1),
            wait: Duration::from_secs(request.wait_secs.unwrap_or(0)),
            worker_id: request.worker_id,
            domain: request.domain.map(DomainId),
            session_id: request.session_id,
        }
    }
}

/// The lease of a claimed task.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineLeaseDto)]
pub struct LeaseDto {
    /// The secret of the lease; send it with every worker call.
    pub lease_token: Uuid,
    /// Grows with every claim of the task.
    pub lease_epoch: i64,
    /// The number of this attempt.
    pub attempt: u32,
    /// The lease ends at this time unless a heartbeat renews it.
    #[serde(with = "time::serde::rfc3339")]
    pub deadline: OffsetDateTime,
}

/// A claimed task with its lease.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineClaimDto)]
pub struct ClaimDto {
    /// The task.
    pub task: TaskDto,
    /// The lease.
    pub lease: LeaseDto,
    /// The conditions the task waited for, when it resumes after a wait.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub resolved_waits: Vec<WaitConditionDto>,
}

impl From<Claim> for ClaimDto {
    fn from(claim: Claim) -> Self {
        let lease = LeaseDto {
            lease_token: claim.lease.lease_token,
            lease_epoch: claim.lease.lease_epoch,
            attempt: claim.lease.attempt,
            deadline: claim.lease.deadline,
        };
        Self {
            task: TaskDto::from(claim.task),
            lease,
            resolved_waits: claim
                .resolved_waits
                .into_iter()
                .map(WaitConditionDto::from)
                .collect(),
        }
    }
}

/// The answer to a claim.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineClaimedDto)]
pub struct ClaimedDto {
    /// The session of the claimed tasks; send it with every heartbeat and
    /// with the next claim. Absent when nothing was claimed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<Uuid>,
    /// The task domain of the session.
    pub domain: String,
    /// How often to send the heartbeat of the session, in seconds: a
    /// third of its lease, at least 1. Absent when nothing was claimed. A
    /// later claim can make it shorter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_interval_secs: Option<u64>,
    /// The claimed tasks; empty when there was nothing to take.
    pub claims: Vec<ClaimDto>,
    /// When nothing was claimed and the claim did not wait: how long to
    /// wait before the next claim, in milliseconds. The `Retry-After`
    /// header carries the same time in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after_ms: Option<u64>,
}

impl From<Claimed> for ClaimedDto {
    fn from(claimed: Claimed) -> Self {
        Self {
            session_id: claimed.session_id,
            domain: claimed.domain.0,
            heartbeat_interval_secs: claimed.heartbeat_interval.map(|every| every.as_secs()),
            claims: claimed.claims.into_iter().map(ClaimDto::from).collect(),
            retry_after_ms: claimed
                .retry_after
                .map(|wait| u64::try_from(wait.as_millis()).unwrap_or(u64::MAX)),
        }
    }
}

/// A request to register work that already runs. The idempotency key
/// travels in the `Idempotency-Key` header.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineRegisterTaskReq)]
pub struct RegisterTaskReq {
    /// The task, as for a create. Its type must have the trait
    /// `registered`; `run_after` is not allowed.
    pub task: CreateTaskReq,
    /// The name the worker gives itself.
    pub worker_id: String,
    /// The lease the caller wants, in seconds, inside the limits of the
    /// task type; the lease of the type when absent.
    pub lease_secs: Option<u64>,
}

impl RegisterTaskReq {
    /// The SDK request.
    ///
    /// # Errors
    ///
    /// As [`CreateTaskReq::into_new_task`].
    pub fn into_request(
        self,
        idempotency_key: Option<String>,
    ) -> Result<RegisterRequest, CanonicalError> {
        Ok(RegisterRequest {
            task: self.task.into_new_task(idempotency_key)?,
            worker_id: self.worker_id,
            lease: self.lease_secs.map(Duration::from_secs),
        })
    }
}

/// The answer to a register call.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineRegisteredDto)]
pub struct RegisteredDto {
    /// The task; it is `running`.
    pub task: TaskDto,
    /// The lease on the task. Absent when the call repeated an earlier one
    /// and the task has finished, or its lease is lost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<LeaseDto>,
    /// The session of the lease; send it with every heartbeat. It holds
    /// this task only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<Uuid>,
    /// The task domain of the session.
    pub domain: String,
}

impl From<Registered> for RegisteredDto {
    fn from(registered: Registered) -> Self {
        let domain = registered.lease.as_ref().map_or_else(
            || crate::domain::dispatch::DEFAULT_DOMAIN.to_owned(),
            |lease| lease.domain.0.clone(),
        );
        let session_id = registered.lease.as_ref().map(|lease| lease.session_id);
        Self {
            task: TaskDto::from(registered.task),
            lease: registered.lease.map(|lease| LeaseDto {
                lease_token: lease.lease_token,
                lease_epoch: lease.lease_epoch,
                attempt: lease.attempt,
                deadline: lease.deadline,
            }),
            session_id,
            domain,
        }
    }
}

/// A worker call that needs the lease and nothing else.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineLeaseReq)]
pub struct LeaseReq {
    /// The lease of the task.
    pub lease_token: Uuid,
    /// The task domain of the lease; the default domain when absent.
    pub domain: Option<String>,
}

impl LeaseReq {
    /// The lease of the task in the path.
    #[must_use]
    pub fn lease(self, task_id: Uuid) -> Lease {
        lease_of(task_id, self.lease_token, self.domain)
    }
}

/// One lease in a heartbeat.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineHeartbeatLeaseReq)]
pub struct HeartbeatLeaseReq {
    /// The task.
    pub task_id: Uuid,
    /// Its lease.
    pub lease_token: Uuid,
}

/// A heartbeat of a worker session.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineHeartbeatReq)]
pub struct HeartbeatReq {
    /// The session of the worker.
    pub session_id: Uuid,
    /// The task domain of the session; the default domain when absent.
    pub domain: Option<String>,
    /// The leases the worker still holds.
    #[serde(default)]
    pub leases: Vec<HeartbeatLeaseReq>,
}

impl HeartbeatReq {
    /// The domain, the session and the leases of the heartbeat.
    #[must_use]
    pub fn into_parts(self) -> (DomainId, Uuid, Vec<Lease>) {
        let domain = self.domain;
        let leases = self
            .leases
            .into_iter()
            .map(|lease| lease_of(lease.task_id, lease.lease_token, domain.clone()))
            .collect();
        (
            DomainId(domain.unwrap_or_else(|| DEFAULT_DOMAIN.to_owned())),
            self.session_id,
            leases,
        )
    }
}

/// What a heartbeat says about one lease.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineHeartbeatLeaseDto)]
pub struct HeartbeatLeaseDto {
    /// The task.
    pub task_id: Uuid,
    /// `active` or `lost`. Stop the work of a lost lease.
    pub status: String,
    /// A pause waits for the worker: give the task back when it is safe.
    pub pause_requested: bool,
    /// A cancel waits for the worker: stop and complete with `cancelled`.
    pub cancel_requested: bool,
}

/// The answer to a heartbeat.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineHeartbeatDto)]
pub struct HeartbeatDto {
    /// The session ends at this time unless another heartbeat comes.
    #[serde(with = "time::serde::rfc3339")]
    pub session_deadline: OffsetDateTime,
    /// How often to send this heartbeat, in seconds: a third of the lease
    /// of the session, at least 1. The engine always sends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heartbeat_interval_secs: Option<u64>,
    /// One answer per lease of the request.
    pub leases: Vec<HeartbeatLeaseDto>,
}

impl From<HeartbeatOutcome> for HeartbeatDto {
    fn from(outcome: HeartbeatOutcome) -> Self {
        Self {
            session_deadline: outcome.session_deadline,
            heartbeat_interval_secs: outcome.heartbeat_interval.map(|every| every.as_secs()),
            leases: outcome
                .leases
                .into_iter()
                .map(|lease| match lease.status {
                    LeaseStatus::Active {
                        pause_requested,
                        cancel_requested,
                    } => HeartbeatLeaseDto {
                        task_id: lease.task_id,
                        status: "active".to_owned(),
                        pause_requested,
                        cancel_requested,
                    },
                    LeaseStatus::Lost => HeartbeatLeaseDto {
                        task_id: lease.task_id,
                        status: "lost".to_owned(),
                        pause_requested: false,
                        cancel_requested: false,
                    },
                })
                .collect(),
        }
    }
}

/// A progress report.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineProgressReq)]
pub struct ProgressReq {
    /// The lease of the task.
    pub lease_token: Uuid,
    /// The task domain of the lease; the default domain when absent.
    pub domain: Option<String>,
    /// How far the task is.
    pub progress: ProgressDto,
}

impl ProgressReq {
    /// The lease and the report.
    #[must_use]
    pub fn into_parts(self, task_id: Uuid) -> (Lease, Progress) {
        (
            lease_of(task_id, self.lease_token, self.domain),
            Progress::from(self.progress),
        )
    }
}

/// A new entry of a task.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineEntryReq)]
pub struct EntryReq {
    /// The lease of the task.
    pub lease_token: Uuid,
    /// The task domain of the lease; the default domain when absent.
    pub domain: Option<String>,
    /// The GTS identifier of the entry type.
    #[serde(rename = "type")]
    pub entry_type: String,
    /// The data, checked against the schema of the type.
    #[serde(default)]
    pub data: Value,
}

impl EntryReq {
    /// The lease and the entry.
    #[must_use]
    pub fn into_parts(self, task_id: Uuid) -> (Lease, NewEntry) {
        (
            lease_of(task_id, self.lease_token, self.domain),
            NewEntry {
                entry_type: self.entry_type,
                data: self.data,
            },
        )
    }
}

/// A request to complete a task.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineCompleteReq)]
pub struct CompleteReq {
    /// The lease of the task.
    pub lease_token: Uuid,
    /// The task domain of the lease; the default domain when absent.
    pub domain: Option<String>,
    /// How the task ended.
    pub result: TaskResultDto,
}

impl CompleteReq {
    /// The lease and the result.
    ///
    /// # Errors
    ///
    /// A result code or a fault the engine does not know.
    pub fn into_parts(self, task_id: Uuid) -> Result<(Lease, TaskResult), CanonicalError> {
        let result = self.result.into_model()?;
        Ok((lease_of(task_id, self.lease_token, self.domain), result))
    }
}

/// A request to fail an attempt. The engine tries again when the error is
/// retryable and the retry rule allows it.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineFailReq)]
pub struct FailReq {
    /// The lease of the task.
    pub lease_token: Uuid,
    /// The task domain of the lease; the default domain when absent.
    pub domain: Option<String>,
    /// Why the attempt failed.
    pub error: TaskErrorDto,
}

impl FailReq {
    /// The lease and the error.
    ///
    /// # Errors
    ///
    /// A fault the engine does not know.
    pub fn into_parts(self, task_id: Uuid) -> Result<(Lease, TaskError), CanonicalError> {
        let error = self.error.into_model()?;
        Ok((lease_of(task_id, self.lease_token, self.domain), error))
    }
}

/// A request to give a task back without failing it.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(request)]
#[serde(deny_unknown_fields)]
#[schema(as = TaskEngineReleaseReq)]
pub struct ReleaseReq {
    /// The lease of the task.
    pub lease_token: Uuid,
    /// The task domain of the lease; the default domain when absent.
    pub domain: Option<String>,
    /// Do not offer the task again before this many seconds passed.
    pub delay_secs: Option<u64>,
    /// Why; written to the history.
    pub reason: Option<String>,
}

impl ReleaseReq {
    /// The lease and the request.
    #[must_use]
    pub fn into_parts(self, task_id: Uuid) -> (Lease, ReleaseRequest) {
        (
            lease_of(task_id, self.lease_token, self.domain),
            ReleaseRequest {
                delay: secs(self.delay_secs),
                reason: self.reason,
            },
        )
    }
}

// ---------------------------------------------------------------------------
// Queues
// ---------------------------------------------------------------------------

/// How many tasks of a queue are in one state.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineStateCountDto)]
pub struct StateCountDto {
    /// The state.
    pub state: String,
    /// The number of tasks.
    pub count: u64,
}

/// The hold of a queue.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineQueueHoldDto)]
pub struct QueueHoldDto {
    /// When the queue was held.
    #[serde(with = "time::serde::rfc3339")]
    pub held_at: OffsetDateTime,
    /// Who held it.
    pub held_by: Uuid,
    /// Why.
    pub reason: String,
}

/// A queue, with the caller's tasks in it.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineQueueDto)]
pub struct QueueDto {
    /// The GTS identifier of the queue.
    pub id: String,
    /// The kind of the queue.
    pub kind: String,
    /// The order tasks leave the queue in.
    pub order: String,
    /// Tasks that wait for a worker.
    pub depth: u64,
    /// Tasks a worker holds.
    pub running: u64,
    /// How many tasks may run at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<u32>,
    /// How many tasks of one tenant may run at once.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_concurrency_per_tenant: Option<u32>,
    /// How many tasks may wait.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<u64>,
    /// How many tasks of one tenant may wait.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_depth_per_tenant: Option<u64>,
    /// The unfinished tasks by state.
    pub states: Vec<StateCountDto>,
    /// `true` while no worker gets a task from the queue.
    pub held: bool,
    /// The hold, while the queue is held.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hold: Option<QueueHoldDto>,
    /// The task domains that serve the queue.
    pub domains: Vec<String>,
}

impl From<QueueInfo> for QueueDto {
    fn from(queue: QueueInfo) -> Self {
        Self {
            id: queue.id,
            kind: queue.kind.as_str().to_owned(),
            order: queue.order.as_str().to_owned(),
            depth: queue.depth,
            running: queue.running,
            max_concurrency: queue.max_concurrency,
            max_concurrency_per_tenant: queue.max_concurrency_per_tenant,
            max_depth: queue.max_depth,
            max_depth_per_tenant: queue.max_depth_per_tenant,
            states: queue
                .states
                .into_iter()
                .map(|count| StateCountDto {
                    state: count.state.as_str().to_owned(),
                    count: count.count,
                })
                .collect(),
            held: queue.hold.is_some(),
            hold: queue.hold.map(|hold| QueueHoldDto {
                held_at: hold.held_at,
                held_by: hold.held_by,
                reason: hold.reason,
            }),
            domains: queue.domains,
        }
    }
}

/// The queues of the platform.
#[derive(Debug, Clone)]
#[toolkit_macros::api_dto(response)]
#[schema(as = TaskEngineQueueListDto)]
pub struct QueueListDto {
    /// The queues, ordered by identifier.
    pub items: Vec<QueueDto>,
}

#[cfg(test)]
#[path = "dto_tests.rs"]
mod dto_tests;
