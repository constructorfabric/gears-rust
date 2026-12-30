//! The one way a task ends.
//!
//! Every move into a terminal state runs [`SqlTaskStore::finalize`], inside
//! the transaction of what caused it. No other code deletes a live state
//! row or writes a result row. The steps keep the lock order of the engine:
//! plain reads, then counters, then the guarded write of the task.

use sea_orm::sea_query::Expr;
use sea_orm::{ActiveValue::Set, ColumnTrait, Condition, EntityTrait, QueryFilter};
use serde_json::json;
use task_engine_sdk::{TaskEventType, TaskState};
use time::OffsetDateTime;
use toolkit_db::secure::{
    DBRunner, SecureDeleteExt, SecureEntityExt, SecureUpdateExt, secure_insert,
};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::counters::{self, BacklogKey};
use super::entity::{dedup, task, task_result, task_state};
use super::payload;
use super::task_store::{SqlTaskStore, WINDOW_CALLER_KEY};
use super::timers;
use super::waits;
use crate::domain::error::DepthDimension;
use crate::domain::events::NewEvent;
use crate::domain::repos::{Departed, Ending, Fence, StoreError};
use crate::domain::slots;
use crate::domain::tasks::model::{error_to_json, warnings_to_json};

fn code(state: TaskState) -> Result<i16, StoreError> {
    state
        .code()
        .map(i16::from)
        .ok_or_else(|| StoreError::Failed("the state has no stored code".into()))
}

/// The event that tells the end of a task.
/// The last year a timestamp column holds on every supported database.
const LAST_STORED_YEAR: i32 = 9999;

const fn terminal_event(state: TaskState) -> TaskEventType {
    match state {
        TaskState::Completed => TaskEventType::TaskCompleted,
        TaskState::Cancelled => TaskEventType::TaskCancelled,
        TaskState::DeadLettered => TaskEventType::TaskDeadLettered,
        _ => TaskEventType::TaskFailed,
    }
}

/// The live task that ends, and what it must look like.
#[derive(Debug, Clone, Copy)]
pub struct Leaving<'a> {
    /// The task.
    pub task_id: Uuid,
    /// The lease that ends the task, for a worker's call.
    pub fence: Option<&'a Fence>,
    /// The states the task may be in.
    pub from: &'a [TaskState],
}

/// The rows of a task that ended, as they were written.
#[derive(Debug)]
pub struct EndedRows {
    /// The part of the task that never changes.
    pub task: task::Model,
    /// The result row.
    pub finished: task_result::Model,
    /// Whether the end gave a concurrency slot back to the queue.
    pub slot_freed: bool,
}

