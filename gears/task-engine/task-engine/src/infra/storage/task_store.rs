//! Tasks in `te_tasks`, `te_task_state` and `te_task_results`.

use std::collections::HashMap;

use async_trait::async_trait;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ActiveValue::Set, ColumnTrait, Condition, DbErr, EntityTrait, FromQueryResult, QuerySelect,
};
use serde_json::{Value, json};
use task_engine_sdk::{
    Assignment, PauseInfo, TaskEventType, TaskResult, TaskResultCode, TaskState, Urgency,
};
use time::OffsetDateTime;
use toolkit_db::secure::{DBRunner, ScopeError, SecureEntityExt, SecureInsertExt, secure_insert};
use toolkit_security::AccessScope;

use crate::domain::authz::{TaskScopes, untenanted_scope};
use uuid::Uuid;

use super::counters::{self, BacklogPlace};
use super::entity::{
    dedup, queue_hold, task, task_result, task_state, tenant_queue_backlog, worker_session,
};
use super::event_log::{EventLog, EventLogError};
use super::payload::{self, PayloadError};
use super::timers;
use crate::config::{RingConfig, TaskEngineConfig};
use crate::domain::dispatch::{SESSION_ACTIVE, SlotKey, shard_room};
use crate::domain::error::DepthDimension;
use crate::domain::events::{Actor, EventRecord, NewEvent};
use crate::domain::repos::{
    Cancel, Created, Departed, NotesWrite, Pause, Reenqueue, StoreError, TaskStore, Unpause,
};
use crate::domain::search::SearchPlan;
use crate::domain::slots;
use crate::domain::tasks::model::{
    HeldSession, Placement, Registration, TaskDraft, TaskRecord, error_from_json, retry_to_json,
    settings_from_json, timeouts_to_json, warnings_from_json,
};
use crate::domain::timers::{entry_timer, lifelong_timers};
use crate::infra::publisher::Events;

/// Kind of an identity in `te_dedup`: the caller's idempotency key.
pub(super) const WINDOW_CALLER_KEY: i16 = 1;

impl From<PayloadError> for StoreError {
    fn from(error: PayloadError) -> Self {
        Self::Failed(Box::new(error))
    }
}

impl From<EventLogError> for StoreError {
    fn from(error: EventLogError) -> Self {
        match error {
            EventLogError::InvalidCursor => Self::InvalidCursor,
            EventLogError::Scope(source) => Self::from(source),
            EventLogError::Publish(crate::infra::publisher::PublishError::NotReady) => {
                Self::Unavailable("event publishing")
            }
            EventLogError::Publish(crate::infra::publisher::PublishError::Outbox(source)) => {
                super::contention::of_outbox(&source).unwrap_or_else(|| {
                    Self::Failed(Box::new(EventLogError::Publish(
                        crate::infra::publisher::PublishError::Outbox(source),
                    )))
                })
            }
            other => Self::Failed(Box::new(other)),
        }
    }
}

/// `true` when an insert that ignores conflicts wrote nothing.
fn not_inserted(error: &ScopeError) -> bool {
    matches!(error, ScopeError::Db(DbErr::RecordNotInserted))
}

fn code_of(code: Option<u8>, what: &str) -> Result<i16, StoreError> {
    code.map(i16::from)
        .ok_or_else(|| StoreError::Failed(format!("{what} has no stored code").into()))
}

fn to_i32(value: usize) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

fn to_u32(value: i32) -> u32 {
    u32::try_from(value).unwrap_or(0)
}

/// The columns `te_task_state` and `te_task_results` share, as far as a
/// reader needs them.
struct StateColumns {
    state_code: i16,
    urgency_code: i16,
    priority: i32,
    cancel_requested: bool,
    pause_root_id: Option<Uuid>,
    paused_at: Option<time::OffsetDateTime>,
    paused_by: Option<Uuid>,
    pause_reason: Option<String>,
    attempt: i32,
    retry_count: i32,
    liveness_requeues: i32,
    revision: i64,
    payload_bytes: i32,
    context: Option<Vec<u8>>,
    output: Option<Vec<u8>>,
    result_code: Option<i16>,
    error_json: Option<Vec<u8>>,
    warnings_json: Option<Vec<u8>>,
    progress_json: Option<serde_json::Value>,
    assignee_subject: Option<Uuid>,
    assignee: Option<String>,
    max_active_children: Option<i32>,
    claimed_at: Option<time::OffsetDateTime>,
    lease_token: Option<Uuid>,
    lease_epoch: i64,
    updated_at: time::OffsetDateTime,
    run_after: Option<time::OffsetDateTime>,
    terminal_at: Option<time::OffsetDateTime>,
}

