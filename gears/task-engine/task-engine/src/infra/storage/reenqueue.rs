//! The one way a finished task becomes live again: a manual retry.

use sea_orm::sea_query::Expr;
use sea_orm::{ActiveValue::Set, ColumnTrait, Condition, EntityTrait, QueryFilter};
use serde_json::json;
use task_engine_sdk::{TaskEventType, TaskState};
use toolkit_db::secure::{
    DBRunner, SecureDeleteExt, SecureEntityExt, SecureUpdateExt, secure_insert,
};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::counters::{self, BacklogPlace};
use super::entity::{dedup, task, task_result, task_state};
use super::payload;
use super::task_store::SqlTaskStore;
use super::timers;
use crate::domain::error::DepthDimension;
use crate::domain::events::NewEvent;
use crate::domain::repos::{Reenqueue, StoreError, TaskStore};
use crate::domain::slots;
use crate::domain::tasks::model::TaskRecord;
use crate::domain::timers::{NewTimer, TimerKind, entry_timer, lifelong_timers};

fn code(state: TaskState) -> i16 {
    state.code().map_or(0, i16::from)
}

impl SqlTaskStore {
    /// `failed` to `queued`: the task runs again with fresh retry budgets.
    /// Its history, its context and its attempt counter are kept; its
    /// previous result is cleared.
    ///
    /// # Errors
    ///
    /// [`StoreError::LostRace`] when the task is not `failed`, or changed
    /// since it was read: the caller rolls the transaction back.
    /// [`StoreError::DepthLimit`] when the tenant's queue is full.
    pub async fn reenqueue<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        task_id: Uuid,
        plan: &Reenqueue,
    ) -> Result<TaskRecord, StoreError> {
        use task_result::Column;

        // Plan.
        let Some(ring_slot) = slots::ring_slot(task_id, &self.ring) else {
            return Err(StoreError::LostRace);
        };
        let finished = task_result::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(
                Condition::all()
                    .add(Column::TaskId.eq(task_id))
                    .add(Column::RingSlot.eq(ring_slot)),
            )
            .one(conn)
            .await?;
        let Some(finished) = finished.filter(|row| row.state_code == code(TaskState::Failed))
        else {
            return Err(StoreError::LostRace);
        };
        let old_output = match &finished.output {
            Some(stored) => payload::decode(stored, self.max_payload)?.len(),
            None => 0,
        };
        let payload_bytes = usize::try_from(finished.payload_bytes)
            .unwrap_or(0)
            .saturating_sub(old_output);

        // Counters: a manual retry is a new admission to the queue.
        let place = BacklogPlace {
            dimension: DepthDimension::QueueTenant,
            tenant: finished.owner_tenant_id,
            queue: finished.queue_id,
            limit: plan.queued_limit,
            max_shards: self.counter_shards,
            spread: usize::from(task_id.as_bytes()[15]),
            guarded: true,
        };
        let backlog_shard = counters::take_backlog(conn, engine, place, plan.now).await?;

        // The guarded write: the result row goes only if it is still the
        // failed task that was planned.
        let gone = task_result::Entity::delete_many()
            .filter(
                Condition::all()
                    .add(Column::TaskId.eq(task_id))
                    .add(Column::RingSlot.eq(ring_slot))
                    .add(Column::Revision.eq(finished.revision))
                    .add(Column::StateCode.eq(code(TaskState::Failed))),
            )
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await?;
        if gone.rows_affected == 0 {
            return Err(StoreError::LostRace);
        }
        let tenant_id = finished.owner_tenant_id;
        let attempt = finished.attempt;
        let row = task_state::ActiveModel {
            task_id: Set(task_id),
            owner_tenant_id: Set(finished.owner_tenant_id),
            queue_id: Set(finished.queue_id),
            type_id: Set(finished.type_id),
            created_by: Set(finished.created_by),
            owner_id: Set(finished.owner_id),
            urgency_code: Set(finished.urgency_code),
            priority: Set(finished.priority),
            created_at: Set(finished.created_at),
            state_code: Set(code(TaskState::Queued)),
            cancel_requested: Set(false),
            pause_root_id: Set(None),
            paused_at: Set(None),
            paused_by: Set(None),
            pause_reason: Set(None),
            attempt: Set(finished.attempt),
            retry_count: Set(0),
            liveness_requeues: Set(0),
            revision: Set(finished.revision + 1),
            payload_bytes: Set(i32::try_from(payload_bytes).unwrap_or(i32::MAX)),
            context: Set(finished.context),
            output: Set(None),
            result_code: Set(None),
            error_json: Set(None),
            warnings_json: Set(None),
            assignee_subject: Set(None),
            assignee: Set(None),
            parent_task_id: Set(finished.parent_task_id),
            max_active_children: Set(finished.max_active_children),
            parent_limited: Set(finished.parent_limited),
            held_reason: Set(None),
            claimed_at: Set(None),
            lease_token: Set(None),
            lease_epoch: Set(finished.lease_epoch),
            deleted_at: Set(finished.deleted_at),
            deleted_by: Set(finished.deleted_by),
            trash_root_id: Set(finished.trash_root_id),
            superseded_by: Set(finished.superseded_by),
            dead_lettered_from: Set(None),
            progress_json: Set(None),
            updated_at: Set(plan.now),
            bg_slot: Set(slots::bg_slot(task_id)),
            run_after: Set(None),
            session_id: Set(None),
            handoff_until: Set(None),
            assignment_deadline: Set(None),
            execution_deadline: Set(None),
            resume_pending: Set(false),
            queue_slot_shard: Set(None),
            type_slot_shard: Set(None),
            tenant_queue_slot_shard: Set(None),
            tenant_type_slot_shard: Set(None),
            backlog_shard: Set(backlog_shard),
            progress_at: Set(None),
        };
        secure_insert::<task_state::Entity>(row, scope, conn).await?;

        // The identity of the create is in use again.
        dedup::Entity::update_many()
            .col_expr(
                dedup::Column::ExpiresAt,
                Expr::value(Option::<time::OffsetDateTime>::None),
            )
            .filter(Condition::all().add(dedup::Column::TaskId.eq(task_id)))
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await?;

        self.log
            .append(
                conn,
                scope,
                NewEvent {
                    task_id: Some(task_id),
                    tenant_id,
                    event_type: TaskEventType::TaskQueued,
                    actor: plan.actor,
                    data: json!({"reason": "reenqueued", "attempt": attempt}),
                    at: plan.now,
                },
            )
            .await?;
        if let Some(authority) = &plan.authority {
            task::Entity::update_many()
                .col_expr(task::Column::AuthorityJson, Expr::value(authority.clone()))
                .filter(task::Column::Id.eq(task_id))
                .secure()
                .scope_with(scope)
                .exec(conn)
                .await?;
        }
        let record = self
            .find(conn, scope, task_id)
            .await?
            .ok_or_else(|| StoreError::Failed("the task cannot be read back".into()))?;

        // Timers: the queue timeout, a lifetime that starts now, and the
        // SLA deadline only if it is still ahead.
        let mut armed: Vec<NewTimer> = Vec::new();
        let settings = record.settings.as_ref();
        armed.extend(entry_timer(
            task_id,
            tenant_id,
            TaskState::Queued,
            None,
            settings,
            plan.now,
        ));
        if let Some(settings) = settings {
            let ahead = record.sla_deadline.filter(|deadline| *deadline > plan.now);
            armed.extend(lifelong_timers(
                task_id, tenant_id, ahead, settings, plan.now,
            ));
        }
        debug_assert!(armed.iter().all(|timer| timer.kind != TimerKind::Scheduled));
        for timer in &armed {
            timers::arm_entry(conn, scope, timer, record.queue_id, plan.now).await?;
        }
        Ok(record)
    }
}
