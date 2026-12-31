//! The one way a leased task goes back to run again.

use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{ColumnTrait, Condition, EntityTrait, QueryFilter};
use serde_json::json;
use task_engine_sdk::{TaskEventType, TaskState};
use time::{Duration, OffsetDateTime};
use toolkit_db::secure::{DBRunner, SecureEntityExt, SecureUpdateExt};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::controls::{CancelledBy, LEASED_STATES};
use super::counters::{self, BacklogPlace};
use super::entity::task_state;
use super::payload;
use super::task_store::SqlTaskStore;
use super::timers;
use super::waits;
use crate::domain::error::DepthDimension;
use crate::domain::events::NewEvent;
use crate::domain::publication::timestamp;
use crate::domain::repos::{Departed, Fence, Requeue, StoreError, TaskStore};
use crate::domain::tasks::model::{TaskRecord, error_to_json};
use crate::domain::timers::{NewTimer, TimerKind, entry_timer};
use crate::domain::waits::Park;

fn code(state: TaskState) -> i16 {
    state.code().map_or(0, i16::from)
}

/// Leaves the wait conditions of the task as its next claim must find
/// them, and returns the conditions of a new wait.
///
/// A task that parks gets its new group; the events name its
/// conditions, so they are stored first. When the attempt is over (a
/// failure that is tried again, a lost worker), the conditions that
/// ended are removed: the next attempt starts anew and must not be
/// told what this one waited for. A worker that only gives the task
/// back did not end the attempt, and the conditions stay for the
/// worker that goes on with it.
async fn settle_waits<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    task_id: Uuid,
    tenant_id: Uuid,
    requeue: &Requeue,
    voluntary: bool,
) -> Result<Vec<Uuid>, StoreError> {
    if let Some(park) = &requeue.park {
        return waits::set_group(conn, scope, task_id, tenant_id, park, requeue.now).await;
    }
    if !voluntary {
        waits::forget_ended(conn, scope, task_id).await?;
    }
    Ok(Vec::new())
}