macro_rules! shared_columns {
    ($row:expr, run_after: $run_after:expr, terminal_at: $terminal_at:expr) => {
        StateColumns {
            state_code: $row.state_code,
            urgency_code: $row.urgency_code,
            priority: $row.priority,
            cancel_requested: $row.cancel_requested,
            pause_root_id: $row.pause_root_id,
            paused_at: $row.paused_at,
            paused_by: $row.paused_by,
            pause_reason: $row.pause_reason,
            attempt: $row.attempt,
            retry_count: $row.retry_count,
            liveness_requeues: $row.liveness_requeues,
            revision: $row.revision,
            payload_bytes: $row.payload_bytes,
            context: $row.context,
            output: $row.output,
            result_code: $row.result_code,
            error_json: $row.error_json,
            warnings_json: $row.warnings_json,
            progress_json: $row.progress_json,
            assignee_subject: $row.assignee_subject,
            assignee: $row.assignee,
            max_active_children: $row.max_active_children,
            claimed_at: $row.claimed_at,
            lease_token: $row.lease_token,
            lease_epoch: $row.lease_epoch,
            updated_at: $row.updated_at,
            run_after: $run_after,
            terminal_at: $terminal_at,
        }
    };
}

/// [`TaskStore`] over the gear's database.
#[derive(Debug, Clone)]
pub struct SqlTaskStore {
    pub(super) log: EventLog,
    pub(super) ring: RingConfig,
    pub(super) compression_threshold: usize,
    pub(super) max_payload: usize,
    /// Largest page of the entries of a task.
    pub(super) entries_page_max: u64,
    pub(super) counter_shards: u16,
    pub(super) key_window: time::Duration,
    /// Retention of a task whose own setting cannot be read, in days.
    pub(super) retention_days: u32,
    /// The most queued tasks of one tenant in one queue; zero for no limit,
    /// and then no depth counter is kept.
    pub(super) tenant_depth_limit: u64,
}

/// The places taken in one shard of a counter.
#[derive(Debug, FromQueryResult)]
struct UsedRow {
    used: i32,
}

/// The columns of a task that the decision point is told, as the live row
/// and the result row both have them.
#[derive(Debug, FromQueryResult)]
struct PlacementRow {
    owner_tenant_id: Uuid,
    type_id: Uuid,
    queue_id: Uuid,
    created_by: Uuid,
    owner_id: Option<Uuid>,
    assignee_subject: Option<Uuid>,
}

impl PlacementRow {
    const fn of(self, id: Uuid) -> Placement {
        Placement {
            id,
            tenant_id: self.owner_tenant_id,
            type_id: self.type_id,
            queue_id: self.queue_id,
            created_by: self.created_by,
            owner_id: self.owner_id,
            assignee_subject: self.assignee_subject,
        }
    }
}

/// The columns of a task row that hold its settings.
#[derive(Debug, FromQueryResult)]
struct SettingsRow {
    id: Uuid,
    owner_tenant_id: Uuid,
    retry_policy_json: Option<Value>,
    timeouts_json: Option<Value>,
}

/// Most tasks whose unreadable settings were reported that the process
/// remembers.
const REPORTED_MOST: usize = 1_024;

/// Whether the unreadable settings of this task are reported for the first
/// time. When too many tasks are remembered, all are forgotten: each is
/// then reported once more.
fn first_report_of(task_id: Uuid) -> bool {
    static REPORTED: std::sync::Mutex<Option<std::collections::HashSet<Uuid>>> =
        std::sync::Mutex::new(None);
    let mut reported = REPORTED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let reported = reported.get_or_insert_with(std::collections::HashSet::new);
    if reported.len() >= REPORTED_MOST {
        reported.clear();
    }
    reported.insert(task_id)
}

impl SqlTaskStore {
    /// A store that follows the configuration.
    #[must_use]
    pub fn new(config: &TaskEngineConfig) -> Self {
        Self::with_events(config, Events::none())
    }

    /// A store that follows the configuration and sends its events to
    /// `events`.
    #[must_use]
    pub fn with_events(config: &TaskEngineConfig, events: Events) -> Self {
        Self {
            log: EventLog::with_events(config, events),
            ring: config.retention.ring.clone(),
            compression_threshold: usize::try_from(config.compression_threshold_bytes)
                .unwrap_or(usize::MAX),
            max_payload: usize::try_from(config.max_payload_size_bytes).unwrap_or(usize::MAX),
            entries_page_max: u64::from(config.entries_page_max.max(1)),
            counter_shards: config.counter_shards,
            key_window: time::Duration::days(i64::from(config.idempotency_key_window_days)),
            retention_days: config.retention.global_retention_days,
            tenant_depth_limit: config.queue_depth.tenant_max_queue_depth,
        }
    }

    /// The history this store writes to.
    #[must_use]
    pub const fn event_log(&self) -> &EventLog {
        &self.log
    }

    fn ring_slot(&self, id: Uuid) -> i16 {
        slots::ring_slot(id, &self.ring).unwrap_or(0)
    }

