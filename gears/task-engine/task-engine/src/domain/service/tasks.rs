//! Creating and reading tasks.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use task_engine_sdk::gts::DEFAULT_QUEUE;
use task_engine_sdk::{
    CancelMode, CancelRequest, CreateTaskOutcome, DetailLevel, DomainId, Lease, LookupRequest,
    NewTask, NotesUpdate, Page, PageRequest, RegisterRequest, Registered, SearchOrder, SearchQuery,
    Task, TaskCount, TaskEntry, TaskEvent, TaskLookup, TaskNotes, TaskState, Urgency,
    VerifiedAction, WaitConditionInfo,
};
use time::OffsetDateTime;
use tokio_util::sync::CancellationToken;
use toolkit_macros::domain_model;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use super::work::MESSAGE_MAX_CHARS;
use super::{DbProvider, retried};
use crate::config::TaskEngineConfig;
use crate::domain::authority::{self, AuthorityRecord, Verdict};
use crate::domain::authz::{
    Authorizer, EngineScopeReason, TaskAction, TaskScopes, TaskTarget, engine_scope, tenant_rows,
};
use crate::domain::canonical::{canonical_json, identity_hash};
use crate::domain::catalog::resolve::{RequestSettings, check_placement, resolve};
use crate::domain::catalog::{Catalog, CatalogError, QueueSettings};
use crate::domain::dispatch::DEFAULT_DOMAIN;
use crate::domain::error::{DepthDimension, DomainError, reason};
use crate::domain::events::Actor;
use crate::domain::ids;
use crate::domain::progress::ProgressCache;
use crate::domain::repos::{
    Cancel, Created, NotesWrite, Pause, Reenqueue, StoreError, TaskStore, Unpause,
};
use crate::domain::search::{Cursor, Field, Filter, SearchPlan, Window};
use crate::domain::signals::Signals;
use crate::domain::tasks::input::validate_payload;
use crate::domain::tasks::model::{
    DepthReservation, Placement, Registration, TaskDraft, TaskRecord,
};

/// Longest idempotency key, in characters.
pub const IDEMPOTENCY_KEY_MAX_CHARS: usize = 255;

/// When a depth was counted, and the count; per queue, `None` for all queues.
type Samples = HashMap<Option<Uuid>, (Instant, u64)>;

/// The GTS identifiers of the type and the queue of a task.
type Names = (String, String);

/// The queue-wide and engine-wide depth, counted at most once per interval.
///
/// These two limits are ceilings, not exact counters: an exact counter row
/// would be written by every create of every tenant. They can be passed by
/// the creates of one interval; the per-tenant limits are exact.
#[domain_model]
#[derive(Debug)]
pub struct DepthSamples {
    ttl: Duration,
    samples: Mutex<Samples>,
    /// One count at a time: creates that arrive while a sample is old wait
    /// for the one that counts, instead of each counting for itself.
    counting: tokio::sync::Mutex<()>,
}

impl DepthSamples {
    /// Samples that are counted again after `ttl`.
    #[must_use]
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            samples: Mutex::new(HashMap::new()),
            counting: tokio::sync::Mutex::new(()),
        }
    }

    fn fresh(&self, key: Option<Uuid>) -> Option<u64> {
        let samples = self.samples.lock().unwrap_or_else(PoisonError::into_inner);
        samples
            .get(&key)
            .filter(|(at, _)| at.elapsed() < self.ttl)
            .map(|(_, count)| *count)
    }

    fn put(&self, key: Option<Uuid>, count: u64) {
        let mut samples = self.samples.lock().unwrap_or_else(PoisonError::into_inner);
        samples.insert(key, (Instant::now(), count));
    }
}

/// Creates and reads tasks.
#[domain_model]
pub struct TaskService<S: TaskStore + 'static> {
    db: Arc<DbProvider>,
    store: Arc<S>,
    catalog: Arc<dyn Catalog>,
    authorizer: Authorizer,
    config: Arc<TaskEngineConfig>,
    signals: Arc<Signals>,
    progress: Arc<ProgressCache>,
    depth: DepthSamples,
    /// The time of the engine: the clock of the node, corrected by the
    /// clock of the database.
    clock: Arc<crate::domain::clock::Clock>,
}

/// The page of a search that names no size.
const SEARCH_PAGE: u32 = 50;

/// Refuses a page of no item, as the reader of a query of the platform
/// does, with its reason code.
fn at_least_one(page: &PageRequest) -> Result<(), DomainError> {
    if page.limit == Some(0) {
        return Err(DomainError::invalid_with(
            "limit",
            "must be at least 1",
            "INVALID_LIMIT",
        ));
    }
    Ok(())
}

/// A task with only what a detail level shows. `tiny` and `short` carry
/// no payload; `long` adds progress and result; `full` adds input and
/// context.
fn trimmed(mut task: Task, detail: DetailLevel) -> Task {
    if detail != DetailLevel::Full {
        task.input = None;
        task.context = None;
    }
    if !matches!(detail, DetailLevel::Long | DetailLevel::Full) {
        task.progress = None;
        task.result = None;
    }
    task
}

fn catalog_error(error: CatalogError, field: &str, unknown: &str) -> DomainError {
    match error {
        CatalogError::Unknown { kind, .. } => {
            DomainError::invalid_with(field, format!("unknown {}", kind.as_str()), unknown)
        }
        CatalogError::Refused { kind, error, .. } => DomainError::invalid(
            field,
            format!(
                "the {} cannot be used: {}: {}",
                kind.as_str(),
                error.setting,
                error.problem
            ),
        ),
        CatalogError::Unavailable(_) => DomainError::Unavailable("the types registry".to_owned()),
    }
}

fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

/// What the first checks of a create request found.
struct Checked {
    /// The idempotency key of the request.
    idempotency_key: String,
    /// Size of the input in canonical JSON, within the payload limit.
    input_bytes: usize,
}

/// Checks of a create request that need nothing but the request.
fn check_request(
    task: &NewTask,
    config: &TaskEngineConfig,
    now: OffsetDateTime,
) -> Result<Checked, DomainError> {
    // Fields of later phases are refused, never accepted and ignored.
    if task.parent.is_some() {
        return Err(DomainError::not_available(
            "parent_task_id",
            "parent and child tasks",
        ));
    }
    if task.predecessors.is_some() {
        return Err(DomainError::not_available(
            "predecessors",
            "task dependencies",
        ));
    }
    if task.max_active_children.is_some() {
        return Err(DomainError::not_available(
            "max_active_children",
            "parent and child tasks",
        ));
    }
    if task.wait_for_children {
        return Err(DomainError::not_available(
            "wait_for_children",
            "parent and child tasks",
        ));
    }
    let key = task
        .idempotency_key
        .as_deref()
        .filter(|key| !key.is_empty())
        .ok_or(DomainError::IdempotencyKeyRequired)?;
    if key.chars().count() > IDEMPOTENCY_KEY_MAX_CHARS || has_control(key) {
        return Err(DomainError::invalid(
            "idempotency_key",
            format!("must be at most {IDEMPOTENCY_KEY_MAX_CHARS} printable characters"),
        ));
    }
    if let Some(name) = &task.name {
        let limit = usize::try_from(config.name_max_chars).unwrap_or(usize::MAX);
        if name.trim().is_empty() || name.chars().count() > limit || has_control(name) {
            return Err(DomainError::invalid(
                "name",
                format!("must be 1 to {limit} printable characters"),
            ));
        }
    }
    if !task.urgency.is_known() {
        return Err(DomainError::invalid("urgency", "is not a known urgency"));
    }
    if task.sla_deadline.is_some_and(|deadline| deadline <= now) {
        return Err(DomainError::invalid(
            "sla_deadline",
            "must be in the future",
        ));
    }
    if !task.input.is_object() {
        return Err(DomainError::invalid("input", "must be a JSON object"));
    }
    // The size of the input is checked here, before the type is read from
    // the registry, the input is checked against its schema and the
    // decision point is asked about what it names (DESIGN §4.5): an input
    // that is too large is read by nothing.
    let input_bytes = canonical_json(&task.input).len();
    let limit = usize::try_from(config.max_payload_size_bytes).unwrap_or(usize::MAX);
    if input_bytes > limit {
        return Err(DomainError::PayloadTooLarge {
            field: "input",
            size: input_bytes,
            limit,
        });
    }
    Ok(Checked {
        idempotency_key: key.to_owned(),
        input_bytes,
    })
}

