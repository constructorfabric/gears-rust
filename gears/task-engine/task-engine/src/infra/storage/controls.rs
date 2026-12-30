//! Stop controls of one task: cancel, pause and resume, and the one way a
//! deferred task enters its queue.

use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{ColumnTrait, Condition, EntityTrait, QueryFilter};
use serde_json::json;
use task_engine_sdk::{CancelMode, TaskEventType, TaskResultCode, TaskState};
use time::OffsetDateTime;
use toolkit_db::secure::{DBRunner, SecureEntityExt, SecureUpdateExt};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::counters::{self, BacklogKey, BacklogPlace};
use super::entity::task_state::{self, Column};
use super::finalize::{EndedRows, Leaving};
use super::task_store::SqlTaskStore;
use super::timers;
use crate::domain::error::DepthDimension;
use crate::domain::events::{Actor, NewEvent};
use crate::domain::repos::{
    Cancel, Departed, Ending, Entry, Fence, Pause, StoreError, TaskStore, Unpause,
};
use crate::domain::tasks::model::TaskRecord;
use crate::domain::timers::{NewTimer, TimerKind, entry_timer};

fn code(state: TaskState) -> i16 {
    state.code().map_or(0, i16::from)
}

fn state_of(row: &task_state::Model) -> TaskState {
    TaskState::from_code(u8::try_from(row.state_code).unwrap_or(0))
}

/// Every live state: a control may reach the task wherever it is.
pub(super) const LIVE_STATES: [TaskState; 7] = [
    TaskState::Scheduled,
    TaskState::Queued,
    TaskState::Blocked,
    TaskState::Paused,
    TaskState::Claimed,
    TaskState::Running,
    TaskState::Waiting,
];

/// The live states in which no worker holds the task.
pub(super) const UNLEASED_STATES: [TaskState; 5] = [
    TaskState::Scheduled,
    TaskState::Queued,
    TaskState::Blocked,
    TaskState::Paused,
    TaskState::Waiting,
];

/// The states in which a worker holds the task.
pub(super) const LEASED_STATES: [TaskState; 2] = [TaskState::Claimed, TaskState::Running];

/// Who ends a task as cancelled, and how.
#[derive(Debug, Clone, Copy)]
pub(super) struct CancelledBy<'a> {
    /// Whether the worker was not asked.
    pub forced: bool,
    /// Who cancelled.
    pub actor: Actor,
    /// Time of the end.
    pub now: OffsetDateTime,
    /// The states the task may be in when it ends. A task that is in none
    /// of them changed since the cancel was decided, and the end is a
    /// lost race.
    pub from: &'a [TaskState],
    /// The lease that ends with the task, when its worker gives it back.
    pub fence: Option<&'a Fence>,
}

impl CancelledBy<'static> {
    /// A cancel that ends the task wherever it is.
    pub(super) const fn anywhere(forced: bool, actor: Actor, now: OffsetDateTime) -> Self {
        Self {
            forced,
            actor,
            now,
            from: &LIVE_STATES,
            fence: None,
        }
    }
}

impl SqlTaskStore {
    async fn live_row<C: DBRunner>(
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
    ) -> Result<task_state::Model, StoreError> {
        task_state::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(Condition::all().add(Column::TaskId.eq(task_id)))
            .one(conn)
            .await?
            .ok_or(StoreError::LostRace)
    }