    /// Takes the identity of the create and returns the row that holds it
    /// afterwards: the row of this create, or the row of an earlier one.
    async fn take_identity<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        draft: &TaskDraft,
    ) -> Result<dedup::Model, StoreError> {
        let row = dedup::ActiveModel {
            owner_tenant_id: Set(draft.tenant_id),
            dedup_key: Set(draft.dedup_key.to_vec()),
            task_id: Set(draft.id),
            request_hash: Set(Some(draft.request_hash.to_vec())),
            window: Set(WINDOW_CALLER_KEY),
            created_at: Set(draft.now),
            expires_at: Set(None),
        };
        // Never a bare insert: on PostgreSQL a unique violation would end
        // the whole transaction.
        let key = [dedup::Column::OwnerTenantId, dedup::Column::DedupKey];
        let inserted = dedup::Entity::insert(row.clone())
            .secure()
            .scope_with_model(scope, &row)?
            .on_conflict_raw(OnConflict::columns(key).do_nothing_on(key).to_owned())
            .exec(conn)
            .await;
        match inserted {
            Ok(_) => {}
            Err(error) if not_inserted(&error) => {}
            Err(error) => return Err(error.into()),
        }
        // Whether the insert wrote a row is not reported the same way by
        // every backend (MySQL reports an ignored conflict as a success), so
        // the holder is read back: it is this create only if it names this
        // task.
        dedup::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(
                Condition::all()
                    .add(dedup::Column::OwnerTenantId.eq(draft.tenant_id))
                    .add(dedup::Column::DedupKey.eq(draft.dedup_key.to_vec())),
            )
            .one(conn)
            .await?
            .ok_or_else(|| {
                StoreError::Failed("the identity of the create cannot be read back".into())
            })
    }

    /// Takes one place in a depth counter; the shard that gave it is
    /// returned. `None` when the set is not limited.
    async fn take_depth<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        draft: &TaskDraft,
    ) -> Result<Option<i16>, StoreError> {
        let place = BacklogPlace {
            dimension: draft.depth.dimension,
            tenant: draft.tenant_id,
            queue: draft.queue_id,
            limit: draft.depth.limit,
            max_shards: self.counter_shards,
            // The identifier ends in random bits: creates spread over the shards.
            spread: usize::from(draft.id.as_bytes()[15]),
            guarded: true,
        };
        counters::take_backlog(conn, scope, place, draft.now).await
    }

    /// The result of a finished task.
    fn result(&self, code: i16, state: &StateColumns) -> Result<TaskResult, StoreError> {
        let json = |stored: &Option<Vec<u8>>| {
            stored
                .as_deref()
                .map(|stored| payload::decode_value(stored, self.max_payload))
                .transpose()
        };
        Ok(TaskResult {
            code: TaskResultCode::from_code(u8::try_from(code).unwrap_or(0)),
            output: json(&state.output)?,
            error: json(&state.error_json)?.as_ref().and_then(error_from_json),
            warnings: json(&state.warnings_json)?
                .as_ref()
                .map(warnings_from_json)
                .unwrap_or_default(),
        })
    }

    /// Both rows of the given tasks that have not ended, with two reads
    /// however many tasks are named. A task the scope does not show, or that
    /// has ended, is left out.
    pub(super) async fn live_rows<C: DBRunner>(
        conn: &C,
        scope: &AccessScope,
        task_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, (task::Model, task_state::Model)>, StoreError> {
        if task_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut tasks: HashMap<Uuid, task::Model> = task::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(Condition::all().add(task::Column::Id.is_in(task_ids.iter().copied())))
            .all(conn)
            .await?
            .into_iter()
            .map(|row| (row.id, row))
            .collect();
        let live = task_state::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(
                Condition::all().add(task_state::Column::TaskId.is_in(task_ids.iter().copied())),
            )
            .all(conn)
            .await?;
        Ok(live
            .into_iter()
            .filter_map(|row| Some((row.task_id, (tasks.remove(&row.task_id)?, row))))
            .collect())
    }

    /// The settings of a task, from its row alone. No payload is decoded,
    /// so the engine can still apply the timeouts of a task whose payload
    /// cannot be read. `None` when the task or its settings are not there.
    pub(super) async fn settings_of<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
        priority: i32,
    ) -> Result<Option<crate::domain::catalog::resolve::EffectiveSettings>, StoreError> {
        let Some(ring_slot) = slots::ring_slot(task_id, &self.ring) else {
            return Ok(None);
        };
        // Two columns of the row: the input of the task stays in the
        // database.
        let row = task::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(
                Condition::all()
                    .add(task::Column::Id.eq(task_id))
                    .add(task::Column::RingSlot.eq(ring_slot)),
            )
            .project_all(conn, |query| {
                query
                    .select_only()
                    .columns([
                        task::Column::Id,
                        task::Column::OwnerTenantId,
                        task::Column::RetryPolicyJson,
                        task::Column::TimeoutsJson,
                    ])
                    .into_model::<SettingsRow>()
            })
            .await?
            .into_iter()
            .next();
        Ok(row.and_then(|task| {
            Self::settings_from(
                (task.id, task.owner_tenant_id),
                task.timeouts_json.as_ref(),
                task.retry_policy_json.as_ref(),
                priority,
            )
        }))
    }

    /// Whose task it is and where, from its live row, or from its result
    /// row when it has ended. Six columns: no payload is read.
    pub(super) async fn placement_of<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
    ) -> Result<Option<Placement>, StoreError> {
        // The engine makes UUID v7 identifiers only; anything else names
        // no task.
        let Some(ring_slot) = slots::ring_slot(task_id, &self.ring) else {
            return Ok(None);
        };
        let live = {
            use task_state::Column;
            task_state::Entity::find()
                .secure()
                .scope_with(scope)
                .filter(Condition::all().add(Column::TaskId.eq(task_id)))
                .project_all(conn, |query| {
                    query
                        .select_only()
                        .columns([
                            Column::OwnerTenantId,
                            Column::TypeId,
                            Column::QueueId,
                            Column::CreatedBy,
                            Column::OwnerId,
                            Column::AssigneeSubject,
                        ])
                        .into_model::<PlacementRow>()
                })
                .await?
        };
        if let Some(row) = live.into_iter().next() {
            return Ok(Some(row.of(task_id)));
        }
        let finished = {
            use task_result::Column;
            task_result::Entity::find()
                .secure()
                .scope_with(scope)
                .filter(
                    Condition::all()
                        .add(Column::TaskId.eq(task_id))
                        .add(Column::RingSlot.eq(ring_slot)),
                )
                .project_all(conn, |query| {
                    query
                        .select_only()
                        .columns([
                            Column::OwnerTenantId,
                            Column::TypeId,
                            Column::QueueId,
                            Column::CreatedBy,
                            Column::OwnerId,
                            Column::AssigneeSubject,
                        ])
                        .into_model::<PlacementRow>()
                })
                .await?
        };
        Ok(finished.into_iter().next().map(|row| row.of(task_id)))
    }

    /// The settings a task was created with. `None` when the stored form
    /// cannot be read: the callers then treat the task by the defaults of
    /// the engine (no retry, the default lease and timeouts, no rule of
    /// its type), so that it can still be read, cancelled and ended. That
    /// is never silent: every such read is counted, and the value that is
    /// wrong is logged with the task, once per task and process (a list
    /// that is read again and again must not fill the log).
    fn settings(
        task: &task::Model,
        priority: i32,
    ) -> Option<crate::domain::catalog::resolve::EffectiveSettings> {
        Self::settings_from(
            (task.id, task.owner_tenant_id),
            task.timeouts_json.as_ref(),
            task.retry_policy_json.as_ref(),
            priority,
        )
    }

    /// [`Self::settings`], from the two columns that hold the settings.
    fn settings_from(
        (task_id, tenant_id): (Uuid, Uuid),
        timeouts: Option<&Value>,
        retry_policy: Option<&Value>,
        priority: i32,
    ) -> Option<crate::domain::catalog::resolve::EffectiveSettings> {
        let read = settings_from_json(
            timeouts.unwrap_or(&Value::Null),
            retry_policy.unwrap_or(&Value::Null),
            priority,
        );
        match read {
            Ok(settings) => Some(settings),
            Err(error) => {
                crate::telemetry::settings_unreadable();
                if !first_report_of(task_id) {
                    return None;
                }
                tracing::warn!(
                    %task_id,
                    %tenant_id,
                    %error,
                    "the stored settings of a task cannot be read; the defaults of the engine apply to it"
                );
                None
            }
        }
    }

    /// The record of a task that has not ended.
    pub(super) fn live_record(
        &self,
        task: task::Model,
        live: task_state::Model,
    ) -> Result<TaskRecord, StoreError> {
        let run_after = live.run_after;
        let columns = shared_columns!(live, run_after: run_after, terminal_at: None);
        self.record(task, columns)
    }

    /// The record of a task that has ended.
    pub(super) fn finished_record(
        &self,
        task: task::Model,
        finished: task_result::Model,
    ) -> Result<TaskRecord, StoreError> {
        let terminal_at = Some(finished.terminal_at);
        let columns = shared_columns!(finished, run_after: None, terminal_at: terminal_at);
        self.record(task, columns)
    }

    fn record(&self, task: task::Model, state: StateColumns) -> Result<TaskRecord, StoreError> {
        let result = match state.result_code {
            Some(code) => Some(self.result(code, &state)?),
            None => None,
        };
        let state_code = u8::try_from(state.state_code).unwrap_or(0);
        let urgency_code = u8::try_from(state.urgency_code).unwrap_or(u8::MAX);
        let pause = match (state.pause_root_id, state.paused_at, state.paused_by) {
            (Some(root_id), Some(paused_at), Some(paused_by)) => Some(PauseInfo {
                root_id,
                paused_at,
                paused_by,
                reason: state.pause_reason.unwrap_or_default(),
            }),
            _ => None,
        };
        let assignment = match (state.assignee_subject, state.assignee, state.claimed_at) {
            (Some(assignee_subject), Some(worker_id), Some(claimed_at)) => Some(Assignment {
                assignee_subject,
                worker_id,
                claimed_at,
                lease_epoch: state.lease_epoch,
            }),
            _ => None,
        };
        let settings = Self::settings(&task, state.priority);
        Ok(TaskRecord {
            id: task.id,
            type_id: task.type_id,
            queue_id: task.queue_id,
            tenant_id: task.owner_tenant_id,
            owner_id: task.owner_id,
            created_by: task.created_by,
            authority: task.authority_json,
            name: task.name,
            state: TaskState::from_code(state_code),
            urgency: Urgency::from_code(urgency_code),
            priority: state.priority,
            cancellable: task.cancellable,
            cancel_requested: state.cancel_requested,
            progress: state
                .progress_json
                .as_ref()
                .and_then(crate::domain::progress::from_json),
            pause,
            attempt: to_u32(state.attempt),
            retry_count: to_u32(state.retry_count),
            liveness_requeues: to_u32(state.liveness_requeues),
            revision: state.revision,
            run_after: state.run_after,
            sla_deadline: task.sla_deadline,
            parent_task_id: task.parent_task_id,
            wait_for_children: task.wait_for_children,
            propagate_cancel: task.propagate_cancel,
            max_active_children: state.max_active_children.map(to_u32),
            assignment,
            lease_token: state.lease_token,
            lease_epoch: state.lease_epoch,
            payload_bytes: usize::try_from(state.payload_bytes).unwrap_or(0),
            input: payload::decode_value(&task.input, self.max_payload)?,
            context: state
                .context
                .map(|stored| payload::decode_value(&stored, self.max_payload))
                .transpose()?,
            result,
            settings,
            created_at: task.created_at,
            updated_at: state.updated_at,
            terminal_at: state.terminal_at,
        })
    }
}