/// A registered type is made by the register call, and only such a type.
fn check_registered(registered: bool, registering: bool) -> Result<(), DomainError> {
    match (registered, registering) {
        (true, false) => Err(DomainError::invalid(
            "task_type",
            "is a registered type: its tasks are made by the register call, not created",
        )),
        (false, true) => Err(DomainError::invalid(
            "task_type",
            "is not a registered type: set the trait `registered` to register its tasks",
        )),
        _ => Ok(()),
    }
}

/// What a register call adds to a create.
struct Registering {
    worker_id: String,
    lease_secs: Option<u32>,
}

/// Whether a task was registered while it ran (PRD §5.6 Registered Tasks).
fn is_registered(record: &TaskRecord) -> bool {
    record
        .settings
        .as_ref()
        .is_some_and(|settings| settings.registered)
}

impl<S: TaskStore + 'static> TaskService<S> {
    /// A service over the given store.
    #[must_use]
    pub fn new(
        db: Arc<DbProvider>,
        store: Arc<S>,
        catalog: Arc<dyn Catalog>,
        authorizer: Authorizer,
        config: Arc<TaskEngineConfig>,
        signals: Arc<Signals>,
        progress: Arc<ProgressCache>,
    ) -> Self {
        let ttl = Duration::from_secs(u64::from(config.queue_depth.sample_secs));
        Self {
            db,
            store,
            catalog,
            authorizer,
            config,
            signals,
            progress,
            depth: DepthSamples::new(ttl),
            clock: Arc::new(crate::domain::clock::Clock::node()),
        }
    }

    /// The same service on the clock the other services of the node use
    /// ([`Clock`](crate::domain::clock::Clock)). Without it the service
    /// reads the clock of the node.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<crate::domain::clock::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Creates a task, or returns the task an earlier request with the same
    /// idempotency key created.
    ///
    /// # Errors
    ///
    /// See [`DomainError`]. Nothing is stored when an error is returned.
    pub async fn create(
        &self,
        ctx: &SecurityContext,
        task: NewTask,
    ) -> Result<CreateTaskOutcome, DomainError> {
        let result = self.create_at(ctx, task, self.clock.now()).await;
        crate::telemetry::created(&result);
        result
    }

    /// [`TaskService::create`] at a given time.
    ///
    /// # Errors
    ///
    /// See [`TaskService::create`].
    pub async fn create_at(
        &self,
        ctx: &SecurityContext,
        task: NewTask,
        now: OffsetDateTime,
    ) -> Result<CreateTaskOutcome, DomainError> {
        let (outcome, _) = self.admit_new(ctx, task, now, None).await?;
        Ok(outcome)
    }

    /// Registers work that already runs: creates the task, gives its lease
    /// to the caller and starts it, in one transaction (PRD §5.6 Registered
    /// Tasks). The task begins in `running`, in a worker session of its
    /// own; no claim ever sees it.
    ///
    /// A call with an idempotency key that was used before changes nothing:
    /// it returns the task, and its lease while the caller still holds it.
    ///
    /// # Errors
    ///
    /// As [`TaskService::create`], and: [`DomainError::Invalid`] for a task
    /// type that is not `registered`, for a `run_after`, a worker name or a
    /// lease the engine does not accept; [`DomainError::Denied`] without
    /// the right to claim; [`DomainError::ConcurrencyLimit`] when the queue
    /// has no free slot and [`DomainError::InvalidState`] when it is on
    /// hold. The call never waits.
    pub async fn register(
        &self,
        ctx: &SecurityContext,
        request: RegisterRequest,
    ) -> Result<Registered, DomainError> {
        let now = self.clock.now();
        if !super::claim::valid_worker_id(&request.worker_id) {
            return Err(DomainError::invalid(
                "worker_id",
                "must be 1 to 128 characters of letters, digits, `.`, `_`, `:` and `-`",
            ));
        }
        if request.task.run_after.is_some() {
            return Err(DomainError::invalid(
                "run_after",
                "a registered task runs already",
            ));
        }
        let lease_secs = request
            .lease
            .map(|lease| {
                u32::try_from(lease.as_secs() + u64::from(lease.subsec_nanos() > 0))
                    .ok()
                    .filter(|secs| *secs >= 1)
                    .ok_or_else(|| DomainError::invalid("lease", "must be at least 1 second"))
            })
            .transpose()?;
        let registering = Registering {
            worker_id: request.worker_id,
            lease_secs,
        };
        let result = self
            .admit_new(ctx, request.task, now, Some(registering))
            .await;
        let (seen, lease) = match result {
            Ok((outcome, lease)) => (Ok(outcome), lease),
            Err(error) => (Err(error), None),
        };
        crate::telemetry::created(&seen);
        let outcome = seen?;
        let replayed = outcome.is_replay();
        let (CreateTaskOutcome::Created(task) | CreateTaskOutcome::Existing(task)) = outcome;
        Ok(Registered {
            task: *task,
            lease,
            replayed,
        })
    }

    /// Creates a task, queued or (for a register call) running and held.
    async fn admit_new(
        &self,
        ctx: &SecurityContext,
        task: NewTask,
        now: OffsetDateTime,
        registering: Option<Registering>,
    ) -> Result<(CreateTaskOutcome, Option<Lease>), DomainError> {
        let Checked {
            idempotency_key,
            input_bytes,
        } = check_request(&task, &self.config, now)?;

        // The type and the queue, as the caller may see them.
        let ty = self
            .catalog
            .task_type(ctx, &task.task_type)
            .await
            .map_err(|error| catalog_error(error, "task_type", reason::UNKNOWN_TASK_TYPE))?;
        if let Some(feature) = ty.later_phase_traits.first() {
            return Err(DomainError::not_available(
                "task_type",
                &format!("the trait `{feature}`"),
            ));
        }
        let queue_name = task
            .queue
            .as_deref()
            .or(ty.default_queue.as_deref())
            .unwrap_or(DEFAULT_QUEUE);
        let queue = self
            .catalog
            .queue(ctx, queue_name)
            .await
            .map_err(|error| catalog_error(error, "queue", reason::UNKNOWN_QUEUE))?;

        // Authorization, before anything is read or written for the caller.
        let tenant_id = ctx.subject_tenant_id();
        let created_by = ctx.subject_id();
        let target = TaskTarget {
            task_id: None,
            owner_tenant_id: Some(tenant_id),
            task_type: Some(&ty.id),
            type_ref: Some(ty.uuid),
            queue: Some(&queue.id),
            queue_ref: Some(queue.uuid),
            created_by: Some(created_by),
            // A policy may limit which owner subjects a caller names.
            owner_id: task.owner_id,
            // Nobody holds a task that is not created yet.
            assignee_subject: None,
        };
        let scope = self
            .authorizer
            .task(ctx, TaskAction::Create, target)
            .await?;
        // No statement is run under the next two answers, so they are
        // decided here in full (`Authorizer::allowed`).
        if task.urgency == Urgency::Critical {
            self.authorizer
                .allowed(ctx, TaskAction::Expedite, target)
                .await?;
        }
        // The caller of a register call is the worker of the task too.
        if registering.is_some() {
            let held = TaskTarget {
                assignee_subject: Some(created_by),
                ..target
            };
            self.authorizer
                .allowed(ctx, TaskAction::Claim, held)
                .await?;
        }

        // Settings and payload.
        check_placement(&ty, &queue)?;
        let priority = task
            .priority
            .map(|priority| {
                u32::try_from(priority)
                    .map_err(|_| DomainError::invalid("priority", "must not be negative"))
            })
            .transpose()?;
        let mut request =
            RequestSettings::from_request(&task.timeouts, task.retry_policy.as_ref(), priority)?;
        // Only a register call sets the lease: there the caller is the
        // worker that must keep it alive.
        request.timeouts.heartbeat_secs = registering.as_ref().and_then(|reg| reg.lease_secs);
        let settings = resolve(&request, &ty, &queue, &self.config)?;
        check_registered(settings.registered, registering.is_some())?;
        validate_payload(&ty.schema, "input", &task.input).map_err(|violation| {
            DomainError::invalid(format!("input{}", violation.pointer), violation.problem)
        })?;
        // The creator must be allowed to do what the task will do. Asked
        // with the creator's own context, before anything is written.
        let asked = authority::questions(&ty.authority, &task.input)?;
        self.prove(ctx, tenant_id, &asked).await?;
        let age_secs = ty
            .authority
            .max_verification_age_secs
            .unwrap_or(self.config.creator_authority.default_verification_age_secs);
        let authority = AuthorityRecord::new(ty.authority.mode, asked, self.clock.now(), age_secs);

        // Identity of the create and fingerprint of the request as sent.
        let dedup_key = identity_hash(&[
            b"idempotency-key",
            created_by.as_bytes(),
            idempotency_key.as_bytes(),
        ]);
        let request_hash = identity_hash(&[&canonical_json(&json!({
            "type": task.task_type,
            "queue": task.queue,
            "input": task.input,
        }))]);

        let scheduled = task.run_after.filter(|at| *at > now);
        let state = if registering.is_some() {
            TaskState::Running
        } else if scheduled.is_some() {
            TaskState::Scheduled
        } else {
            TaskState::Queued
        };
        let depth = if registering.is_some() {
            // A registered task is in no queue and in no deferred set: it
            // takes concurrency slots instead, in its transaction.
            DepthReservation {
                dimension: DepthDimension::TenantDeferred,
                limit: 0,
            }
        } else {
            self.admit(state, &queue).await?
        };

        let priority = settings.priority;
        let draft = TaskDraft {
            id: self.clock.next_id(),
            tenant_id,
            owner_id: task.owner_id,
            created_by,
            created_by_type: ctx.subject_type().map(str::to_owned),
            type_id: ty.uuid,
            type_revision: ty.revision.clone(),
            queue_id: queue.uuid,
            name: task.name.clone(),
            idempotency_key,
            dedup_key,
            request_hash,
            cancellable: task.cancellable,
            propagate_cancel: task.propagate_cancel,
            input: task.input,
            input_bytes,
            urgency: task.urgency,
            priority: i32::try_from(priority).unwrap_or(i32::MAX),
            state,
            run_after: scheduled,
            sla_deadline: task.sla_deadline,
            settings,
            authority: authority.to_json(),
            depth,
            event_data: json!({
                "task_type": ty.id,
                "queue": queue.id,
                "state": state.as_str(),
                "urgency": task.urgency.as_str(),
                "priority": priority,
                "run_after": scheduled.map(OffsetDateTime::unix_timestamp),
            }),
            now,
        };

        let registration = registering.map(|reg| Registration {
            worker_id: reg.worker_id,
            session_id: ids::next_v7(),
            lease_token: Uuid::new_v4(),
            global_limit: queue.global_concurrency_limit.map_or(0, u64::from),
            tenant_limit: queue.per_tenant_concurrency_limit.map_or(0, u64::from),
        });
        let names = (ty.id.clone(), queue.id.clone());
        self.write_new(ctx, &scope, draft, registration, names)
            .await
    }

    /// Writes a new task, with its lease for a register call, and answers
    /// a repeated request with the task it made the first time.
    async fn write_new(
        &self,
        ctx: &SecurityContext,
        scope: &toolkit_security::AccessScope,
        draft: TaskDraft,
        registration: Option<Registration>,
        (type_id, queue_id): (String, String),
    ) -> Result<(CreateTaskOutcome, Option<Lease>), DomainError> {
        // The draft is shared by the runs of the write: a run the database
        // gave up wrote nothing, and the next one writes the same task.
        let shared_draft = Arc::new(draft.clone());
        let created = retried(|| {
            let store = Arc::clone(&self.store);
            let tx_scope = scope.clone();
            let tx_draft = Arc::clone(&shared_draft);
            let tx_registration = registration.clone();
            self.db.transaction(move |tx| {
                Box::pin(async move {
                    match &tx_registration {
                        // The counters of the tenant are written under
                        // the tenants of the caller's scope (DESIGN §2.1).
                        None => {
                            let counted = tenant_rows(&tx_scope);
                            store.create(tx, &tx_scope, &counted, &tx_draft).await
                        }
                        Some(registration) => {
                            let counted = tenant_rows(&tx_scope);
                            store
                                .register(tx, &tx_scope, &counted, &tx_draft, registration)
                                .await
                        }
                    }
                    .map_err(DomainError::from)
                })
            })
        })
        .await
        .map_err(|error| match error {
            DomainError::ConcurrencyLimit { .. } => DomainError::ConcurrencyLimit {
                retry_after_secs: self.config.queue_depth.retry_after_secs,
            },
            other => self.with_retry_after(other),
        })?;

        match created {
            Created::New(record) => {
                if record.state == TaskState::Queued {
                    // After the commit: a parked claim that wakes finds the task.
                    self.signals.task_ready(record.queue_id);
                }
                let lease_secs = i64::from(draft.settings.lease_secs.max(1));
                let lease = registration.as_ref().map(|registration| Lease {
                    task_id: record.id,
                    domain: DomainId(DEFAULT_DOMAIN.to_owned()),
                    session_id: registration.session_id,
                    lease_token: registration.lease_token,
                    lease_epoch: record.lease_epoch,
                    attempt: record.attempt,
                    deadline: draft.now + time::Duration::seconds(lease_secs),
                    lost: CancellationToken::new(),
                });
                let task = record.into_task(type_id, queue_id);
                Ok((CreateTaskOutcome::Created(Box::new(task)), lease))
            }
            Created::Duplicate {
                task_id,
                request_hash: held,
            } => {
                // Compared with the request that made the task, never with
                // the task's current, changing state.
                if held.as_deref() != Some(draft.request_hash.as_slice()) {
                    return Err(DomainError::invalid_with(
                        "idempotency_key",
                        "the key was used before with a different request",
                        reason::IDEMPOTENCY_KEY_REUSED,
                    ));
                }
                let (holder, lease) = self
                    .replayed(scope, &draft, task_id, registration.is_some())
                    .await?;
                let existing = self.shown(ctx, holder).await?;
                Ok((CreateTaskOutcome::Existing(Box::new(existing)), lease))
            }
        }
    }

    /// The task an earlier request made. A repeated register call gets its
    /// lease again while the caller still holds it; the key of the call
    /// includes the subject, so nobody else is given the token.
    async fn replayed(
        &self,
        scope: &toolkit_security::AccessScope,
        draft: &TaskDraft,
        task_id: Uuid,
        registering: bool,
    ) -> Result<(TaskRecord, Option<Lease>), DomainError> {
        let conn = self.db.conn()?;
        let holder = self
            .store
            .find(&conn, scope, task_id)
            .await?
            .ok_or(DomainError::Denied)?;
        let own = holder
            .assignment
            .as_ref()
            .is_some_and(|held| held.assignee_subject == draft.created_by);
        let (Some(lease_token), true, true) = (holder.lease_token, registering, own) else {
            return Ok((holder, None));
        };
        let lease = self
            .store
            .held_session(&conn, &tenant_rows(scope), task_id, draft.now)
            .await?
            .map(|session| Lease {
                task_id,
                domain: DomainId(DEFAULT_DOMAIN.to_owned()),
                session_id: session.session_id,
                lease_token,
                lease_epoch: holder.lease_epoch,
                attempt: holder.attempt,
                deadline: session.lease_until,
                lost: CancellationToken::new(),
            });
        Ok((holder, lease))
    }

    /// Reads a task.
    ///
    /// # Errors
    ///
    /// [`DomainError::TaskNotFound`] when the task does not exist or the
    /// caller may not read it.
    pub async fn get(&self, ctx: &SecurityContext, task_id: Uuid) -> Result<Task, DomainError> {
        let (mut record, (task_type, queue)) = self.read(ctx, task_id).await?;
        // A report this node holds and has not written yet is shown in
        // place of the stored one, but only while it is the later of the
        // two: another node may have written a later report of the same
        // lease. A task that ended shows what was stored with its end; it
        // keeps its lease token, so the token alone would let an old
        // report of this node through.
        if !record.state.is_terminal()
            && let Some(later) =
                self.progress
                    .later_than(record.id, record.lease_token, record.progress.as_ref())
        {
            record.progress = Some(later);
        }
        Ok(record.into_task(task_type, queue))
    }

    /// Sets the name of a task, or clears it with `None` or an empty name.
    /// A name can change at any time, also after the task ended; it is
    /// never used to run the task.
    ///
    /// # Errors
    ///
    /// [`DomainError::TaskNotFound`]; [`DomainError::Denied`];
    /// [`DomainError::Invalid`] for a name that is too long.
    pub async fn rename(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        name: Option<String>,
    ) -> Result<Task, DomainError> {
        let name = name
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty());
        let limit = usize::try_from(self.config.name_max_chars).unwrap_or(usize::MAX);
        if name
            .as_ref()
            .is_some_and(|name| name.chars().count() > limit)
        {
            return Err(DomainError::invalid(
                "name",
                format!("must be at most {limit} characters"),
            ));
        }
        let scope = self.update_scope(ctx, task_id).await?.1;
        let subject = ctx.subject_id();
        let renamed = retried(|| {
            let store = Arc::clone(&self.store);
            let clock = Arc::clone(&self.clock);
            let (scope, name) = (scope.clone(), name.clone());
            self.db.transaction(move |tx| {
                Box::pin(async move {
                    let now = clock.now();
                    store
                        .rename(tx, &scope, task_id, name.as_deref(), subject, now)
                        .await
                        .map_err(DomainError::from)
                })
            })
        })
        .await?;
        let record = renamed.ok_or(DomainError::TaskNotFound(task_id))?;
        Ok(self.written(ctx, record).await)
    }

    /// The notes of a task; `None` when nobody wrote any.
    ///
    /// # Errors
    ///
    /// [`DomainError::TaskNotFound`] as for [`TaskService::get`].
    pub async fn notes(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Option<TaskNotes>, DomainError> {
        let scope = self.read_scope(ctx, task_id).await?;
        let conn = self.db.conn()?;
        if self.store.find(&conn, &scope, task_id).await?.is_none() {
            return Err(DomainError::TaskNotFound(task_id));
        }
        Ok(self.store.notes(&conn, &scope, task_id).await?)
    }

    /// Writes the notes of a task. The writer names the version it read
    /// (zero for a task without notes), so two writers cannot silently
    /// overwrite each other.
    ///
    /// # Errors
    ///
    /// [`DomainError::TaskNotFound`]; [`DomainError::Denied`];
    /// [`DomainError::Invalid`] for a text that is too long;
    /// [`DomainError::ConcurrentModification`] when the notes changed since
    /// the writer read them.
    pub async fn set_notes(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        update: NotesUpdate,
    ) -> Result<TaskNotes, DomainError> {
        let limit = usize::try_from(self.config.notes_max_chars).unwrap_or(usize::MAX);
        if update.text.chars().count() > limit {
            return Err(DomainError::invalid(
                "text",
                format!("must be at most {limit} characters"),
            ));
        }
        let (seen, scope) = self.update_scope(ctx, task_id).await?;
        let write = NotesWrite {
            text: update.text,
            expected_version: update.expected_version,
            subject: ctx.subject_id(),
            tenant_id: seen.tenant_id,
            now: self.clock.now(),
        };
        retried(|| {
            let store = Arc::clone(&self.store);
            let (scope, write) = (scope.clone(), write.clone());
            self.db.transaction(move |tx| {
                Box::pin(async move {
                    store.set_notes(tx, &scope, task_id, &write).await.map_err(
                        |error| match error {
                            StoreError::LostRace => DomainError::ConcurrentModification,
                            other => other.into(),
                        },
                    )
                })
            })
        })
        .await
    }

    /// One page of the entries of a task, oldest first.
    ///
    /// # Errors
    ///
    /// [`DomainError::TaskNotFound`] as for [`TaskService::get`];
    /// [`DomainError::Invalid`] for a cursor the engine did not make.
    pub async fn entries(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        page: PageRequest,
    ) -> Result<Page<TaskEntry>, DomainError> {
        at_least_one(&page)?;
        let scope = self.read_scope(ctx, task_id).await?;
        let conn = self.db.conn()?;
        if self.store.find(&conn, &scope, task_id).await?.is_none() {
            return Err(DomainError::TaskNotFound(task_id));
        }
        let (items, next_cursor, limit) = self
            .store
            .entries(&conn, &scope, task_id, page.cursor.as_deref(), page.limit)
            .await
            .map_err(|error| match error {
                StoreError::InvalidCursor => {
                    DomainError::invalid("cursor", "is not a valid cursor")
                }
                other => other.into(),
            })?;
        Ok(Page {
            items,
            next_cursor,
            limit,
        })
    }

    /// One entry of a task.
    ///
    /// # Errors
    ///
    /// [`DomainError::TaskNotFound`] as for [`TaskService::get`];
    /// [`DomainError::EntryNotFound`].
    pub async fn entry(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        entry_id: Uuid,
    ) -> Result<TaskEntry, DomainError> {
        let scope = self.read_scope(ctx, task_id).await?;
        let conn = self.db.conn()?;
        if self.store.find(&conn, &scope, task_id).await?.is_none() {
            return Err(DomainError::TaskNotFound(task_id));
        }
        self.store
            .entry(&conn, &scope, task_id, entry_id)
            .await?
            .ok_or(DomainError::EntryNotFound(entry_id))
    }

    /// Finds tasks by their standard fields: one page, in one of the two
    /// sort orders. Ended tasks are read inside the time window only;
    /// unfinished tasks are always found.
    ///
    /// # Errors
    ///
    /// [`DomainError::Invalid`] for a filter, a time range or a cursor a
    /// search does not accept; [`DomainError::Denied`].
    pub async fn search(
        &self,
        ctx: &SecurityContext,
        mut query: SearchQuery,
    ) -> Result<Page<Task>, DomainError> {
        // A cursor keeps the order of its search, as in every list of
        // the platform: the page after the first is read in the order of
        // the first, whatever the request names.
        if let Some(cursor) = query.page.cursor.as_deref() {
            query.order = Cursor::order_of(cursor)?;
        }
        let max = if query.detail == DetailLevel::Full {
            self.config.search_max_top_full
        } else {
            self.config.search_max_top
        };
        at_least_one(&query.page)?;
        let size = query.page.limit.unwrap_or(SEARCH_PAGE).min(max.max(1));
        // A cursor is good for the order and the filter of its search.
        let (filter, fingerprint) = Filter::read(query.filter.as_deref())?;
        let cursor = query
            .page
            .cursor
            .as_deref()
            .map(|text| Cursor::decode(text, query.order, fingerprint.as_deref()))
            .transpose()?;
        let detail = query.detail;
        let by_finish = query.order == SearchOrder::FinishedDesc;
        // One more than the page, to learn whether there is a next page.
        let (scope, plan) = self
            .search_plan(ctx, &query, filter, cursor, u64::from(size) + 1)
            .await?;
        let mut found = {
            let conn = self.db.conn()?;
            self.store.search(&conn, &scope, &plan).await?
        };
        let page_len = usize::try_from(size).unwrap_or(usize::MAX);
        let more = found.len() > page_len;
        found.truncate(page_len);
        let next_cursor = found.last().filter(|_| more).map(|last| {
            match (by_finish, last.terminal_at) {
                (true, Some(at)) => Cursor::Finished(at, last.id),
                _ => Cursor::Created(last.id),
            }
            .encode(fingerprint.as_deref())
        });
        let next_cursor = next_cursor.transpose()?;
        let mut items = Vec::with_capacity(found.len());
        for record in found {
            items.push(trimmed(self.shown(ctx, record).await?, detail));
        }
        Ok(Page {
            items,
            next_cursor,
            limit: size,
        })
    }

    /// Counts the tasks a search would find. The count is exact up to the
    /// configured cap.
    ///
    /// # Errors
    ///
    /// As [`TaskService::search`].
    pub async fn count(
        &self,
        ctx: &SecurityContext,
        mut query: SearchQuery,
    ) -> Result<TaskCount, DomainError> {
        // A count has no order and no page: what a query says about
        // them does not change the number. Over REST a count cannot
        // name them at all.
        query.order = SearchOrder::CreatedDesc;
        let cap = u64::from(self.config.search_max_count);
        let filter = Filter::parse(query.filter.as_deref())?;
        let (scope, plan) = self.search_plan(ctx, &query, filter, None, cap + 1).await?;
        let counted = {
            let conn = self.db.conn()?;
            self.store.count(&conn, &scope, &plan).await?
        };
        Ok(TaskCount {
            count: counted.min(cap),
            capped: counted > cap,
        })
    }

    /// Checks a search and makes it ready to run.
    async fn search_plan(
        &self,
        ctx: &SecurityContext,
        query: &SearchQuery,
        filter: Filter,
        cursor: Option<Cursor>,
        limit: u64,
    ) -> Result<(TaskScopes, SearchPlan), DomainError> {
        // A search of one task type has the window the operator set for
        // that type, when there is one.
        let (default_days, max_days) = self.config.search_window_days(filter.only_type());
        let window = Window::new(
            query.from,
            query.to,
            self.clock.now(),
            default_days,
            max_days,
        )?;
        // A policy may limit the tasks a caller reads by their type,
        // queue, creator, owner or holder: the answer goes into the read
        // that finds the tasks.
        let answer = self.authorizer.tasks(ctx, TaskAction::Read, None).await?;
        let scope = super::bound(self.catalog.as_ref(), ctx, answer).await?;

        // A filter names queues and task types as the registry does.
        let mut references = HashMap::new();
        for (field, name) in filter.names() {
            let found = if field == Field::Queue {
                self.catalog.queue(ctx, &name).await.map(|queue| queue.uuid)
            } else {
                self.catalog.task_type(ctx, &name).await.map(|ty| ty.uuid)
            };
            match found {
                Ok(uuid) => {
                    references.insert(name, uuid);
                }
                Err(CatalogError::Unavailable(_)) => {
                    return Err(DomainError::Unavailable("the types registry".to_owned()));
                }
                // A name the registry does not know matches no task.
                Err(_) => {}
            }
        }
        let plan = SearchPlan {
            filter: filter.bind(&references),
            window,
            by_finish: query.order == SearchOrder::FinishedDesc,
            cursor,
            limit,
        };
        Ok((scope, plan))
    }

    /// Asks the decision point every question of a creator check.
    async fn prove(
        &self,
        ctx: &SecurityContext,
        tenant_id: Uuid,
        asked: &[Verdict],
    ) -> Result<(), DomainError> {
        Ok(self.authorizer.creators(ctx, tenant_id, asked).await?)
    }

    /// The creator's authority for a manual retry. The creator proves it
    /// again, and the new proof is stored with the retry. Anybody else
    /// brings no credential of the creator, so nothing is renewed, and a
    /// proof that is too old stops the retry.
    async fn renewed_authority(
        &self,
        ctx: &SecurityContext,
        seen: &TaskRecord,
        now: OffsetDateTime,
    ) -> Result<Option<Value>, DomainError> {
        let stored = AuthorityRecord::from_json(&seen.authority);
        if stored.verdicts.is_empty() {
            return Ok(None);
        }
        if ctx.subject_id() == seen.created_by {
            self.prove(ctx, seen.tenant_id, &stored.verdicts).await?;
            return Ok(Some(stored.renewed(now).to_json()));
        }
        if stored.expired(now) {
            return Err(DomainError::AuthorityExpired);
        }
        Ok(None)
    }

    /// Answers a resource gear that got a call from a worker: does the
    /// call belong to a running task, and what was the creator of that task
    /// proved to be allowed to do. The resource gear decides with it.
    ///
    /// # Errors
    ///
    /// [`DomainError::TaskNotFound`]; [`DomainError::Denied`].
    pub async fn lookup(
        &self,
        ctx: &SecurityContext,
        request: LookupRequest,
    ) -> Result<TaskLookup, DomainError> {
        let known = self.prefetched(request.task_id).await?;
        let names = self.names_of(ctx, &known).await?;
        let scope = match self.decide(ctx, TaskAction::Lookup, &known, &names).await {
            // The answer for a task the caller may not look up is the one
            // for a task that does not exist, so that it tells nobody
            // which task identifiers exist in other tenants.
            Err(DomainError::Denied) => return Err(DomainError::TaskNotFound(request.task_id)),
            other => other?,
        };
        let record = {
            let conn = self.db.conn()?;
            self.store.find(&conn, &scope, request.task_id).await?
        }
        .ok_or(DomainError::TaskNotFound(request.task_id))?;
        let authority = AuthorityRecord::from_json(&record.authority);
        let now = self.clock.now();
        let held = record.state == TaskState::Running
            && record.lease_epoch == request.lease_epoch
            && record
                .assignment
                .as_ref()
                .is_some_and(|held| held.assignee_subject == request.worker_subject);
        Ok(TaskLookup {
            active: held && !authority.expired(now),
            created_by: record.created_by,
            owner_id: record.owner_id,
            owner_tenant_id: record.tenant_id,
            verified_actions: authority
                .verdicts
                .into_iter()
                .map(|verdict| VerifiedAction {
                    resource_type: verdict.resource_type,
                    resource_id: verdict.resource_id,
                    action: verdict.action,
                })
                .collect(),
            verified_until: authority.verified_until,
        })
    }

    /// The task as the caller reads it, and the scope of a change of its
    /// name or notes. Both are allowed after the task ended.
    async fn update_scope(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<(TaskRecord, toolkit_security::AccessScope), DomainError> {
        let (seen, names) = self.read(ctx, task_id).await?;
        let scope = self
            .decide(ctx, TaskAction::Update, &seen.placement(), &names)
            .await?;
        Ok((seen, scope))
    }

    /// Runs a failed task again: back into its queue with fresh retry
    /// budgets. Its history and its attempt counter are kept.
    ///
    /// # Errors
    ///
    /// [`DomainError::TaskNotFound`] for a task the caller cannot read;
    /// [`DomainError::Denied`] without the right to retry and to create;
    /// [`DomainError::InvalidState`] for a task that is not `failed`;
    /// [`DomainError::DepthLimit`] when the tenant's queue is full.
    pub async fn retry(&self, ctx: &SecurityContext, task_id: Uuid) -> Result<Task, DomainError> {
        let (seen, names) = self.read(ctx, task_id).await?;
        // A retry starts work again, so it needs the right to create too:
        // asked as for a new task of this type in this queue, which the
        // caller would create (DESIGN §3.3 Manual retry). No row is
        // inserted under the answer, so it is decided here in full.
        let again = TaskTarget {
            task_id: None,
            owner_tenant_id: Some(seen.tenant_id),
            task_type: Some(&names.0),
            type_ref: Some(seen.type_id),
            queue: Some(&names.1),
            queue_ref: Some(seen.queue_id),
            created_by: Some(ctx.subject_id()),
            owner_id: seen.owner_id,
            assignee_subject: None,
        };
        self.authorizer
            .allowed(ctx, TaskAction::Create, again)
            .await?;
        let scope = self
            .decide(ctx, TaskAction::Retry, &seen.placement(), &names)
            .await?;
        if is_registered(&seen) {
            return Err(super::work::registered_task("retried"));
        }
        if seen.state != TaskState::Failed {
            return Err(DomainError::InvalidState(format!(
                "only a failed task can be retried; the task is {}",
                seen.state.as_str()
            )));
        }
        // The task enters its queue again, so the queue must still take
        // it: the rules may have changed since the task was created.
        self.check_reentry(ctx, &seen).await?;
        let now = self.clock.now();
        let plan = Reenqueue {
            actor: Actor::Subject(ctx.subject_id()),
            queued_limit: self.config.queue_depth.tenant_max_queue_depth,
            authority: self.renewed_authority(ctx, &seen, now).await?,
            now,
        };
        let record = retried(|| {
            let store = Arc::clone(&self.store);
            let (scope, plan) = (scope.clone(), plan.clone());
            self.db.transaction(move |tx| {
                Box::pin(async move {
                    let counted = tenant_rows(&scope);
                    store
                        .reenqueue(tx, &scope, &counted, task_id, &plan)
                        .await
                        .map_err(|error| match error {
                            // Another retry was first, or the task is not
                            // the caller's to change.
                            StoreError::LostRace => DomainError::InvalidState(
                                "only a failed task can be retried".to_owned(),
                            ),
                            other => other.into(),
                        })
                })
            })
        })
        .await
        .map_err(|error| self.with_retry_after(error))?;
        self.signals.task_ready(record.queue_id);
        Ok(self.written(ctx, record).await)
    }

    /// Cancels a task. A task no worker holds ends at once. A task a worker
    /// holds is flagged, and the worker learns it with its next heartbeat;
    /// `graceful` ends the task when the grace time is over, and `forced`
    /// ends it now, even when it is not cancellable.
    ///
    /// # Errors
    ///
    /// [`DomainError::TaskNotFound`]; [`DomainError::Denied`];
    /// [`DomainError::InvalidState`] for a task that has ended, or that is
    /// not cancellable unless the mode is `forced`.
    pub async fn cancel(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        request: CancelRequest,
    ) -> Result<Task, DomainError> {
        if request.mode.code().is_none() {
            return Err(DomainError::invalid(
                "mode",
                "must be requested, graceful or forced",
            ));
        }
        check_reason(request.reason.as_deref())?;
        let (seen, scope) = self.controlled(ctx, task_id, TaskAction::Cancel).await?;
        if !seen.cancellable && request.mode != CancelMode::Forced {
            return Err(DomainError::InvalidState(
                "the task is not cancellable; only a forced cancel ends it".to_owned(),
            ));
        }
        let cancel = Cancel {
            mode: request.mode,
            reason: request.reason,
            actor: Actor::Subject(ctx.subject_id()),
            grace_secs: self.config.cancel_grace_period_secs,
            now: self.clock.now(),
        };
        let store = Arc::clone(&self.store);
        let departed = self
            .controlling(task_id, &scope, move |tx, scope, engine| {
                let store = Arc::clone(&store);
                let cancel = cancel.clone();
                Box::pin(async move { store.cancel(tx, &scope, &engine, task_id, &cancel).await })
            })
            .await?;
        // Only a task that a worker held gives a slot back when it ends. A
        // task that was only flagged, or that no worker held, changes
        // nothing for the claims that wait.
        if departed.wakes_claims() {
            self.signals.task_ready(departed.record.queue_id);
        }
        Ok(self.written(ctx, departed.record).await)
    }

    /// Pauses a task. A queued task leaves its queue; a task in another
    /// state is flagged and becomes `paused` when it would enter its queue.
    /// A worker that holds the task learns it with its next heartbeat.
    /// Pausing a paused task changes nothing.
    ///
    /// # Errors
    ///
    /// [`DomainError::TaskNotFound`]; [`DomainError::Denied`];
    /// [`DomainError::InvalidState`] for a task that has ended;
    /// [`DomainError::DepthLimit`] when the tenant's deferred tasks are at
    /// their limit.
    pub async fn pause(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        reason: String,
    ) -> Result<Task, DomainError> {
        check_pause_reason(&reason)?;
        let (seen, scope) = self.controlled(ctx, task_id, TaskAction::Pause).await?;
        // A pause would hold the task back from a queue it is never in,
        // and its worker cannot stop work the engine did not start.
        if is_registered(&seen) {
            return Err(super::work::registered_task("paused"));
        }
        let pause = Pause {
            reason,
            subject: ctx.subject_id(),
            deferred_limit: self.config.queue_depth.tenant_max_deferred_tasks,
            now: self.clock.now(),
        };
        let store = Arc::clone(&self.store);
        let record = self
            .controlling(task_id, &scope, move |tx, scope, engine| {
                let store = Arc::clone(&store);
                let pause = pause.clone();
                Box::pin(async move { store.pause(tx, &scope, &engine, task_id, &pause).await })
            })
            .await?;
        Ok(self.written(ctx, record).await)
    }

    /// Ends the pause of a task. A `paused` task goes back into its queue;
    /// this is never refused. Resuming a task that is not paused changes
    /// nothing.
    ///
    /// # Errors
    ///
    /// [`DomainError::TaskNotFound`]; [`DomainError::Denied`];
    /// [`DomainError::InvalidState`] for a task that has ended.
    pub async fn resume(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        reason: String,
    ) -> Result<Task, DomainError> {
        check_reason(Some(&reason))?;
        let (_, scope) = self.controlled(ctx, task_id, TaskAction::Pause).await?;
        let unpause = Unpause {
            reason,
            actor: Actor::Subject(ctx.subject_id()),
            queued_limit: self.config.queue_depth.tenant_max_queue_depth,
            now: self.clock.now(),
        };
        let store = Arc::clone(&self.store);
        let (record, ready) = self
            .controlling(task_id, &scope, move |tx, scope, engine| {
                let store = Arc::clone(&store);
                let unpause = unpause.clone();
                Box::pin(async move { store.unpause(tx, &scope, &engine, task_id, &unpause).await })
            })
            .await?;
        if ready {
            self.signals.task_ready(record.queue_id);
        }
        Ok(self.written(ctx, record).await)
    }

    /// Asks for one action on a task the caller has read. The decision
    /// point gets everything a policy may be written on: the tenant, the
    /// type and the queue of the task, its creator and its owner subject
    /// (PRD §5.11). So a policy can give an action to the owners of a task
    /// only, or for one task type or queue only.
    async fn decide(
        &self,
        ctx: &SecurityContext,
        action: TaskAction,
        seen: &Placement,
        (task_type, queue): &Names,
    ) -> Result<toolkit_security::AccessScope, DomainError> {
        let target = TaskTarget {
            task_id: Some(seen.id),
            owner_tenant_id: Some(seen.tenant_id),
            task_type: Some(task_type),
            type_ref: Some(seen.type_id),
            queue: Some(queue),
            queue_ref: Some(seen.queue_id),
            created_by: Some(seen.created_by),
            owner_id: seen.owner_id,
            assignee_subject: seen.assignee_subject,
        };
        Ok(self.authorizer.task(ctx, action, target).await?)
    }

    /// The names of the type and the queue of a task, for a decision
    /// about it and for the answer.
    async fn names_of(
        &self,
        ctx: &SecurityContext,
        task: &Placement,
    ) -> Result<Names, DomainError> {
        super::names(self.catalog.as_ref(), ctx, task.type_id, task.queue_id).await
    }

    /// One task as the engine reads it **before** the decision about it
    /// (DESIGN §3.3 Authorization Model, prefetch): the decision point is
    /// told whose task it is, of what type, in which queue, who created it
    /// and who holds it. Only these columns are read, and they are used
    /// for the question only. What the caller gets, and what a call
    /// changes, comes from a read or a write under the scope the decision
    /// point answers with.
    async fn prefetched(&self, task_id: Uuid) -> Result<Placement, DomainError> {
        let conn = self.db.conn()?;
        let engine = engine_scope(EngineScopeReason::Prefetch);
        self.store
            .placement(&conn, &engine, task_id)
            .await?
            .ok_or(DomainError::TaskNotFound(task_id))
    }

    /// The task as the caller reads it, and the scope of a control action
    /// on it. A task that has ended takes no control.
    async fn controlled(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        action: TaskAction,
    ) -> Result<(TaskRecord, toolkit_security::AccessScope), DomainError> {
        let (seen, names) = self.read(ctx, task_id).await?;
        let scope = self.decide(ctx, action, &seen.placement(), &names).await?;
        if seen.state.is_terminal() {
            return Err(ended(&seen));
        }
        Ok((seen, scope))
    }

    /// Runs a control write in its own transaction. A write that lost a
    /// race with another change of the task is tried again on the task as
    /// it is then.
    async fn controlling<T, F>(
        &self,
        task_id: Uuid,
        scope: &toolkit_security::AccessScope,
        write: F,
    ) -> Result<T, DomainError>
    where
        T: Send + 'static,
        F: for<'tx> Fn(
                &'tx toolkit_db::secure::DbTx<'tx>,
                toolkit_security::AccessScope,
                toolkit_security::AccessScope,
            ) -> std::pin::Pin<
                Box<dyn std::future::Future<Output = Result<T, StoreError>> + Send + 'tx>,
            > + Send
            + Sync
            + Clone
            + 'static,
    {
        let mut tries = 0;
        loop {
            let outcome = retried(|| {
                let scope_in = scope.clone();
                let write_in = write.clone();
                self.db.transaction(move |tx| {
                    Box::pin(async move {
                        let counted = tenant_rows(&scope_in);
                        write_in(tx, scope_in, counted)
                            .await
                            .map_err(DomainError::from)
                    })
                })
            })
            .await;
            match outcome {
                Err(DomainError::LeaseLost) => {
                    tries += 1;
                    let conn = self.db.conn()?;
                    match self.store.find(&conn, scope, task_id).await? {
                        None => return Err(DomainError::TaskNotFound(task_id)),
                        Some(now) if now.state.is_terminal() => return Err(ended(&now)),
                        Some(_) if tries < CONTROL_RETRIES => {}
                        Some(_) => return Err(DomainError::ConcurrentModification),
                    }
                }
                other => return other.map_err(|error| self.with_retry_after(error)),
            }
        }
    }

    /// The conditions a task waits for, or waited for last, oldest first.
    ///
    /// # Errors
    ///
    /// [`DomainError::TaskNotFound`] as for [`TaskService::get`].
    pub async fn wait_conditions(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<Vec<WaitConditionInfo>, DomainError> {
        let scope = self.read_scope(ctx, task_id).await?;
        let conn = self.db.conn()?;
        if self.store.find(&conn, &scope, task_id).await?.is_none() {
            return Err(DomainError::TaskNotFound(task_id));
        }
        Ok(self.store.wait_conditions(&conn, &scope, task_id).await?)
    }

    /// Reads one page of a task's history, oldest first.
    ///
    /// # Errors
    ///
    /// [`DomainError::TaskNotFound`] as for [`TaskService::get`];
    /// [`DomainError::Invalid`] for a cursor the engine did not make.
    pub async fn events(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
        page: PageRequest,
    ) -> Result<Page<TaskEvent>, DomainError> {
        at_least_one(&page)?;
        let scope = self.read_scope(ctx, task_id).await?;
        let conn = self.db.conn()?;
        if self.store.find(&conn, &scope, task_id).await?.is_none() {
            return Err(DomainError::TaskNotFound(task_id));
        }
        let (events, next_cursor, limit) = self
            .store
            .events(&conn, &scope, task_id, page.cursor.as_deref(), page.limit)
            .await
            .map_err(|error| match error {
                StoreError::InvalidCursor => {
                    DomainError::invalid("cursor", "is not a valid cursor")
                }
                other => other.into(),
            })?;
        Ok(Page {
            items: events
                .into_iter()
                .filter_map(crate::domain::events::EventRecord::into_task_event)
                .collect(),
            next_cursor,
            limit,
        })
    }

    /// The scope the caller reads one task with.
    async fn read_scope(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<toolkit_security::AccessScope, DomainError> {
        let known = self.prefetched(task_id).await?;
        let names = self.names_of(ctx, &known).await?;
        self.readable(ctx, &known, &names).await
    }

    /// Asks whether the caller may read a task the engine read.
    async fn readable(
        &self,
        ctx: &SecurityContext,
        known: &Placement,
        names: &Names,
    ) -> Result<toolkit_security::AccessScope, DomainError> {
        match self.decide(ctx, TaskAction::Read, known, names).await {
            // A task the caller may not read does not exist for the caller.
            Err(DomainError::Denied) => Err(DomainError::TaskNotFound(known.id)),
            other => other,
        }
    }

    /// The task as the caller may read it, with the names of its type and
    /// its queue.
    async fn read(
        &self,
        ctx: &SecurityContext,
        task_id: Uuid,
    ) -> Result<(TaskRecord, Names), DomainError> {
        let known = self.prefetched(task_id).await?;
        let mut names = self.names_of(ctx, &known).await?;
        let scope = self.readable(ctx, &known, &names).await?;
        let record = {
            let conn = self.db.conn()?;
            self.store.find(&conn, &scope, task_id).await?
        }
        .ok_or(DomainError::TaskNotFound(task_id))?;
        // The task may have changed its queue between the two reads (a
        // task that was dead-lettered); the names go with the row read last.
        if (record.type_id, record.queue_id) != (known.type_id, known.queue_id) {
            names = self.names_of(ctx, &record.placement()).await?;
        }
        Ok((record, names))
    }

    /// The task with the names of its type and queue. A type or queue that
    /// was removed, or that the reader cannot see, is shown by its registry
    /// reference: the task itself stays readable.
    async fn shown(&self, ctx: &SecurityContext, record: TaskRecord) -> Result<Task, DomainError> {
        super::show_task(self.catalog.as_ref(), ctx, record).await
    }

    /// Checks that a task may enter its queue again, by the rules a create
    /// is checked by (PRD §5.12 Task Type and Queue Trust; DESIGN §3.3
    /// "Type and queue checks on create, move, and re-enqueue"). The type
    /// and the queue are read as the caller sees them now.
    ///
    /// # Errors
    ///
    /// [`DomainError::Invalid`] when the caller no longer sees the type or
    /// the queue, or the type was removed (`task_type`, `queue`); when the
    /// queue takes no tasks, is operated by the platform while the type is
    /// tenant-owned, or no longer accepts the type (`queue`).
    /// [`DomainError::Unavailable`] when the registry does not answer.
    async fn check_reentry(
        &self,
        ctx: &SecurityContext,
        seen: &TaskRecord,
    ) -> Result<(), DomainError> {
        let (type_name, queue_name) =
            super::names(self.catalog.as_ref(), ctx, seen.type_id, seen.queue_id).await?;
        // A type or queue that is gone, or that the caller cannot see, has
        // no name here but its reference, and is unknown by that.
        let ty = self
            .catalog
            .task_type(ctx, &type_name)
            .await
            .map_err(|error| catalog_error(error, "task_type", reason::UNKNOWN_TASK_TYPE))?;
        let queue = self
            .catalog
            .queue(ctx, &queue_name)
            .await
            .map_err(|error| catalog_error(error, "queue", reason::UNKNOWN_QUEUE))?;
        check_placement(&ty, &queue)?;
        Ok(())
    }

    /// The task after a write of this call. The write is committed, so the
    /// answer does not depend on the registry (see [`super::show_written`]).
    async fn written(&self, ctx: &SecurityContext, record: TaskRecord) -> Task {
        super::show_written(self.catalog.as_ref(), ctx, record).await
    }

    fn with_retry_after(&self, error: DomainError) -> DomainError {
        match error {
            DomainError::DepthLimit { dimension, .. } => DomainError::DepthLimit {
                dimension,
                retry_after_secs: self.config.queue_depth.retry_after_secs,
            },
            other => other,
        }
    }

    /// Checks the sampled ceilings and names the exact counter the new task
    /// takes a place in.
    async fn admit(
        &self,
        state: TaskState,
        queue: &QueueSettings,
    ) -> Result<DepthReservation, DomainError> {
        let limits = &self.config.queue_depth;
        if state != TaskState::Queued {
            return Ok(DepthReservation {
                dimension: DepthDimension::TenantDeferred,
                limit: limits.tenant_max_deferred_tasks,
            });
        }
        let queue_limit = queue
            .max_queue_depth
            .unwrap_or(limits.queue_max_queue_depth);
        for (dimension, key, limit) in [
            (DepthDimension::Queue, Some(queue.uuid), queue_limit),
            (DepthDimension::Engine, None, limits.global_max_queue_depth),
        ] {
            if limit > 0 && self.sampled(key).await? >= limit {
                return Err(self.with_retry_after(DomainError::DepthLimit {
                    dimension,
                    retry_after_secs: 0,
                }));
            }
        }
        Ok(DepthReservation {
            dimension: DepthDimension::QueueTenant,
            limit: limits.tenant_max_queue_depth,
        })
    }

    async fn sampled(&self, queue_id: Option<Uuid>) -> Result<u64, DomainError> {
        if let Some(count) = self.depth.fresh(queue_id) {
            return Ok(count);
        }
        let _one_counter = self.depth.counting.lock().await;
        // Another create may have counted while this one waited.
        if let Some(count) = self.depth.fresh(queue_id) {
            return Ok(count);
        }
        let conn = self.db.conn()?;
        let scope = engine_scope(EngineScopeReason::DepthSample);
        let count = self.store.queued_count(&conn, &scope, queue_id).await?;
        self.depth.put(queue_id, count);
        Ok(count)
    }
}

/// How often a control write is tried again after it lost a race.
const CONTROL_RETRIES: u32 = 3;

fn ended(record: &TaskRecord) -> DomainError {
    DomainError::InvalidState(format!(
        "the task has ended; it is {}",
        record.state.as_str()
    ))
}

/// Most characters of the reason of a pause. The reason is kept on the
/// row of the task (`pause_reason`), and this is the length of that
/// column; the reason of a cancel or a resume goes to the history only.
pub const PAUSE_REASON_MAX_CHARS: usize = 256;

fn check_pause_reason(reason: &str) -> Result<(), DomainError> {
    if reason.chars().count() > PAUSE_REASON_MAX_CHARS {
        return Err(DomainError::invalid(
            "reason",
            format!("must be at most {PAUSE_REASON_MAX_CHARS} characters"),
        ));
    }
    Ok(())
}

fn check_reason(reason: Option<&str>) -> Result<(), DomainError> {
    match reason {
        Some(reason) if reason.chars().count() > MESSAGE_MAX_CHARS => Err(DomainError::invalid(
            "reason",
            format!("must be at most {MESSAGE_MAX_CHARS} characters"),
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
#[path = "tasks_tests.rs"]
mod tasks_tests;

#[cfg(test)]
#[path = "controls_tests.rs"]
mod controls_tests;

#[cfg(test)]
#[path = "authority_tests.rs"]
mod authority_tests;

#[cfg(test)]
#[path = "search_tests.rs"]
mod search_tests;

#[cfg(test)]
#[path = "policy_tests.rs"]
mod policy_tests;

#[cfg(test)]
#[path = "registered_tests.rs"]
mod registered_tests;