    async fn shown<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
    ) -> Result<TaskRecord, StoreError> {
        self.find(conn, scope, task_id)
            .await?
            .ok_or_else(|| StoreError::Failed("the task cannot be read back".into()))
    }

    async fn control_event<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        live: &task_state::Model,
        event: (TaskEventType, Actor, serde_json::Value),
        now: OffsetDateTime,
    ) -> Result<(), StoreError> {
        let (event_type, actor, data) = event;
        self.log
            .append(
                conn,
                scope,
                NewEvent {
                    task_id: Some(live.task_id),
                    tenant_id: live.owner_tenant_id,
                    event_type,
                    actor,
                    data,
                    at: now,
                },
            )
            .await?;
        Ok(())
    }

    /// A deferred task (`scheduled`, `waiting` or `paused`) enters its
    /// queue. This is a hand-over and is never refused. While the task is
    /// paused it becomes `paused` instead and stays in the deferred set.
    ///
    /// Returns whether the task is now ready for a claim.
    ///
    /// # Errors
    ///
    /// [`StoreError::LostRace`] when the task changed since `live` was read.
    pub(super) async fn enter_queue<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        live: &task_state::Model,
        entry: &Entry,
    ) -> Result<bool, StoreError> {
        let now = entry.now;
        let from = state_of(live);
        let stays_paused = live.paused_at.is_some() && !entry.clear_pause;
        // A task that waited goes on with the attempt it parked in.
        let resume_pending = from == TaskState::Waiting || live.resume_pending;
        let guard = Condition::all()
            .add(Column::TaskId.eq(live.task_id))
            .add(Column::Revision.eq(live.revision))
            .add(Column::StateCode.eq(live.state_code));
        let none_time = || Expr::value(Option::<OffsetDateTime>::None);

        if stays_paused {
            // The task keeps its place in the deferred set.
            let moved = task_state::Entity::update_many()
                .col_expr(Column::StateCode, Expr::value(code(TaskState::Paused)))
                .col_expr(Column::RunAfter, none_time())
                .col_expr(Column::ResumePending, Expr::value(resume_pending))
                .col_expr(Column::Revision, Expr::col(Column::Revision).add(1))
                .col_expr(Column::UpdatedAt, Expr::value(now))
                .filter(guard)
                .secure()
                .scope_with(scope)
                .exec(conn)
                .await?;
            if moved.rows_affected == 0 {
                return Err(StoreError::LostRace);
            }
            return Ok(false);
        }

        // Counters: out of the deferred set, into the queued one.
        let leaves = live.backlog_shard.and_then(|shard| {
            BacklogKey::of(
                DepthDimension::TenantDeferred,
                live.owner_tenant_id,
                live.queue_id,
                shard,
            )
        });
        let place = BacklogPlace {
            dimension: DepthDimension::QueueTenant,
            tenant: live.owner_tenant_id,
            queue: live.queue_id,
            limit: entry.queued_limit,
            max_shards: self.counter_shards,
            spread: usize::from(live.task_id.as_bytes()[15]),
            guarded: false,
        };
        let backlog_shard = counters::move_backlog(conn, engine, leaves, place, now).await?;

        let mut moved = task_state::Entity::update_many()
            .col_expr(Column::StateCode, Expr::value(code(TaskState::Queued)))
            .col_expr(Column::RunAfter, none_time())
            .col_expr(Column::BacklogShard, Expr::value(backlog_shard))
            .col_expr(Column::ResumePending, Expr::value(resume_pending))
            .col_expr(Column::Revision, Expr::col(Column::Revision).add(1))
            .col_expr(Column::UpdatedAt, Expr::value(now));
        if entry.clear_pause {
            moved = moved
                .col_expr(Column::PauseRootId, Expr::value(Option::<Uuid>::None))
                .col_expr(Column::PausedAt, none_time())
                .col_expr(Column::PausedBy, Expr::value(Option::<Uuid>::None))
                .col_expr(Column::PauseReason, Expr::value(Option::<String>::None));
        }
        let moved = moved
            .filter(guard)
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await?;
        if moved.rows_affected == 0 {
            return Err(StoreError::LostRace);
        }
        let data = json!({"reason": entry.reason, "attempt": live.attempt});
        // A task that leaves a wait is resumed; any other task is queued.
        let event_type = if from == TaskState::Waiting {
            TaskEventType::TaskResumed
        } else {
            TaskEventType::TaskQueued
        };
        self.control_event(conn, scope, live, (event_type, entry.actor, data), now)
            .await?;
        let record = self.shown(conn, scope, live.task_id).await?;
        let queue_timer = entry_timer(
            record.id,
            record.tenant_id,
            TaskState::Queued,
            None,
            record.settings.as_ref(),
            now,
        );
        if let Some(queue_timer) = queue_timer {
            timers::arm_entry(conn, scope, &queue_timer, live.queue_id, now).await?;
        }
        Ok(true)
    }

    /// Ends a task as cancelled, wherever it is.
    pub(super) async fn end_cancelled<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        task_id: Uuid,
        by: &CancelledBy<'_>,
    ) -> Result<Departed, StoreError> {
        let rows = self
            .end_cancelled_rows(conn, scope, engine, task_id, by)
            .await?;
        self.departed(rows)
    }

    /// [`end_cancelled`](Self::end_cancelled) without the record of the
    /// task, for the engine when it ends a task on its own: a task whose
    /// payload cannot be read must end as well.
    pub(super) async fn end_cancelled_rows<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        task_id: Uuid,
        by: &CancelledBy<'_>,
    ) -> Result<EndedRows, StoreError> {
        let CancelledBy {
            forced,
            actor,
            now,
            from,
            fence,
        } = *by;
        let ending = Ending {
            state: TaskState::Cancelled,
            code: if forced {
                TaskResultCode::ForciblyCancelled
            } else {
                TaskResultCode::Cancelled
            },
            output: None,
            error: None,
            warnings: Vec::new(),
            actor,
            timed_out: None,
            own_cancel: false,
            now,
        };
        let leaving = Leaving {
            task_id,
            fence,
            from,
        };
        self.end_rows(conn, scope, engine, leaving, &ending).await
    }

    /// Cancels a task. A task no worker holds ends at once. A task a worker
    /// holds is only flagged, unless the mode is `forced`; with `graceful`
    /// it is ended when the grace time is over.
    ///
    /// # Errors
    ///
    /// [`StoreError::LostRace`] when the task is not live, or changed since
    /// it was read: the caller rolls the transaction back.
    pub async fn cancel<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        task_id: Uuid,
        cancel: &Cancel,
    ) -> Result<Departed, StoreError> {
        let live = Self::live_row(conn, scope, task_id).await?;
        self.cancel_as_read(conn, scope, engine, &live, cancel)
            .await
    }

    /// [`cancel`](Self::cancel) of a task whose live row was read as
    /// `live`. The row may be old by the time this writes: every write
    /// here is guarded by what was read.
    pub(super) async fn cancel_as_read<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        live: &task_state::Model,
        cancel: &Cancel,
    ) -> Result<Departed, StoreError> {
        let now = cancel.now;
        let task_id = live.task_id;
        let leased = state_of(live).is_leased();
        let forced = cancel.mode == CancelMode::Forced;
        let data = json!({
            "mode": cancel.mode.as_str(),
            "reason": cancel.reason,
            "state": state_of(live).as_str(),
        });
        let asked = (TaskEventType::TaskCancelRequested, cancel.actor, data);
        if !leased || forced {
            self.control_event(conn, scope, live, asked, now).await?;
            let by = CancelledBy {
                forced,
                actor: cancel.actor,
                now,
                // "No worker holds it" was read without a lock. A claim
                // that committed since then must not be ended as if nobody
                // held the task: the end then loses its race, and the
                // caller reads the task again and only flags it.
                from: if forced {
                    &LIVE_STATES
                } else {
                    &UNLEASED_STATES
                },
                fence: None,
            };
            return self.end_cancelled(conn, scope, engine, task_id, &by).await;
        }
        if !live.cancel_requested {
            let flagged = task_state::Entity::update_many()
                .col_expr(Column::CancelRequested, Expr::value(true))
                .col_expr(Column::Revision, Expr::col(Column::Revision).add(1))
                .col_expr(Column::UpdatedAt, Expr::value(now))
                .filter(
                    Condition::all()
                        .add(Column::TaskId.eq(task_id))
                        .add(Column::Revision.eq(live.revision)),
                )
                .secure()
                .scope_with(scope)
                .exec(conn)
                .await?;
            if flagged.rows_affected == 0 {
                return Err(StoreError::LostRace);
            }
            self.control_event(conn, scope, live, asked, now).await?;
        }
        if cancel.mode == CancelMode::Graceful {
            // One grace time per task: a second graceful cancel does not
            // push the end out.
            let armed = timers::armed(conn, scope, task_id, TimerKind::CancelGrace).await?;
            if !armed {
                let timer = NewTimer {
                    task_id,
                    tenant_id: live.owner_tenant_id,
                    kind: TimerKind::CancelGrace,
                    fires_at: now + time::Duration::seconds(i64::from(cancel.grace_secs)),
                };
                timers::arm(conn, scope, &timer, now).await?;
            }
        }
        // Only flagged: the worker still holds the task and its slot.
        Ok(Departed {
            record: self.shown(conn, scope, task_id).await?,
            slot_freed: false,
        })
    }

    /// Pauses a task. A queued task becomes `paused` and leaves its queue;
    /// in any other state only the flag is set, and the task becomes
    /// `paused` when it would enter its queue. A task that is already
    /// paused is returned as it is.
    ///
    /// # Errors
    ///
    /// [`StoreError::LostRace`] as for [`SqlTaskStore::cancel`];
    /// [`StoreError::DepthLimit`] when a queued task finds the tenant's
    /// deferred set full.
    pub async fn pause<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        task_id: Uuid,
        pause: &Pause,
    ) -> Result<TaskRecord, StoreError> {
        let now = pause.now;
        let live = Self::live_row(conn, scope, task_id).await?;
        if live.paused_at.is_some() {
            return self.shown(conn, scope, task_id).await;
        }
        let queued = state_of(&live) == TaskState::Queued;
        let mut flagged = task_state::Entity::update_many()
            .col_expr(Column::PauseRootId, Expr::value(Some(task_id)))
            .col_expr(Column::PausedAt, Expr::value(Some(now)))
            .col_expr(Column::PausedBy, Expr::value(Some(pause.subject)))
            .col_expr(Column::PauseReason, Expr::value(Some(pause.reason.clone())))
            .col_expr(Column::Revision, Expr::col(Column::Revision).add(1))
            .col_expr(Column::UpdatedAt, Expr::value(now));
        if queued {
            // Out of the queue, into the deferred set: a choice of the
            // caller, refused when the set is full.
            let leaves = live.backlog_shard.and_then(|shard| {
                BacklogKey::of(
                    DepthDimension::QueueTenant,
                    live.owner_tenant_id,
                    live.queue_id,
                    shard,
                )
            });
            let place = BacklogPlace {
                dimension: DepthDimension::TenantDeferred,
                tenant: live.owner_tenant_id,
                queue: live.queue_id,
                limit: pause.deferred_limit,
                max_shards: self.counter_shards,
                spread: usize::from(task_id.as_bytes()[15]),
                guarded: true,
            };
            let backlog_shard = counters::move_backlog(conn, engine, leaves, place, now).await?;
            flagged = flagged
                .col_expr(Column::StateCode, Expr::value(code(TaskState::Paused)))
                .col_expr(Column::BacklogShard, Expr::value(backlog_shard));
        }
        let flagged = flagged
            .filter(
                Condition::all()
                    .add(Column::TaskId.eq(task_id))
                    .add(Column::Revision.eq(live.revision))
                    .add(Column::PausedAt.is_null()),
            )
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await?;
        if flagged.rows_affected == 0 {
            return Err(StoreError::LostRace);
        }
        if queued {
            // A paused task does not time out of a queue it is not in.
            timers::disarm(conn, scope, task_id, Some(TimerKind::Queue)).await?;
        }
        let data = json!({"reason": pause.reason, "state": state_of(&live).as_str()});
        let actor = Actor::Subject(pause.subject);
        self.control_event(
            conn,
            scope,
            &live,
            (TaskEventType::TaskPaused, actor, data),
            now,
        )
        .await?;
        self.shown(conn, scope, task_id).await
    }

    /// Ends the pause of a task. A `paused` task goes back into its queue;
    /// this is never refused. A task that is not paused is returned as it
    /// is. The flag tells whether the task became ready for a claim.
    ///
    /// # Errors
    ///
    /// [`StoreError::LostRace`] as for [`SqlTaskStore::cancel`].
    pub async fn unpause<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        task_id: Uuid,
        unpause: &Unpause,
    ) -> Result<(TaskRecord, bool), StoreError> {
        let now = unpause.now;
        let live = Self::live_row(conn, scope, task_id).await?;
        // A pause that came from another task is ended there.
        if live.paused_at.is_none() || live.pause_root_id != Some(task_id) {
            return Ok((self.shown(conn, scope, task_id).await?, false));
        }
        let data = json!({"reason": unpause.reason, "state": state_of(&live).as_str()});
        let event = (TaskEventType::TaskUnpaused, unpause.actor, data);
        self.control_event(conn, scope, &live, event, now).await?;
        if state_of(&live) == TaskState::Paused {
            let entry = Entry {
                reason: "unpaused",
                actor: unpause.actor,
                queued_limit: unpause.queued_limit,
                clear_pause: true,
                now,
            };
            let ready = self.enter_queue(conn, scope, engine, &live, &entry).await?;
            return Ok((self.shown(conn, scope, task_id).await?, ready));
        }
        let cleared = task_state::Entity::update_many()
            .col_expr(Column::PauseRootId, Expr::value(Option::<Uuid>::None))
            .col_expr(
                Column::PausedAt,
                Expr::value(Option::<OffsetDateTime>::None),
            )
            .col_expr(Column::PausedBy, Expr::value(Option::<Uuid>::None))
            .col_expr(Column::PauseReason, Expr::value(Option::<String>::None))
            .col_expr(Column::Revision, Expr::col(Column::Revision).add(1))
            .col_expr(Column::UpdatedAt, Expr::value(now))
            .filter(
                Condition::all()
                    .add(Column::TaskId.eq(task_id))
                    .add(Column::Revision.eq(live.revision)),
            )
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await?;
        if cleared.rows_affected == 0 {
            return Err(StoreError::LostRace);
        }
        Ok((self.shown(conn, scope, task_id).await?, false))
    }
}

#[cfg(test)]
#[path = "controls_tests.rs"]
mod controls_tests;