/// The lease a registered task is written with.
struct HeldLease<'a> {
    registration: &'a Registration,
    queue_slot_shard: Option<i16>,
    tenant_queue_slot_shard: Option<i16>,
}

impl SqlTaskStore {
    /// Takes one place of a concurrency counter of the queue of a draft,
    /// with a guarded update; the shard that gave it is returned. `None`
    /// when the counter has no limit. [`StoreError::NoSlot`] when every
    /// shard is full.
    async fn take_slot<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        draft: &TaskDraft,
        tenant: Option<Uuid>,
        limit: u64,
    ) -> Result<Option<i16>, StoreError> {
        if limit == 0 {
            return Ok(None);
        }
        let key = SlotKey {
            tenant,
            queue: draft.queue_id,
        };
        // What each shard may hold now. The counter is read for it: after
        // a change of the limit, places may still be held in shards the
        // new layout does not have, and they count against the limit.
        let used = counters::used(conn, engine, key).await?;
        let rooms = shard_room(limit, self.counter_shards, &used);
        // The identifier ends in random bits: registrations spread over
        // the shards.
        let first = usize::from(draft.id.as_bytes()[15]);
        for step in 0..rooms.len() {
            let index = (first + step).rem_euclid(rooms.len());
            let (Ok(shard), Some(room)) = (i16::try_from(index), rooms.get(index)) else {
                continue;
            };
            // Only a shard that was free when the counter was read: see
            // `shard_room`.
            if room.free == 0 {
                continue;
            }
            let most = i32::try_from(room.most).unwrap_or(i32::MAX);
            counters::ensure_slot_row(conn, engine, (key, shard), most, draft.now).await?;
            if counters::change_slot(conn, engine, (key, shard), 1, most, draft.now).await? {
                return Ok(Some(shard));
            }
        }
        Err(StoreError::NoSlot)
    }

    /// Writes the rows of a new task, its timers and its first event. With
    /// a lease the task is written as running and held.
    async fn write<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        draft: &TaskDraft,
        backlog_shard: Option<i16>,
        lease: Option<&HeldLease<'_>>,
    ) -> Result<TaskRecord, StoreError> {
        let ring_slot = self.ring_slot(draft.id);
        let task_row = task::ActiveModel {
            id: Set(draft.id),
            ring_slot: Set(ring_slot),
            type_id: Set(draft.type_id),
            type_revision: Set(draft.type_revision.clone()),
            queue_id: Set(draft.queue_id),
            owner_tenant_id: Set(draft.tenant_id),
            owner_id: Set(draft.owner_id),
            created_by: Set(draft.created_by),
            created_by_type: Set(draft.created_by_type.clone()),
            name: Set(draft.name.clone()),
            name_set_by: Set(draft.name.as_ref().map(|_| draft.created_by)),
            name_set_at: Set(draft.name.as_ref().map(|_| draft.now)),
            idempotency_key: Set(Some(draft.idempotency_key.clone())),
            cancellable: Set(draft.cancellable),
            parent_task_id: Set(None),
            wait_for_children: Set(false),
            propagate_cancel: Set(draft.propagate_cancel),
            input: Set(payload::encode_value(
                &draft.input,
                self.compression_threshold,
            )?),
            retry_policy_json: Set(Some(retry_to_json(&draft.settings.retry))),
            timeouts_json: Set(Some(timeouts_to_json(&draft.settings))),
            sla_deadline: Set(draft.sla_deadline),
            authority_json: Set(draft.authority.clone()),
            license_json: Set(None),
            created_at: Set(draft.now),
        };
        let task_model = secure_insert::<task::Entity>(task_row, scope, conn).await?;

        // A registered task runs from now: its run has a deadline at once.
        let execution_secs = draft.settings.execution_timeout_secs;
        let execution_deadline = lease
            .filter(|_| execution_secs > 0)
            .map(|_| draft.now + time::Duration::seconds(i64::from(execution_secs)));
        let state_row = task_state::ActiveModel {
            task_id: Set(draft.id),
            owner_tenant_id: Set(draft.tenant_id),
            queue_id: Set(draft.queue_id),
            type_id: Set(draft.type_id),
            created_by: Set(draft.created_by),
            owner_id: Set(draft.owner_id),
            urgency_code: Set(code_of(draft.urgency.code(), "the urgency")?),
            priority: Set(draft.priority),
            created_at: Set(draft.now),
            state_code: Set(code_of(draft.state.code(), "the state")?),
            cancel_requested: Set(false),
            pause_root_id: Set(None),
            paused_at: Set(None),
            paused_by: Set(None),
            pause_reason: Set(None),
            attempt: Set(i32::from(lease.is_some())),
            retry_count: Set(0),
            liveness_requeues: Set(0),
            revision: Set(1),
            payload_bytes: Set(to_i32(draft.input_bytes)),
            context: Set(None),
            output: Set(None),
            result_code: Set(None),
            error_json: Set(None),
            warnings_json: Set(None),
            assignee_subject: Set(lease.map(|_| draft.created_by)),
            assignee: Set(lease.map(|lease| lease.registration.worker_id.clone())),
            parent_task_id: Set(None),
            max_active_children: Set(None),
            parent_limited: Set(false),
            held_reason: Set(None),
            claimed_at: Set(lease.map(|_| draft.now)),
            lease_token: Set(lease.map(|lease| lease.registration.lease_token)),
            lease_epoch: Set(i64::from(lease.is_some())),
            deleted_at: Set(None),
            deleted_by: Set(None),
            trash_root_id: Set(None),
            superseded_by: Set(None),
            dead_lettered_from: Set(None),
            progress_json: Set(None),
            updated_at: Set(draft.now),
            bg_slot: Set(slots::bg_slot(draft.id)),
            run_after: Set(draft.run_after),
            session_id: Set(lease.map(|lease| lease.registration.session_id)),
            handoff_until: Set(None),
            assignment_deadline: Set(None),
            execution_deadline: Set(execution_deadline),
            resume_pending: Set(false),
            queue_slot_shard: Set(lease.and_then(|lease| lease.queue_slot_shard)),
            type_slot_shard: Set(None),
            tenant_queue_slot_shard: Set(lease.and_then(|lease| lease.tenant_queue_slot_shard)),
            tenant_type_slot_shard: Set(None),
            backlog_shard: Set(backlog_shard),
            progress_at: Set(None),
        };
        let state_model = secure_insert::<task_state::Entity>(state_row, scope, conn).await?;

        // The timers of the task: of the state it enters, and of its life.
        let entry = entry_timer(
            draft.id,
            draft.tenant_id,
            draft.state,
            draft.run_after,
            Some(&draft.settings),
            draft.now,
        );
        let lifelong = lifelong_timers(
            draft.id,
            draft.tenant_id,
            draft.sla_deadline,
            &draft.settings,
            draft.now,
        );
        for timer in entry.iter().chain(&lifelong) {
            timers::arm_entry(conn, scope, timer, draft.queue_id, draft.now).await?;
        }

        // 4. The first event of the history.
        self.log
            .append(
                conn,
                scope,
                NewEvent {
                    task_id: Some(draft.id),
                    tenant_id: draft.tenant_id,
                    event_type: TaskEventType::TaskCreated,
                    actor: Actor::Subject(draft.created_by),
                    data: draft.event_data.clone(),
                    at: draft.now,
                },
            )
            .await?;

        let run_after = state_model.run_after;
        let columns = shared_columns!(state_model, run_after: run_after, terminal_at: None);
        self.record(task_model, columns)
    }
}