impl SqlTaskStore {
    /// Ends a live task: frees its counters, moves it to its result row and
    /// writes the terminal event.
    ///
    /// [`Leaving::from`] lists the states the task may be in. With a fence, the task
    /// must also be held by that lease, and the result keeps the lease
    /// token, so the same completion can be sent again.
    ///
    /// # Errors
    ///
    /// [`StoreError::LostRace`] when the task is not in `from`, not held by
    /// the fence, or changed since it was read: the caller rolls the
    /// transaction back. [`StoreError::TooLarge`] when the output does not
    /// fit.
    pub async fn finalize<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        leaving: Leaving<'_>,
        ending: &Ending,
    ) -> Result<Departed, StoreError> {
        let rows = self.end_rows(conn, scope, engine, leaving, ending).await?;
        // Built from the two rows in hand; nothing changes them after the
        // write.
        self.departed(rows)
    }

    /// The record of a task that ended, with what its end gave back.
    pub(super) fn departed(&self, rows: EndedRows) -> Result<Departed, StoreError> {
        Ok(Departed {
            record: self.finished_record(rows.task, rows.finished)?,
            slot_freed: rows.slot_freed,
        })
    }

    /// [`finalize`](Self::finalize) without the record of the task: the
    /// rows as they were written.
    ///
    /// For the engine when it ends a task on its own. It needs no record,
    /// and a task whose stored payload cannot be read must still end.
    ///
    /// # Errors
    ///
    /// As [`finalize`](Self::finalize).
    pub(super) async fn end_rows<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        leaving: Leaving<'_>,
        ending: &Ending,
    ) -> Result<EndedRows, StoreError> {
        use task_state::Column;

        let Leaving {
            task_id,
            fence,
            from,
        } = leaving;

        // 0. Plan: plain reads, no locks.
        let Some(ring_slot) = slots::ring_slot(task_id, &self.ring) else {
            return Err(StoreError::LostRace);
        };
        let Some(live) = task_state::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(Condition::all().add(Column::TaskId.eq(task_id)))
            .one(conn)
            .await?
        else {
            return Err(StoreError::LostRace);
        };
        // The immutable part is read once: it gives the retention of the
        // task, and with the result row below it is the record returned.
        let Some(task) = task::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(
                Condition::all()
                    .add(task::Column::Id.eq(task_id))
                    .add(task::Column::RingSlot.eq(ring_slot)),
            )
            .one(conn)
            .await?
        else {
            return Err(StoreError::LostRace);
        };
        let state = TaskState::from_code(u8::try_from(live.state_code).unwrap_or(0));
        let held = fence.is_none_or(|fence| {
            live.lease_token == Some(fence.lease_token)
                && live.assignee_subject == Some(fence.subject)
        });
        if !from.contains(&state) || !held {
            return Err(StoreError::LostRace);
        }
        let old_output = match &live.output {
            Some(stored) => payload::decode(stored, self.max_payload)?.len(),
            None => 0,
        };
        let (output, new_output) = match &ending.output {
            Some(value) => {
                let json = payload::to_json_bytes(value)?;
                let stored = payload::encode(&json, self.compression_threshold)?;
                (Some(stored), json.len())
            }
            None => (None, 0),
        };
        let payload_bytes = usize::try_from(live.payload_bytes)
            .unwrap_or(0)
            .saturating_sub(old_output)
            .saturating_add(new_output);
        // The error and the warnings of the result are not part of this
        // total. Each has the same limit of its own, checked before the
        // call. Counted here, a task with a large input could not be ended
        // with an error at all: not by its worker, and not by the engine.
        if payload_bytes > self.max_payload {
            return Err(StoreError::TooLarge {
                size: payload_bytes,
                limit: self.max_payload,
            });
        }

        // 1. Counters, from the shards the task recorded.
        let slot_freed = state.is_leased()
            && counters::release_slots(
                conn,
                engine,
                live.queue_id,
                live.owner_tenant_id,
                live.queue_slot_shard,
                live.tenant_queue_slot_shard,
                ending.now,
            )
            .await?;
        if let Some(shard) = live.backlog_shard {
            let dimension = match state {
                TaskState::Queued => DepthDimension::QueueTenant,
                _ => DepthDimension::TenantDeferred,
            };
            let key = BacklogKey::of(dimension, live.owner_tenant_id, live.queue_id, shard);
            if let Some(key) = key {
                counters::change_backlog(conn, engine, key, -1, ending.now).await?;
            }
        }

        // 2. The guarded write: the live row goes only if it is still the
        //    row that was planned.
        let mut guard = Condition::all()
            .add(Column::TaskId.eq(task_id))
            .add(Column::Revision.eq(live.revision))
            .add(Column::StateCode.eq(live.state_code));
        if let Some(fence) = fence {
            guard = guard
                .add(Column::LeaseToken.eq(fence.lease_token))
                .add(Column::AssigneeSubject.eq(fence.subject));
        }
        let gone = task_state::Entity::delete_many()
            .filter(guard)
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await?;
        if gone.rows_affected == 0 {
            return Err(StoreError::LostRace);
        }

        // 3. The result row.
        let encoded =
            |value: &serde_json::Value| payload::encode_value(value, self.compression_threshold);
        let attempt = live.attempt;
        let created_at = live.created_at;
        let tenant_id = live.owner_tenant_id;
        let row = task_result::ActiveModel {
            task_id: Set(task_id),
            ring_slot: Set(ring_slot),
            owner_tenant_id: Set(live.owner_tenant_id),
            queue_id: Set(live.queue_id),
            type_id: Set(live.type_id),
            created_by: Set(live.created_by),
            owner_id: Set(live.owner_id),
            urgency_code: Set(live.urgency_code),
            priority: Set(live.priority),
            created_at: Set(live.created_at),
            state_code: Set(code(ending.state)?),
            cancel_requested: Set(live.cancel_requested),
            pause_root_id: Set(None),
            paused_at: Set(None),
            paused_by: Set(None),
            pause_reason: Set(None),
            attempt: Set(live.attempt),
            retry_count: Set(live.retry_count),
            liveness_requeues: Set(live.liveness_requeues),
            revision: Set(live.revision + 1),
            payload_bytes: Set(i32::try_from(payload_bytes).unwrap_or(i32::MAX)),
            context: Set(live.context),
            output: Set(output),
            result_code: Set(ending.code.code().map(i16::from)),
            error_json: Set(ending
                .error
                .as_ref()
                .map(|error| encoded(&error_to_json(error)))
                .transpose()?),
            warnings_json: Set(if ending.warnings.is_empty() {
                None
            } else {
                Some(encoded(&warnings_to_json(&ending.warnings))?)
            }),
            assignee_subject: Set(live.assignee_subject),
            assignee: Set(live.assignee),
            parent_task_id: Set(live.parent_task_id),
            max_active_children: Set(live.max_active_children),
            parent_limited: Set(live.parent_limited),
            held_reason: Set(None),
            claimed_at: Set(live.claimed_at),
            // Kept only for a worker's completion, so its replay is known.
            lease_token: Set(fence.map(|fence| fence.lease_token)),
            lease_epoch: Set(live.lease_epoch),
            deleted_at: Set(live.deleted_at),
            deleted_by: Set(live.deleted_by),
            trash_root_id: Set(live.trash_root_id),
            superseded_by: Set(live.superseded_by),
            dead_lettered_from: Set(live.dead_lettered_from),
            progress_json: Set(live.progress_json),
            updated_at: Set(ending.now),
            terminal_at: Set(ending.now),
            purge_after: Set(self.purge_time(&task, ending.now)),
            predecessors: Set(None),
        };
        let finished = secure_insert::<task_result::Entity>(row, scope, conn).await?;

        self.after_end(conn, scope, task_id, tenant_id, created_at, attempt, ending)
            .await?;

        Ok(EndedRows {
            task,
            finished,
            slot_freed,
        })
    }

    /// What follows the move to the result row: the timers go, the identity
    /// of the create gets its end, and the history gets the terminal event.
    #[allow(
        clippy::too_many_arguments,
        reason = "private continuation of finalize; the values come from its plan"
    )]
    async fn after_end<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        task_id: Uuid,
        tenant_id: Uuid,
        created_at: time::OffsetDateTime,
        attempt: i32,
        ending: &Ending,
    ) -> Result<(), StoreError> {
        // Live-only rows: the timers of the task. Nothing it still waited
        // for will be looked at again.
        timers::disarm(conn, scope, task_id, None).await?;
        waits::close(
            conn,
            scope,
            task_id,
            None,
            task_engine_sdk::WaitConditionState::Cancelled,
            ending.now,
        )
        .await?;

        // 4. The identity of the create outlives the task only for the key
        //    window.
        let key_ends = created_at + self.key_window;
        let of_task = Condition::all()
            .add(dedup::Column::TaskId.eq(task_id))
            .add(dedup::Column::Window.eq(WINDOW_CALLER_KEY));
        if key_ends > ending.now {
            dedup::Entity::update_many()
                .col_expr(dedup::Column::ExpiresAt, Expr::value(Some(key_ends)))
                .filter(of_task)
                .secure()
                .scope_with(scope)
                .exec(conn)
                .await?;
        } else {
            dedup::Entity::delete_many()
                .filter(of_task)
                .secure()
                .scope_with(scope)
                .exec(conn)
                .await?;
        }

        // 5. History.
        let mut data = json!({
            "result_code": ending.code.as_str(),
            "attempt": attempt,
        });
        if let (Some(error), Some(fields)) = (&ending.error, data.as_object_mut()) {
            fields.insert(
                "error".to_owned(),
                json!({
                    "domain": error.domain,
                    "code": error.code,
                    "retryable": error.retryable,
                    "fault": error.fault.as_str(),
                }),
            );
        }
        if let (true, Some(fields)) = (ending.own_cancel, data.as_object_mut()) {
            fields.insert("cancelled_by".to_owned(), json!("worker"));
            let reason = ending
                .warnings
                .iter()
                .find(|warning| warning.code == task_engine_sdk::WORKER_CANCEL_CODE);
            if let Some(reason) = reason {
                fields.insert("reason".to_owned(), json!(reason.message));
            }
        }
        if let Some(deadline) = ending.timed_out {
            self.log
                .append(
                    conn,
                    scope,
                    NewEvent {
                        task_id: Some(task_id),
                        tenant_id,
                        event_type: TaskEventType::TaskTimedOut,
                        actor: ending.actor,
                        data: json!({"deadline": deadline, "attempt": attempt}),
                        at: ending.now,
                    },
                )
                .await?;
        }
        self.log
            .append(
                conn,
                scope,
                NewEvent {
                    task_id: Some(task_id),
                    tenant_id,
                    event_type: terminal_event(ending.state),
                    actor: ending.actor,
                    data,
                    at: ending.now,
                },
            )
            .await?;
        Ok(())
    }
}

impl SqlTaskStore {
    /// When the retention of a task that ends at `now` is over: its own
    /// setting, fixed at creation, or the default. `None` for a task that
    /// is kept forever, and for a time the database cannot hold.
    fn purge_time(&self, task: &task::Model, now: OffsetDateTime) -> Option<OffsetDateTime> {
        let own = task
            .timeouts_json
            .as_ref()
            .and_then(|timeouts| {
                timeouts
                    .get("retention_days")
                    .and_then(serde_json::Value::as_u64)
            })
            .and_then(|days| u32::try_from(days).ok());
        // Zero days is "forever", not "at once".
        let days = own.unwrap_or(self.retention_days);
        if days == 0 {
            return None;
        }
        now.checked_add(time::Duration::days(i64::from(days)))
            .filter(|at| at.year() <= LAST_STORED_YEAR)
    }
}
