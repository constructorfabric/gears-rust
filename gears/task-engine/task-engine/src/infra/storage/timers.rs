//! Durable timers in `te_timers`.

use sea_orm::{ActiveValue::Set, ColumnTrait, Condition, EntityTrait, QueryFilter};
use time::{Duration, OffsetDateTime};
use toolkit_db::secure::{DBRunner, SecureDeleteExt, SecureEntityExt, secure_insert};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::entity::{queue_hold, timer};
use crate::domain::authz::untenanted_scope;
use crate::domain::ids;
use crate::domain::repos::StoreError;
use crate::domain::slots;
use crate::domain::timers::{NewTimer, TIMER_PENDING, TimerKind};

/// How long a queue was on hold up to a moment, and whether it is on hold
/// at that moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HeldTime {
    /// The held time `H(queue, at)`, in milliseconds.
    pub ms: i64,
    /// Whether a hold is in force.
    pub held_now: bool,
}

/// The held time of a queue at `at` (DESIGN §3.7 `te_queue_holds`): the
/// total of its ended holds, plus the length so far of the hold in force.
/// A hold whose `until` has passed counts as released at `until`. A queue
/// that was never held has no row and no held time.
#[must_use]
pub fn held_time(hold: Option<&queue_hold::Model>, at: OffsetDateTime) -> HeldTime {
    let Some(hold) = hold else {
        return HeldTime {
            ms: 0,
            held_now: false,
        };
    };
    let Some(held_at) = hold.held_at else {
        return HeldTime {
            ms: hold.held_total_ms,
            held_now: false,
        };
    };
    let end = hold.until.map_or(at, |until| until.min(at));
    let running = i64::try_from((end - held_at).whole_milliseconds().max(0)).unwrap_or(i64::MAX);
    HeldTime {
        ms: hold.held_total_ms.saturating_add(running),
        held_now: hold.until.is_none_or(|until| until > at),
    }
}

/// When a queue timeout that fired is looked at again; `None` when the
/// task waited its whole time and times out now (DESIGN §3.7
/// `te_queue_holds`, Queue timeouts).
///
/// The deadline of the task is the moment its timer was set, plus the
/// timeout, plus the time its queue was on hold since then. While the
/// queue is on hold the deadline still moves, so the timer only comes
/// back for another look.
#[must_use]
pub fn queue_recheck(
    armed: &timer::Model,
    timeout_secs: u32,
    held: HeldTime,
    now: OffsetDateTime,
) -> Option<OffsetDateTime> {
    let timeout = Duration::seconds(i64::from(timeout_secs));
    if held.held_now {
        return Some(now + timeout);
    }
    // A timer that was set before the held time was noted gets no credit.
    let base = armed.held_base_ms.unwrap_or(held.ms);
    let on_hold = Duration::milliseconds(held.ms.saturating_sub(base).max(0));
    let deadline = armed.created_at + timeout + on_hold;
    (deadline > now).then_some(deadline)
}

/// The hold row of a queue, if it was ever held. The table has no tenant
/// column, so no scope of a caller can read it.
pub async fn hold_of<C: DBRunner>(
    conn: &C,
    queue_id: Uuid,
) -> Result<Option<queue_hold::Model>, StoreError> {
    Ok(queue_hold::Entity::find()
        .secure()
        .scope_with(&untenanted_scope())
        .filter(Condition::all().add(queue_hold::Column::QueueId.eq(queue_id)))
        .one(conn)
        .await?)
}

/// Arms the timer of the state a task enters. A queue timeout notes the
/// held time of its queue at this moment, so that the time the queue is
/// on hold afterwards is not counted against the task.
pub async fn arm_entry<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    new: &NewTimer,
    queue_id: Uuid,
    now: OffsetDateTime,
) -> Result<(), StoreError> {
    let held_base_ms = if new.kind == TimerKind::Queue {
        let hold = hold_of(conn, queue_id).await?;
        Some(held_time(hold.as_ref(), now).ms)
    } else {
        None
    };
    insert(conn, scope, new, held_base_ms, now).await
}

/// Arms a timer that is not a queue timeout.
pub async fn arm<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    new: &NewTimer,
    now: OffsetDateTime,
) -> Result<(), StoreError> {
    debug_assert!(
        new.kind != TimerKind::Queue,
        "a queue timeout is armed with `arm_entry`"
    );
    insert(conn, scope, new, None, now).await
}

async fn insert<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    new: &NewTimer,
    held_base_ms: Option<i64>,
    now: OffsetDateTime,
) -> Result<(), StoreError> {
    let row = timer::ActiveModel {
        id: Set(ids::next_v7()),
        task_id: Set(new.task_id),
        owner_tenant_id: Set(new.tenant_id),
        timer_type_code: Set(new.kind.code()),
        // The timers of a task belong to the background shard of the task.
        bg_slot: Set(slots::bg_slot(new.task_id)),
        fires_at: Set(new.fires_at),
        expected_state_code: Set(new
            .kind
            .expected_state()
            .and_then(task_engine_sdk::TaskState::code)
            .map(i16::from)),
        status_code: Set(TIMER_PENDING),
        claimed_by: Set(None),
        claim_until: Set(None),
        held_base_ms: Set(held_base_ms),
        cascade_kind: Set(None),
        cascade_generation: Set(None),
        cascade_after_task_id: Set(None),
        created_at: Set(now),
    };
    secure_insert::<timer::Entity>(row, scope, conn).await?;
    Ok(())
}

/// Removes the timers of a task: of one kind, or all of them.
pub async fn disarm<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    task_id: Uuid,
    kind: Option<TimerKind>,
) -> Result<(), StoreError> {
    let mut of_task = Condition::all().add(timer::Column::TaskId.eq(task_id));
    if let Some(kind) = kind {
        of_task = of_task.add(timer::Column::TimerTypeCode.eq(kind.code()));
    }
    timer::Entity::delete_many()
        .filter(of_task)
        .secure()
        .scope_with(scope)
        .exec(conn)
        .await?;
    Ok(())
}

/// Removes the timers of one kind of several tasks, with one statement.
pub async fn disarm_many<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    task_ids: &[Uuid],
    kind: TimerKind,
) -> Result<(), StoreError> {
    if task_ids.is_empty() {
        return Ok(());
    }
    timer::Entity::delete_many()
        .filter(
            Condition::all()
                .add(timer::Column::TaskId.is_in(task_ids.iter().copied()))
                .add(timer::Column::TimerTypeCode.eq(kind.code())),
        )
        .secure()
        .scope_with(scope)
        .exec(conn)
        .await?;
    Ok(())
}

/// Whether a timer of the kind is armed for the task.
pub async fn armed<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    task_id: Uuid,
    kind: TimerKind,
) -> Result<bool, StoreError> {
    let found = timer::Entity::find()
        .secure()
        .scope_with(scope)
        .filter(
            Condition::all()
                .add(timer::Column::TaskId.eq(task_id))
                .add(timer::Column::TimerTypeCode.eq(kind.code())),
        )
        .one(conn)
        .await?;
    Ok(found.is_some())
}

#[cfg(test)]
#[path = "timers_tests.rs"]
mod timers_tests;
