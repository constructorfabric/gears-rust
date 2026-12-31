//! Worker writes on the gear's database.
//!
//! Every write carries the fence of the worker: the task, the lease token
//! and the subject, in the guarded statement itself. A worker that lost its
//! lease matches no row and changes nothing.

use std::collections::HashMap;

use async_trait::async_trait;
use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{ColumnTrait, Condition, EntityTrait, FromQueryResult, QueryFilter, QuerySelect};
use serde_json::json;
use task_engine_sdk::{TaskEventType, TaskState};
use time::{Duration, OffsetDateTime};
use toolkit_db::secure::{DBRunner, SecureEntityExt, SecureUpdateExt};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::entity::{task_state, worker_session};
use super::finalize::Leaving;
use super::task_store::SqlTaskStore;
use crate::config::TaskEngineConfig;
use crate::domain::dispatch::SESSION_ACTIVE;
use crate::domain::events::{Actor, NewEvent};
use crate::domain::repos::{
    Beat, Departed, Ending, EntryDraft, Fence, LeaseFlags, LeaseView, ProgressSaved, Requeue,
    StoreError, TaskStore, WorkStore,
};
use crate::domain::tasks::model::{Placement, TaskRecord};
use crate::infra::publisher::Events;

fn code(state: TaskState) -> i16 {
    state.code().map_or(0, i16::from)
}

/// Most tasks one read of a heartbeat names.
const HEARTBEAT_READ: usize = 500;

/// The columns of a live task that tell who holds it.
#[derive(Debug, FromQueryResult)]
struct LeaseRow {
    task_id: Uuid,
    state_code: i16,
    lease_token: Option<Uuid>,
    assignee_subject: Option<Uuid>,
    session_id: Option<Uuid>,
    pause_root_id: Option<Uuid>,
    cancel_requested: bool,
    owner_tenant_id: Uuid,
    queue_id: Uuid,
    type_id: Uuid,
    created_by: Uuid,
    owner_id: Option<Uuid>,
}

impl LeaseRow {
    fn state(&self) -> TaskState {
        TaskState::from_code(u8::try_from(self.state_code).unwrap_or(0))
    }
}

/// The part of a guarded write that proves the worker.
fn fenced(fence: &Fence) -> Condition {
    use task_state::Column;
    Condition::all()
        .add(Column::TaskId.eq(fence.task_id))
        .add(Column::LeaseToken.eq(fence.lease_token))
        .add(Column::AssigneeSubject.eq(fence.subject))
}

/// [`WorkStore`] over the gear's database.
#[derive(Debug, Clone)]
pub struct SqlWorkStore {
    tasks: SqlTaskStore,
}

impl SqlWorkStore {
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
            tasks: SqlTaskStore::with_events(config, events),
        }
    }

    /// What the given tasks say about their leases, without their payloads.
    async fn leases<C: DBRunner>(
        conn: &C,
        scope: &AccessScope,
        task_ids: Vec<Uuid>,
    ) -> Result<Vec<LeaseRow>, StoreError> {
        use task_state::Column;
        if task_ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(task_state::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(Condition::all().add(Column::TaskId.is_in(task_ids)))
            .project_all(conn, |query| {
                query
                    .select_only()
                    .columns([
                        Column::TaskId,
                        Column::StateCode,
                        Column::LeaseToken,
                        Column::AssigneeSubject,
                        Column::SessionId,
                        Column::PauseRootId,
                        Column::CancelRequested,
                        Column::OwnerTenantId,
                        Column::QueueId,
                        Column::TypeId,
                        Column::CreatedBy,
                        Column::OwnerId,
                    ])
                    .into_model::<LeaseRow>()
            })
            .await?)
    }
}