#[async_trait]
impl TaskStore for SqlTaskStore {
    async fn create<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        draft: &TaskDraft,
    ) -> Result<Created, StoreError> {
        // 1. Identity first: a replay takes no place and writes nothing.
        let holder = self.take_identity(conn, scope, draft).await?;
        if holder.task_id != draft.id {
            return Ok(Created::Duplicate {
                task_id: holder.task_id,
                request_hash: holder.request_hash,
            });
        }

        // 2. Depth counter, before any task row. It is a counter of the
        // tenant: it is written under the tenants of the caller's scope.
        let backlog_shard = self.take_depth(conn, engine, draft).await?;

        // 3. Task rows, timers and the first event.
        self.write(conn, scope, draft, backlog_shard, None)
            .await
            .map(|record| Created::New(Box::new(record)))
    }

    async fn register<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        draft: &TaskDraft,
        registration: &Registration,
    ) -> Result<Created, StoreError> {
        // 1. Identity first: a replay takes no place and writes nothing.
        let holder = self.take_identity(conn, scope, draft).await?;
        if holder.task_id != draft.id {
            return Ok(Created::Duplicate {
                task_id: holder.task_id,
                request_hash: holder.request_hash,
            });
        }

        // 2. The task runs from its first moment, so it needs what a claim
        // needs: a queue that is not on hold, and a place under each
        // concurrency limit. Counters first, the queue-wide one before the
        // tenant's, as every claim takes them.
        let held = queue_hold::Entity::find()
            .secure()
            .scope_with(&untenanted_scope())
            .filter(
                Condition::all()
                    .add(queue_hold::Column::QueueId.eq(draft.queue_id))
                    .add(queue_hold::Column::HeldAt.is_not_null()),
            )
            .all(conn)
            .await?
            .into_iter()
            .any(|hold| hold.until.is_none_or(|until| until > draft.now));
        if held {
            return Err(StoreError::QueueHeld);
        }
        let queue_slot_shard = self
            .take_slot(conn, engine, draft, None, registration.global_limit)
            .await?;
        let tenant_queue_slot_shard = self
            .take_slot(
                conn,
                engine,
                draft,
                Some(draft.tenant_id),
                registration.tenant_limit,
            )
            .await?;

        // 3. The session of the task. It never takes another task, so its
        // lease is the lease of this task, however long.
        let lease_secs = draft.settings.lease_secs.max(1);
        let session = worker_session::ActiveModel {
            session_id: Set(registration.session_id),
            worker_subject: Set(draft.created_by),
            worker_id: Set(registration.worker_id.clone()),
            lease_secs: Set(i32::try_from(lease_secs).unwrap_or(i32::MAX)),
            lease_until: Set(draft.now + time::Duration::seconds(i64::from(lease_secs))),
            status_code: Set(SESSION_ACTIVE),
            dedicated: Set(true),
            bg_slot: Set(slots::bg_slot(registration.session_id)),
            created_at: Set(draft.now),
        };
        secure_insert::<worker_session::Entity>(session, &untenanted_scope(), conn).await?;

        // 4. Task rows, timers and the history of a task that was created,
        // claimed and started in one step.
        let lease = HeldLease {
            registration,
            queue_slot_shard,
            tenant_queue_slot_shard,
        };
        let record = self.write(conn, scope, draft, None, Some(&lease)).await?;
        let held_by = json!({
            "worker_id": registration.worker_id,
            "attempt": record.attempt,
            "lease_epoch": record.lease_epoch,
        });
        let mut claimed = held_by.clone();
        if let Some(fields) = claimed.as_object_mut() {
            fields.insert("session_id".to_owned(), json!(registration.session_id));
            fields.insert("registered".to_owned(), json!(true));
        }
        let event = |event_type, data| NewEvent {
            task_id: Some(draft.id),
            tenant_id: draft.tenant_id,
            event_type,
            actor: Actor::Subject(draft.created_by),
            data,
            at: draft.now,
        };
        self.log
            .append_many(
                conn,
                scope,
                vec![
                    event(TaskEventType::TaskClaimed, claimed),
                    event(TaskEventType::TaskStarted, held_by),
                ],
            )
            .await?;
        Ok(Created::New(Box::new(record)))
    }

    async fn held_session<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        task_id: Uuid,
        now: OffsetDateTime,
    ) -> Result<Option<HeldSession>, StoreError> {
        let live = task_state::Entity::find()
            .secure()
            .scope_with(engine)
            .filter(Condition::all().add(task_state::Column::TaskId.eq(task_id)))
            .one(conn)
            .await?;
        let Some(session_id) = live.and_then(|live| live.session_id) else {
            return Ok(None);
        };
        let session = worker_session::Entity::find()
            .secure()
            .scope_with(&untenanted_scope())
            .filter(
                Condition::all()
                    .add(worker_session::Column::SessionId.eq(session_id))
                    .add(worker_session::Column::StatusCode.eq(SESSION_ACTIVE))
                    .add(worker_session::Column::LeaseUntil.gt(now)),
            )
            .one(conn)
            .await?;
        Ok(session.map(|session| HeldSession {
            session_id,
            lease_until: session.lease_until,
        }))
    }

    async fn placement<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        id: Uuid,
    ) -> Result<Option<Placement>, StoreError> {
        self.placement_of(conn, scope, id).await
    }

    async fn find<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        id: Uuid,
    ) -> Result<Option<TaskRecord>, StoreError> {
        // The engine makes UUID v7 identifiers only; anything else names no
        // task.
        let Some(ring_slot) = slots::ring_slot(id, &self.ring) else {
            return Ok(None);
        };
        let Some(task_model) = task::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(
                Condition::all()
                    .add(task::Column::Id.eq(id))
                    .add(task::Column::RingSlot.eq(ring_slot)),
            )
            .one(conn)
            .await?
        else {
            return Ok(None);
        };
        let live = task_state::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(Condition::all().add(task_state::Column::TaskId.eq(id)))
            .one(conn)
            .await?;
        if let Some(live) = live {
            let run_after = live.run_after;
            let columns = shared_columns!(live, run_after: run_after, terminal_at: None);
            return self.record(task_model, columns).map(Some);
        }
        let finished = task_result::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(
                Condition::all()
                    .add(task_result::Column::TaskId.eq(id))
                    .add(task_result::Column::RingSlot.eq(ring_slot)),
            )
            .one(conn)
            .await?;
        let Some(finished) = finished else {
            return Ok(None);
        };
        let terminal_at = Some(finished.terminal_at);
        let columns = shared_columns!(finished, run_after: None, terminal_at: terminal_at);
        self.record(task_model, columns).map(Some)
    }

    async fn events<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<(Vec<EventRecord>, Option<String>, u32), StoreError> {
        let page = self.log.list(conn, scope, task_id, cursor, limit).await?;
        Ok((page.events, page.next_cursor, page.limit))
    }

    async fn cancel<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        task_id: Uuid,
        cancel: &Cancel,
    ) -> Result<Departed, StoreError> {
        Self::cancel(self, conn, scope, engine, task_id, cancel).await
    }

    async fn pause<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        task_id: Uuid,
        pause: &Pause,
    ) -> Result<TaskRecord, StoreError> {
        Self::pause(self, conn, scope, engine, task_id, pause).await
    }

    async fn unpause<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        task_id: Uuid,
        unpause: &Unpause,
    ) -> Result<(TaskRecord, bool), StoreError> {
        Self::unpause(self, conn, scope, engine, task_id, unpause).await
    }

    async fn rename<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
        name: Option<&str>,
        subject: Uuid,
        now: time::OffsetDateTime,
    ) -> Result<Option<TaskRecord>, StoreError> {
        Self::rename(self, conn, scope, task_id, name, subject, now).await
    }

    async fn notes<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
    ) -> Result<Option<task_engine_sdk::TaskNotes>, StoreError> {
        Self::notes(self, conn, scope, task_id).await
    }

    async fn set_notes<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
        write: &NotesWrite,
    ) -> Result<task_engine_sdk::TaskNotes, StoreError> {
        Self::set_notes(self, conn, scope, task_id, write).await
    }

    async fn entries<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
        cursor: Option<&str>,
        limit: Option<u32>,
    ) -> Result<(Vec<task_engine_sdk::TaskEntry>, Option<String>, u32), StoreError> {
        Self::entries(self, conn, scope, task_id, cursor, limit).await
    }

    async fn entry<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
        entry_id: Uuid,
    ) -> Result<Option<task_engine_sdk::TaskEntry>, StoreError> {
        Self::entry(self, conn, scope, task_id, entry_id).await
    }

    async fn search<C: DBRunner>(
        &self,
        conn: &C,
        scope: &TaskScopes,
        plan: &SearchPlan,
    ) -> Result<Vec<TaskRecord>, StoreError> {
        Self::search(self, conn, scope, plan).await
    }

    async fn count<C: DBRunner>(
        &self,
        conn: &C,
        scope: &TaskScopes,
        plan: &SearchPlan,
    ) -> Result<u64, StoreError> {
        Self::count(self, conn, scope, plan).await
    }

    async fn wait_conditions<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
    ) -> Result<Vec<task_engine_sdk::WaitConditionInfo>, StoreError> {
        let rows = super::waits::rows(conn, scope, task_id).await?;
        Ok(rows.into_iter().map(super::waits::info).collect())
    }

    async fn reenqueue<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        task_id: Uuid,
        plan: &Reenqueue,
    ) -> Result<TaskRecord, StoreError> {
        Self::reenqueue(self, conn, scope, engine, task_id, plan).await
    }

    async fn queued_count<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        queue_id: Option<Uuid>,
    ) -> Result<u64, StoreError> {
        // With a per-tenant limit every queued task holds a place in a
        // depth counter, so the depth is the sum of a few small rows. The
        // task rows are counted only when no such counter is kept: that
        // count reads every queued row, and for all queues it has no index.
        if self.tenant_depth_limit > 0
            && let Some(dimension) = DepthDimension::QueueTenant.code()
        {
            use tenant_queue_backlog::Column;
            let mut counted = Condition::all().add(Column::DimensionCode.eq(dimension));
            if let Some(queue_id) = queue_id {
                counted = counted.add(Column::QueueId.eq(queue_id));
            }
            let used = tenant_queue_backlog::Entity::find()
                .secure()
                .scope_with(scope)
                .filter(counted)
                .project_all(conn, |query| {
                    query
                        .select_only()
                        .column(Column::Used)
                        .into_model::<UsedRow>()
                })
                .await?;
            return Ok(used
                .into_iter()
                .map(|row| u64::try_from(row.used).unwrap_or(0))
                .sum());
        }
        let queued = code_of(TaskState::Queued.code(), "the state")?;
        let mut filter = Condition::all().add(task_state::Column::StateCode.eq(queued));
        if let Some(queue_id) = queue_id {
            filter = filter.add(task_state::Column::QueueId.eq(queue_id));
        }
        Ok(task_state::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(filter)
            .count(conn)
            .await?)
    }
}

#[cfg(test)]
#[path = "task_store_tests.rs"]
mod task_store_tests;