impl SqlTaskStore {
    /// Takes a leased task from its worker and puts it back: into its queue,
    /// or into `scheduled` when a delay is asked for.
    ///
    /// A task that was asked to cancel is not put back. It ends as
    /// `cancelled`, and the record that comes back is the finished one.
    ///
    /// With a fence the task must be held by that lease (a worker gives it
    /// back). Without one the engine takes it (a lost worker, a revoked
    /// claim).
    ///
    /// # Errors
    ///
    /// [`StoreError::LostRace`] when the task is not leased, not held by
    /// the fence, or changed since it was read: the caller rolls the
    /// transaction back. [`StoreError::DepthLimit`] when a delay was a
    /// choice and the tenant's deferred tasks are at their limit.
    pub async fn requeue<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        engine: &AccessScope,
        task_id: Uuid,
        fence: Option<&Fence>,
        requeue: &Requeue,
    ) -> Result<Departed, StoreError> {
        use task_state::Column;

        // A task its worker gave back continues its attempt at the next
        // claim. A task taken from a lost worker, or tried again after a
        // failure, starts a new one.
        let voluntary = !requeue.liveness_failure && requeue.retry_error.is_none();
        let failure = match &requeue.retry_error {
            Some(error) => Some(payload::encode_value(
                &error_to_json(error),
                self.compression_threshold,
            )?),
            None => None,
        };

        // Plan.
        let Some(live) = task_state::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(Condition::all().add(Column::TaskId.eq(task_id)))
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
        // Only a task that runs can be parked.
        let parkable = requeue.park.is_none() || state == TaskState::Running;
        if !state.is_leased() || !held || !parkable {
            return Err(StoreError::LostRace);
        }
        // A cancel was asked for while a worker held the task, and the
        // lease ends here without the worker ending the task. Nobody is
        // left to answer the request, and a task without a lease is
        // cancelled at once: the task ends instead of going back, and is
        // never offered to another worker.
        if live.cancel_requested {
            let by = CancelledBy {
                forced: false,
                actor: requeue.actor,
                now: requeue.now,
                from: &LEASED_STATES,
                fence,
            };
            return self.end_cancelled(conn, scope, engine, task_id, &by).await;
        }
        let delay = requeue.delay_secs.filter(|secs| *secs > 0);
        let (target, run_after) = match (&requeue.park, delay) {
            (Some(_), _) => (TaskState::Waiting, None),
            (None, Some(secs)) => (
                TaskState::Scheduled,
                Some(requeue.now + Duration::seconds(i64::from(secs))),
            ),
            // A paused task does not go back into its queue.
            (None, None) if live.paused_at.is_some() => (TaskState::Paused, None),
            (None, None) => (TaskState::Queued, None),
        };
        // A task that is not in its queue counts as deferred.
        let deferred = target != TaskState::Queued;

        // Counters: the slots go back; the task takes a place in the set
        // it enters. A worker that asks for a delay makes a choice, and is
        // refused when the deferred set is full. Everything else is a
        // re-entry and is never refused.
        let slot_freed = counters::release_slots(
            conn,
            engine,
            live.queue_id,
            live.owner_tenant_id,
            live.queue_slot_shard,
            live.tenant_queue_slot_shard,
            requeue.now,
        )
        .await?;
        let place = BacklogPlace {
            dimension: if deferred {
                DepthDimension::TenantDeferred
            } else {
                DepthDimension::QueueTenant
            },
            tenant: live.owner_tenant_id,
            queue: live.queue_id,
            limit: if deferred {
                requeue.deferred_limit
            } else {
                requeue.queued_limit
            },
            max_shards: self.counter_shards,
            spread: usize::from(task_id.as_bytes()[15]),
            // A task that becomes `paused` on its way back is handed over
            // and never refused.
            guarded: deferred && voluntary && target != TaskState::Paused,
        };
        let backlog_shard = counters::take_backlog(conn, engine, place, requeue.now).await?;

        // The guarded write.
        let none_id = || Expr::value(Option::<Uuid>::None);
        let none_time = || Expr::value(Option::<OffsetDateTime>::None);
        let none_shard = || Expr::value(Option::<i16>::None);
        let mut guard = Condition::all()
            .add(Column::TaskId.eq(task_id))
            .add(Column::Revision.eq(live.revision))
            .add(Column::StateCode.eq(live.state_code));
        if let Some(fence) = fence {
            guard = guard
                .add(Column::LeaseToken.eq(fence.lease_token))
                .add(Column::AssigneeSubject.eq(fence.subject));
        }
        let released = task_state::Entity::update_many()
            .col_expr(Column::StateCode, Expr::value(code(target)))
            .col_expr(Column::RunAfter, Expr::value(run_after))
            .col_expr(Column::AssigneeSubject, none_id())
            .col_expr(Column::Assignee, Expr::value(Option::<String>::None))
            .col_expr(Column::SessionId, none_id())
            .col_expr(Column::LeaseToken, none_id())
            .col_expr(Column::ClaimedAt, none_time())
            .col_expr(Column::AssignmentDeadline, none_time())
            .col_expr(Column::ExecutionDeadline, none_time())
            .col_expr(
                Column::ResumePending,
                Expr::value(voluntary && requeue.park.is_none()),
            )
            .col_expr(
                Column::RetryCount,
                Expr::col(Column::RetryCount).add(i32::from(requeue.retry_error.is_some())),
            )
            .col_expr(
                Column::LivenessRequeues,
                Expr::col(Column::LivenessRequeues).add(i32::from(requeue.liveness_failure)),
            )
            .col_expr(Column::QueueSlotShard, none_shard())
            .col_expr(Column::TenantQueueSlotShard, none_shard())
            .col_expr(Column::BacklogShard, Expr::value(backlog_shard))
            .col_expr(Column::Revision, Expr::col(Column::Revision).add(1))
            .col_expr(Column::UpdatedAt, Expr::value(requeue.now))
            .filter(guard);
        let released = match failure {
            // The last failure stays readable while the task waits.
            Some(failure) => released.col_expr(Column::ErrorJson, Expr::value(Some(failure))),
            None => released,
        };
        let released = released.secure().scope_with(scope).exec(conn).await?;
        if released.rows_affected == 0 {
            return Err(StoreError::LostRace);
        }

        let conditions = settle_waits(
            conn,
            scope,
            task_id,
            live.owner_tenant_id,
            requeue,
            voluntary,
        )
        .await?;
        self.log
            .append(
                conn,
                scope,
                NewEvent {
                    task_id: Some(task_id),
                    tenant_id: live.owner_tenant_id,
                    event_type: match (&requeue.retry_error, &requeue.park) {
                        (Some(_), _) => TaskEventType::TaskRetrying,
                        (None, Some(_)) => TaskEventType::TaskWaiting,
                        (None, None) => TaskEventType::TaskQueued,
                    },
                    actor: requeue.actor,
                    data: json!({
                        "reason": requeue.cause,
                        "detail": requeue.reason,
                        "delay_secs": delay,
                        "run_after": timestamp(run_after.unwrap_or(requeue.now)),
                        "wait_condition_id": conditions.first(),
                        "kind": requeue.park.as_ref().map(|_| "timer"),
                        "attempt": live.attempt,
                        "retry_count": live.retry_count + i32::from(requeue.retry_error.is_some()),
                        "error": requeue.retry_error.as_ref().map(|error| json!({
                            "domain": error.domain,
                            "code": error.code,
                        })),
                    }),
                    at: requeue.now,
                },
            )
            .await?;
        if let Some(park) = &requeue.park {
            self.park(conn, scope, &live, park, requeue, &conditions)
                .await?;
        }
        Ok(Departed {
            record: self.entered(conn, scope, &live, requeue.now).await?,
            slot_freed,
        })
    }

    /// The task as it is after it was put back, with the timer of the
    /// state it entered armed.
    async fn entered<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        live: &task_state::Model,
        now: OffsetDateTime,
    ) -> Result<TaskRecord, StoreError> {
        let record = self
            .find(conn, scope, live.task_id)
            .await?
            .ok_or_else(|| StoreError::Failed("the task cannot be read back".into()))?;
        let timer = entry_timer(
            live.task_id,
            record.tenant_id,
            record.state,
            record.run_after,
            record.settings.as_ref(),
            now,
        );
        if let Some(timer) = timer {
            timers::arm_entry(conn, scope, &timer, live.queue_id, now).await?;
        }
        Ok(record)
    }

    /// Stores the wait group of a task that was just parked and arms the
    /// timer of the first thing that is due.
    async fn park<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        live: &task_state::Model,
        park: &Park,
        requeue: &Requeue,
        conditions: &[Uuid],
    ) -> Result<(), StoreError> {
        let now = requeue.now;
        // One event for each condition of the group.
        for condition in conditions {
            self.log
                .append(
                    conn,
                    scope,
                    NewEvent {
                        task_id: Some(live.task_id),
                        tenant_id: live.owner_tenant_id,
                        event_type: TaskEventType::WaitConditionSet,
                        actor: requeue.actor,
                        data: json!({
                            "wait_condition_id": condition,
                            "kind": "timer",
                            "mode": park.mode.as_str(),
                            "conditions": conditions.len(),
                            "timeout_at": park.timeout.map(|(at, _)| timestamp(at)),
                            "timeout_action": park.timeout.map(|(_, action)| action.as_str()),
                            "parked": true,
                        }),
                        at: now,
                    },
                )
                .await?;
        }
        if let Some(fires_at) = park.first_due() {
            let timer = NewTimer {
                task_id: live.task_id,
                tenant_id: live.owner_tenant_id,
                kind: TimerKind::Wait,
                fires_at,
            };
            timers::arm(conn, scope, &timer, now).await?;
        }
        Ok(())
    }
}