#[async_trait]
impl WorkStore for SqlWorkStore {
    async fn task<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
    ) -> Result<Option<TaskRecord>, StoreError> {
        self.tasks.find(conn, scope, task_id).await
    }

    async fn start<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        fence: &Fence,
        default_execution_secs: u32,
        now: OffsetDateTime,
    ) -> Result<Option<TaskRecord>, StoreError> {
        use task_state::Column;

        let Some(mut record) = self.tasks.find(conn, scope, fence.task_id).await? else {
            return Ok(None);
        };
        let holder = record.assignment.as_ref().map(|held| held.assignee_subject);
        if record.lease_token != Some(fence.lease_token) || holder != Some(fence.subject) {
            return Ok(None);
        }
        match record.state {
            // The same lease started the task already: the call is a replay.
            TaskState::Running => return Ok(Some(record)),
            TaskState::Claimed => {}
            _ => return Ok(None),
        }
        let execution_secs = record
            .settings
            .as_ref()
            .map_or(default_execution_secs, |settings| {
                settings.execution_timeout_secs
            });
        let deadline =
            (execution_secs > 0).then(|| now + Duration::seconds(i64::from(execution_secs)));
        let started = task_state::Entity::update_many()
            .col_expr(Column::StateCode, Expr::value(code(TaskState::Running)))
            .col_expr(Column::ExecutionDeadline, Expr::value(deadline))
            .col_expr(
                Column::AssignmentDeadline,
                Expr::value(Option::<OffsetDateTime>::None),
            )
            .col_expr(Column::Revision, Expr::col(Column::Revision).add(1))
            .col_expr(Column::UpdatedAt, Expr::value(now))
            .filter(fenced(fence).add(Column::StateCode.eq(code(TaskState::Claimed))))
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await?;
        if started.rows_affected == 0 {
            return Ok(None);
        }
        self.tasks
            .event_log()
            .append(
                conn,
                scope,
                NewEvent {
                    task_id: Some(record.id),
                    tenant_id: record.tenant_id,
                    event_type: TaskEventType::TaskStarted,
                    actor: Actor::Subject(fence.subject),
                    data: json!({
                        "attempt": record.attempt,
                        "lease_epoch": record.lease_epoch,
                        "worker_id": record.assignment.as_ref().map(|held| held.worker_id.as_str()),
                    }),
                    at: now,
                },
            )
            .await?;
        // The update above changed exactly this, on the row the record was
        // read from: its guard holds the lease, and a lease has one holder.
        record.state = TaskState::Running;
        record.revision += 1;
        record.updated_at = now;
        Ok(Some(record))
    }

    async fn finish<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        fence: &Fence,
        ending: &Ending,
    ) -> Result<Departed, StoreError> {
        let leaving = Leaving {
            task_id: fence.task_id,
            fence: Some(fence),
            from: &[TaskState::Claimed, TaskState::Running],
        };
        self.tasks
            .finalize(conn, scope, engine, leaving, ending)
            .await
    }

    async fn release<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        fence: &Fence,
        requeue: &Requeue,
    ) -> Result<Departed, StoreError> {
        self.tasks
            .requeue(conn, scope, engine, fence.task_id, Some(fence), requeue)
            .await
    }

    async fn add_entry<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        fence: &Fence,
        draft: &EntryDraft,
    ) -> Result<Option<task_engine_sdk::TaskEntry>, StoreError> {
        self.tasks.add_entry(conn, scope, fence, draft).await
    }

    async fn save_progress<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        fence: &Fence,
        progress: &serde_json::Value,
        reported_at: OffsetDateTime,
    ) -> Result<ProgressSaved, StoreError> {
        self.tasks
            .save_progress(conn, scope, fence, progress, reported_at)
            .await
    }

    async fn placement<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        task_id: Uuid,
    ) -> Result<Option<Placement>, StoreError> {
        self.tasks.placement_of(conn, engine, task_id).await
    }

    async fn ends_when_worker_lost<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        task_id: Uuid,
    ) -> Result<bool, StoreError> {
        // The priority of a task is no part of this rule.
        Ok(self
            .tasks
            .settings_of(conn, engine, task_id, 0)
            .await?
            .is_some_and(|settings| settings.worker_lost_ends))
    }

    async fn lease_view<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        task_id: Uuid,
    ) -> Result<Option<LeaseView>, StoreError> {
        Ok(Self::leases(conn, engine, vec![task_id])
            .await?
            .into_iter()
            .next()
            .map(|live| LeaseView {
                lease_token: live.lease_token,
                assignee_subject: live.assignee_subject,
                state: live.state(),
                tenant_id: live.owner_tenant_id,
                queue_id: live.queue_id,
                type_id: live.type_id,
                created_by: live.created_by,
                owner_id: live.owner_id,
            }))
    }

    async fn heartbeat<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        session_id: Uuid,
        worker_subject: Uuid,
        leases: &[Fence],
        now: OffsetDateTime,
    ) -> Result<Option<Beat>, StoreError> {
        use worker_session::Column;

        let live_session = || {
            Condition::all()
                .add(Column::SessionId.eq(session_id))
                .add(Column::WorkerSubject.eq(worker_subject))
                .add(Column::StatusCode.eq(SESSION_ACTIVE))
                .add(Column::LeaseUntil.gt(now))
        };
        let Some(session) = worker_session::Entity::find()
            .secure()
            .scope_with(engine)
            .filter(live_session())
            .one(conn)
            .await?
        else {
            return Ok(None);
        };
        let lease_secs = std::cmp::max(u32::try_from(session.lease_secs).unwrap_or(1), 1);
        let lease_until = now + Duration::seconds(i64::from(lease_secs));
        let renewed = worker_session::Entity::update_many()
            .col_expr(Column::LeaseUntil, Expr::value(lease_until))
            .filter(live_session())
            .secure()
            .scope_with(engine)
            .exec(conn)
            .await?;
        if renewed.rows_affected == 0 {
            return Ok(None);
        }

        // One read per part of the list, so that no statement names more
        // tasks than a database takes well, and one look-up per lease.
        let ids: Vec<Uuid> = leases.iter().map(|fence| fence.task_id).collect();
        let mut rows: HashMap<Uuid, LeaseRow> = HashMap::with_capacity(ids.len());
        for part in ids.chunks(HEARTBEAT_READ) {
            let found = Self::leases(conn, engine, part.to_vec()).await?;
            rows.extend(found.into_iter().map(|row| (row.task_id, row)));
        }
        let leases = leases
            .iter()
            .map(|fence| {
                let flags = rows
                    .get(&fence.task_id)
                    .filter(|row| {
                        row.lease_token == Some(fence.lease_token)
                            && row.assignee_subject == Some(fence.subject)
                            && row.session_id == Some(session_id)
                            && row.state().is_leased()
                    })
                    .map(|row| LeaseFlags {
                        pause_requested: row.pause_root_id.is_some(),
                        cancel_requested: row.cancel_requested,
                    });
                (fence.task_id, flags)
            })
            .collect();
        Ok(Some(Beat {
            lease_until,
            lease_secs,
            leases,
        }))
    }
}
