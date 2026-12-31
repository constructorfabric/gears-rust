//! Background work on the gear's database: due timers, expired worker
//! sessions and missed deadlines.

use async_trait::async_trait;
use sea_orm::sea_query::{Expr, ExprTrait, Query};
use sea_orm::{ColumnTrait, Condition, EntityTrait, Order, QueryFilter};
use serde_json::json;
use task_engine_sdk::{
    TaskEventType, TaskResultCode, TaskState, WaitConditionState, WaitMode, WaitTimeoutAction,
};
use time::{Duration, OffsetDateTime};
use toolkit_db::secure::{DBRunner, SecureDeleteExt, SecureEntityExt, SecureUpdateExt};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::background_state;
use super::controls::{CancelledBy, LIVE_STATES};
use super::entity::{task_state, timer, wait_condition, worker_session};
use super::finalize::Leaving;
use super::ids_of;
use super::task_store::SqlTaskStore;
use super::timers;
use super::waits;
use crate::config::TaskEngineConfig;
use crate::domain::dispatch::{SESSION_ACTIVE, SESSION_EXPIRED};
use crate::domain::events::{Actor, NewEvent};
use crate::domain::publication::timestamp;
use crate::domain::repos::{
    BackgroundStore, CounterKind, CounterRef, Ending, Entry, Outcome, Requeue, ScanRules,
    SlotRange, StoreError, TaskStore, TimerClaim,
};
use crate::domain::timers::{
    DueTimer, LeaseEnd, LeaseEndCause, LeaseFacts, NewTimer, TIMER_CLAIMED, TIMER_PENDING,
    TimerKind, lease_end,
};
use crate::domain::waits::{GroupFacts, Verdict, next_due, verdict};
use crate::infra::publisher::Events;

fn code(state: TaskState) -> i16 {
    state.code().map_or(0, i16::from)
}

fn state_of(row: &task_state::Model) -> TaskState {
    TaskState::from_code(u8::try_from(row.state_code).unwrap_or(0))
}

/// [`BackgroundStore`] over the gear's database.
#[derive(Debug, Clone)]
pub struct SqlBackgroundStore {
    pub(super) tasks: SqlTaskStore,
}

impl SqlBackgroundStore {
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

    async fn live<C: DBRunner>(
        conn: &C,
        engine: &AccessScope,
        task_id: Uuid,
    ) -> Result<Option<task_state::Model>, StoreError> {
        Ok(task_state::Entity::find()
            .secure()
            .scope_with(engine)
            .filter(Condition::all().add(task_state::Column::TaskId.eq(task_id)))
            .one(conn)
            .await?)
    }

    /// The timers of a slot range.
    fn in_slots(slots: SlotRange) -> Condition {
        use timer::Column;
        Condition::all()
            .add(Column::BgSlot.gte(slots.0))
            .add(Column::BgSlot.lte(slots.1))
    }

    /// Timers that are due and wait to be taken.
    fn due(slots: SlotRange, now: OffsetDateTime) -> Condition {
        use timer::Column;
        Self::in_slots(slots)
            .add(Column::StatusCode.eq(TIMER_PENDING))
            .add(Column::FiresAt.lte(now))
            .add(Self::known_kind())
    }

    /// Timers of a kind this version fires. One of another kind was armed
    /// by a newer version of the engine (during an upgrade, or after a
    /// step back): it is not taken, so that it is still there, with its
    /// time, when an instance that knows the kind has the shard.
    fn known_kind() -> sea_orm::sea_query::SimpleExpr {
        timer::Column::TimerTypeCode.is_in(TimerKind::known_codes())
    }

    /// Gives a timer back that this instance took and cannot fire: it
    /// waits again, with the time it had.
    async fn give_back_timer<C: DBRunner>(
        conn: &C,
        engine: &AccessScope,
        timer_id: Uuid,
        token: &str,
    ) -> Result<(), StoreError> {
        use timer::Column;

        timer::Entity::update_many()
            .col_expr(Column::StatusCode, Expr::value(TIMER_PENDING))
            .col_expr(Column::ClaimedBy, Expr::value(Option::<String>::None))
            .col_expr(
                Column::ClaimUntil,
                Expr::value(Option::<OffsetDateTime>::None),
            )
            .filter(
                Condition::all()
                    .add(Column::Id.eq(timer_id))
                    .add(Column::StatusCode.eq(TIMER_CLAIMED))
                    .add(Column::ClaimedBy.eq(token)),
            )
            .secure()
            .scope_with(engine)
            .exec(conn)
            .await?;
        Ok(())
    }

    /// Timers taken by an instance that did not finish in time.
    fn abandoned(slots: SlotRange, now: OffsetDateTime) -> Condition {
        use timer::Column;
        Self::in_slots(slots)
            .add(Column::StatusCode.eq(TIMER_CLAIMED))
            .add(Column::ClaimUntil.lt(now))
            .add(Self::known_kind())
    }

    /// Timers that may be taken now: due and waiting, or taken by an
    /// instance that did not finish in time.
    fn takeable(slots: SlotRange, now: OffsetDateTime) -> Condition {
        Condition::any()
            .add(Self::due(slots, now))
            .add(Self::abandoned(slots, now))
    }

    async fn drop_timer<C: DBRunner>(
        conn: &C,
        engine: &AccessScope,
        timer_id: Uuid,
    ) -> Result<(), StoreError> {
        timer::Entity::delete_many()
            .filter(Condition::all().add(timer::Column::Id.eq(timer_id)))
            .secure()
            .scope_with(engine)
            .exec(conn)
            .await?;
        Ok(())
    }

    /// Ends a task because a deadline passed. `deadline` names the task
    /// deadline for the `taskTimedOut` event; it is `None` when the timeout
    /// of a wait ended the task, which has its own event, `waitTimedOut`.
    async fn time_out<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        task_id: Uuid,
        from: &[TaskState],
        deadline: Option<&'static str>,
        now: OffsetDateTime,
    ) -> Result<Outcome, StoreError> {
        let ending = Ending {
            state: TaskState::Failed,
            code: TaskResultCode::TimedOut,
            output: None,
            error: None,
            warnings: Vec::new(),
            actor: Actor::Engine,
            timed_out: deadline,
            own_cancel: false,
            now,
        };
        let leaving = Leaving {
            task_id,
            fence: None,
            from,
        };
        // The rows only: a task the engine cannot read must end as well.
        self.tasks
            .end_rows(conn, engine, engine, leaving, &ending)
            .await?;
        Ok(Outcome::Ended)
    }

    /// A deferred task enters its queue: `scheduled` when its start time
    /// came, `waiting` when its wait is over. A task that waited goes on
    /// with the attempt it parked in.
    async fn promote<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        live: &task_state::Model,
        reason: &'static str,
        rules: &ScanRules,
        now: OffsetDateTime,
    ) -> Result<Outcome, StoreError> {
        let entry = Entry {
            reason,
            actor: Actor::Engine,
            queued_limit: rules.queued_limit,
            clear_pause: false,
            now,
        };
        let ready = self
            .tasks
            .enter_queue(conn, engine, engine, live, &entry)
            .await?;
        // A paused task waits for its resume instead.
        Ok(if ready {
            Outcome::Ready
        } else {
            Outcome::Deferred
        })
    }

    /// The queue timeout of a task passed. Time in a held queue is not the
    /// task's fault: it is added to the time the task may wait, and the
    /// timer is set again while some of that time is left.
    async fn queue_timeout<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        due: &DueTimer,
        live: &task_state::Model,
        now: OffsetDateTime,
    ) -> Result<Outcome, StoreError> {
        let Some(armed) = timer::Entity::find()
            .secure()
            .scope_with(engine)
            .filter(Condition::all().add(timer::Column::Id.eq(due.id)))
            .one(conn)
            .await?
        else {
            return Ok(Outcome::Nothing);
        };
        let row = timers::hold_of(conn, live.queue_id).await?;
        let held = timers::held_time(row.as_ref(), now);
        // From the row of the task, without its payload: a task that
        // cannot be read must still leave its queue when its time is over.
        let wait = self
            .tasks
            .settings_of(conn, engine, live.task_id, live.priority)
            .await?
            .and_then(|settings| settings.queue_timeout_secs)
            .unwrap_or(60);
        let Some(fires_at) = timers::queue_recheck(&armed, wait, held, now) else {
            let from = [TaskState::Queued];
            return self
                .time_out(
                    conn,
                    engine,
                    live.task_id,
                    &from,
                    Some("queue_timeout"),
                    now,
                )
                .await;
        };
        // The row stays, with the moment it was set and the held time it
        // noted then: the next look counts from the same start.
        timer::Entity::update_many()
            .col_expr(timer::Column::StatusCode, Expr::value(TIMER_PENDING))
            .col_expr(timer::Column::FiresAt, Expr::value(fires_at))
            .col_expr(
                timer::Column::ClaimedBy,
                Expr::value(Option::<String>::None),
            )
            .col_expr(
                timer::Column::ClaimUntil,
                Expr::value(Option::<OffsetDateTime>::None),
            )
            .filter(Condition::all().add(timer::Column::Id.eq(due.id)))
            .secure()
            .scope_with(engine)
            .exec(conn)
            .await?;
        Ok(Outcome::Nothing)
    }

    /// Something a waiting task waits for is due. Timer conditions whose
    /// time came are met; then the group decides whether the task goes on,
    /// times out, or keeps waiting for the next thing.
    async fn wake<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        live: &task_state::Model,
        rules: &ScanRules,
        now: OffsetDateTime,
    ) -> Result<Outcome, StoreError> {
        let task_id = live.task_id;
        let rows = waits::rows(conn, engine, task_id).await?;
        let open =
            |row: &&wait_condition::Model| waits::state_of(row) == WaitConditionState::Pending;
        let due: Vec<Uuid> = rows
            .iter()
            .filter(open)
            .filter(|row| row.timer_resume_at.is_some_and(|at| at <= now))
            .map(|row| row.id)
            .collect();
        let later: Vec<OffsetDateTime> = rows
            .iter()
            .filter(open)
            .filter(|row| !due.contains(&row.id))
            .filter_map(|row| row.timer_resume_at)
            .collect();
        let met_before = rows
            .iter()
            .filter(|row| waits::state_of(row) == WaitConditionState::Satisfied)
            .count();
        let still_open: Vec<Uuid> = rows
            .iter()
            .filter(open)
            .filter(|row| !due.contains(&row.id))
            .map(|row| row.id)
            .collect();
        let pending = still_open.len();
        let timeout = rows.first().and_then(waits::timeout_of);
        if !due.is_empty() {
            let met = due.clone();
            waits::close(
                conn,
                engine,
                task_id,
                Some(met),
                WaitConditionState::Satisfied,
                now,
            )
            .await?;
            for condition in &due {
                self.wait_event(
                    conn,
                    engine,
                    live,
                    TaskEventType::WaitConditionSatisfied,
                    json!({"wait_condition_id": condition, "kind": "timer"}),
                    now,
                )
                .await?;
            }
        }
        let facts = GroupFacts {
            mode: rows.first().map_or(WaitMode::All, waits::mode_of),
            satisfied: met_before + due.len(),
            pending,
            timeout,
        };
        match verdict(&facts, now) {
            Verdict::Met => {
                // What an `any` group no longer needs is closed with it.
                waits::close(
                    conn,
                    engine,
                    task_id,
                    None,
                    WaitConditionState::Cancelled,
                    now,
                )
                .await?;
                self.promote(conn, engine, live, "wait_satisfied", rules, now)
                    .await
            }
            Verdict::TimedOut(action) => {
                waits::close(
                    conn,
                    engine,
                    task_id,
                    None,
                    WaitConditionState::TimedOut,
                    now,
                )
                .await?;
                for condition in &still_open {
                    self.wait_event(
                        conn,
                        engine,
                        live,
                        TaskEventType::WaitTimedOut,
                        json!({
                            "wait_condition_id": condition,
                            "on_timeout": action.as_str(),
                            "open_conditions": pending,
                        }),
                        now,
                    )
                    .await?;
                }
                if action == WaitTimeoutAction::Resume {
                    return self
                        .promote(conn, engine, live, "wait_timeout", rules, now)
                        .await;
                }
                let from = [TaskState::Waiting];
                self.time_out(conn, engine, task_id, &from, None, now).await
            }
            Verdict::Pending => {
                if let Some(fires_at) = next_due(&later, timeout.map(|(at, _)| at)) {
                    let timer = NewTimer {
                        task_id,
                        tenant_id: live.owner_tenant_id,
                        kind: TimerKind::Wait,
                        fires_at,
                    };
                    timers::arm(conn, engine, &timer, now).await?;
                }
                Ok(Outcome::Deferred)
            }
        }
    }

    async fn wait_event<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        live: &task_state::Model,
        event_type: TaskEventType,
        data: serde_json::Value,
        now: OffsetDateTime,
    ) -> Result<(), StoreError> {
        self.tasks
            .event_log()
            .append(
                conn,
                engine,
                NewEvent {
                    task_id: Some(live.task_id),
                    tenant_id: live.owner_tenant_id,
                    event_type,
                    actor: Actor::Engine,
                    data,
                    at: now,
                },
            )
            .await?;
        Ok(())
    }

    /// Whether the cause still holds for the task as it is now.
    async fn still_due<C: DBRunner>(
        conn: &C,
        engine: &AccessScope,
        live: &task_state::Model,
        cause: LeaseEndCause,
        now: OffsetDateTime,
    ) -> Result<bool, StoreError> {
        let past = |deadline: Option<OffsetDateTime>| deadline.is_some_and(|at| at <= now);
        match cause {
            LeaseEndCause::AssignmentTimeout => {
                Ok(state_of(live) == TaskState::Claimed && past(live.assignment_deadline))
            }
            LeaseEndCause::ExecutionTimeout => {
                Ok(state_of(live) == TaskState::Running && past(live.execution_deadline))
            }
            LeaseEndCause::SessionExpired => {
                let Some(session_id) = live.session_id else {
                    return Ok(false);
                };
                let session = worker_session::Entity::find()
                    .secure()
                    .scope_with(engine)
                    .filter(Condition::all().add(worker_session::Column::SessionId.eq(session_id)))
                    .one(conn)
                    .await?;
                // A session that is gone keeps no lease alive either.
                Ok(session.is_none_or(|session| session.status_code != SESSION_ACTIVE))
            }
        }
    }
}

#[async_trait]
impl BackgroundStore for SqlBackgroundStore {
    async fn claim_due_timers<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        claim: TimerClaim<'_>,
        now: OffsetDateTime,
    ) -> Result<Vec<DueTimer>, StoreError> {
        use timer::Column;

        let TimerClaim {
            slots,
            limit,
            token,
            claim_secs,
        } = claim;

        // Two reads, each in the order of its own index, instead of one
        // read of "due or abandoned": that one cannot follow an index, and
        // sorts every due timer of the range on each round. Abandoned
        // timers are the oldest, so they go first.
        let mut due: Vec<Uuid> = ids_of(
            timer::Entity::find()
                .secure()
                .scope_with(engine)
                .filter(Self::abandoned(slots, now))
                .order_by(Column::ClaimUntil, Order::Asc)
                .limit(limit),
            conn,
            Column::Id,
        )
        .await?;
        let room = limit.saturating_sub(due.len() as u64);
        if room > 0 {
            due.extend(
                ids_of(
                    timer::Entity::find()
                        .secure()
                        .scope_with(engine)
                        .filter(Self::due(slots, now))
                        .order_by(Column::FiresAt, Order::Asc)
                        .limit(room),
                    conn,
                    Column::Id,
                )
                .await?,
            );
        }
        if due.is_empty() {
            return Ok(Vec::new());
        }
        // The guard is checked again by the statement that takes the
        // timers: of two instances, one takes each timer.
        timer::Entity::update_many()
            .col_expr(Column::StatusCode, Expr::value(TIMER_CLAIMED))
            .col_expr(Column::ClaimedBy, Expr::value(Some(token.to_owned())))
            .col_expr(
                Column::ClaimUntil,
                Expr::value(Some(now + Duration::seconds(i64::from(claim_secs)))),
            )
            .filter(
                Condition::all()
                    .add(Column::Id.is_in(due.clone()))
                    .add(Self::takeable(slots, now)),
            )
            .secure()
            .scope_with(engine)
            .exec(conn)
            .await?;
        let ours = timer::Entity::find()
            .secure()
            .scope_with(engine)
            .filter(
                Condition::all()
                    .add(Column::Id.is_in(due))
                    .add(Column::ClaimedBy.eq(token)),
            )
            .order_by(Column::FiresAt, Order::Asc)
            .all(conn)
            .await?;
        Ok(ours
            .into_iter()
            .map(|row| DueTimer {
                id: row.id,
                task_id: row.task_id,
                kind_code: row.timer_type_code,
                expected_state_code: row.expected_state_code,
            })
            .collect())
    }

    async fn retry_timer<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        timer_id: Uuid,
        token: &str,
        at: OffsetDateTime,
    ) -> Result<(), StoreError> {
        use timer::Column;

        // The timer stays taken, but only until `at`: from then on it is
        // one of the timers an instance did not finish in time, which
        // every claim of due timers takes first.
        timer::Entity::update_many()
            .col_expr(Column::ClaimUntil, Expr::value(Some(at)))
            .filter(
                Condition::all()
                    .add(Column::Id.eq(timer_id))
                    .add(Column::StatusCode.eq(TIMER_CLAIMED))
                    .add(Column::ClaimedBy.eq(token)),
            )
            .secure()
            .scope_with(engine)
            .exec(conn)
            .await?;
        Ok(())
    }

    async fn database_now<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        db_engine: &str,
    ) -> Result<Option<OffsetDateTime>, StoreError> {
        background_state::database_now(conn, engine, db_engine).await
    }

    async fn fire_timer<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        due: &DueTimer,
        token: &str,
        rules: &ScanRules,
        now: OffsetDateTime,
    ) -> Result<Outcome, StoreError> {
        // The transition that owns a timer deletes it; another instance may
        // have taken it over. Either way it is no longer ours.
        let ours = timer::Entity::find()
            .secure()
            .scope_with(engine)
            .filter(
                Condition::all()
                    .add(timer::Column::Id.eq(due.id))
                    .add(timer::Column::ClaimedBy.eq(token)),
            )
            .one(conn)
            .await?;
        if ours.is_none() {
            return Ok(Outcome::Nothing);
        }
        let Some(live) = Self::live(conn, engine, due.task_id).await? else {
            Self::drop_timer(conn, engine, due.id).await?;
            return Ok(Outcome::Nothing);
        };
        // Before the look at the state: this version does not know what
        // the state means for a kind it does not know.
        let Some(kind) = TimerKind::from_code(due.kind_code) else {
            // A newer version armed it. The read of due timers leaves such
            // a timer alone; should one be taken all the same, it is given
            // back and never deleted while its task lives.
            tracing::warn!(
                timer_id = %due.id,
                kind = due.kind_code,
                "a timer of a kind this version does not know was left for another instance"
            );
            Self::give_back_timer(conn, engine, due.id, token).await?;
            return Ok(Outcome::Nothing);
        };
        let stale = due
            .expected_state_code
            .is_some_and(|expected| expected != live.state_code);
        if stale {
            // The task left the state the timer was armed for.
            Self::drop_timer(conn, engine, due.id).await?;
            return Ok(Outcome::Nothing);
        }
        let outcome = match kind {
            TimerKind::Scheduled => {
                self.promote(conn, engine, &live, "scheduled", rules, now)
                    .await?
            }
            TimerKind::Wait => self.wake(conn, engine, &live, rules, now).await?,
            TimerKind::CancelGrace => {
                // The worker had its time. A cancel that was taken back in
                // the meantime does not exist: the flag is never cleared.
                if !live.cancel_requested {
                    Self::drop_timer(conn, engine, due.id).await?;
                    return Ok(Outcome::Nothing);
                }
                let by = CancelledBy::anywhere(true, Actor::Engine, now);
                self.tasks
                    .end_cancelled_rows(conn, engine, engine, live.task_id, &by)
                    .await?;
                Outcome::Ended
            }
            TimerKind::Queue => {
                let outcome = self.queue_timeout(conn, engine, due, &live, now).await?;
                if outcome == Outcome::Nothing {
                    // Set again for a held queue: the timer stays.
                    return Ok(outcome);
                }
                outcome
            }
            TimerKind::Lifetime => {
                self.time_out(
                    conn,
                    engine,
                    live.task_id,
                    &LIVE_STATES,
                    Some("lifetime_timeout"),
                    now,
                )
                .await?
            }
            TimerKind::Sla => {
                let sla_deadline = self
                    .tasks
                    .find(conn, engine, live.task_id)
                    .await?
                    .and_then(|record| record.sla_deadline);
                self.tasks
                    .event_log()
                    .append(
                        conn,
                        engine,
                        NewEvent {
                            task_id: Some(live.task_id),
                            tenant_id: live.owner_tenant_id,
                            event_type: TaskEventType::SlaBreached,
                            actor: Actor::Engine,
                            data: json!({
                                "state": state_of(&live).as_str(),
                                "sla_deadline": sla_deadline.map(timestamp),
                                "breached_at": timestamp(now),
                            }),
                            at: now,
                        },
                    )
                    .await?;
                Outcome::Noted
            }
        };
        // A task that ended lost all its timers already.
        Self::drop_timer(conn, engine, due.id).await?;
        Ok(outcome)
    }

    async fn expire_sessions<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        slots: SlotRange,
        limit: u64,
        now: OffsetDateTime,
    ) -> Result<u64, StoreError> {
        use worker_session::Column;

        let silent = |ids: Option<Vec<Uuid>>| {
            let mut silent = Condition::all()
                .add(Column::StatusCode.eq(SESSION_ACTIVE))
                .add(Column::LeaseUntil.lt(now))
                .add(Column::BgSlot.gte(slots.0))
                .add(Column::BgSlot.lte(slots.1));
            if let Some(ids) = ids {
                silent = silent.add(Column::SessionId.is_in(ids));
            }
            silent
        };
        let ids: Vec<Uuid> = ids_of(
            worker_session::Entity::find()
                .secure()
                .scope_with(engine)
                .filter(silent(None))
                .limit(limit),
            conn,
            Column::SessionId,
        )
        .await?;
        if ids.is_empty() {
            return Ok(0);
        }
        // The same guard again: a heartbeat that committed first wins.
        let expired = worker_session::Entity::update_many()
            .col_expr(Column::StatusCode, Expr::value(SESSION_EXPIRED))
            .filter(silent(Some(ids)))
            .secure()
            .scope_with(engine)
            .exec(conn)
            .await?;
        Ok(expired.rows_affected)
    }

    async fn expired_sessions<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        slots: SlotRange,
        limit: u64,
    ) -> Result<Vec<Uuid>, StoreError> {
        use worker_session::Column;
        Ok(ids_of(
            worker_session::Entity::find()
                .secure()
                .scope_with(engine)
                .filter(
                    Condition::all()
                        .add(Column::StatusCode.eq(SESSION_EXPIRED))
                        .add(Column::BgSlot.gte(slots.0))
                        .add(Column::BgSlot.lte(slots.1)),
                )
                .limit(limit),
            conn,
            Column::SessionId,
        )
        .await?)
    }

    async fn session_tasks<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        session_id: Uuid,
        limit: u64,
    ) -> Result<Vec<Uuid>, StoreError> {
        Ok(ids_of(
            task_state::Entity::find()
                .secure()
                .scope_with(engine)
                .filter(Condition::all().add(task_state::Column::SessionId.eq(session_id)))
                .limit(limit),
            conn,
            task_state::Column::TaskId,
        )
        .await?)
    }

    async fn drop_empty_sessions<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        slots: SlotRange,
    ) -> Result<u64, StoreError> {
        use worker_session::Column;
        // No claim gives a task to a session that is expired, so one
        // that holds no task now never will.
        let mut holds_a_task = Query::select();
        holds_a_task
            .expr(Expr::val(1))
            .from(task_state::Entity)
            .and_where(
                Expr::col((task_state::Entity, task_state::Column::SessionId))
                    .equals((worker_session::Entity, Column::SessionId)),
            );
        let gone = worker_session::Entity::delete_many()
            .filter(
                Condition::all()
                    .add(Column::StatusCode.eq(SESSION_EXPIRED))
                    .add(Column::BgSlot.gte(slots.0))
                    .add(Column::BgSlot.lte(slots.1))
                    .add(Expr::exists(holds_a_task).not()),
            )
            .secure()
            .scope_with(engine)
            .exec(conn)
            .await?;
        Ok(gone.rows_affected)
    }

    async fn drop_session<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        session_id: Uuid,
    ) -> Result<(), StoreError> {
        use worker_session::Column;
        worker_session::Entity::delete_many()
            .filter(
                Condition::all()
                    .add(Column::SessionId.eq(session_id))
                    .add(Column::StatusCode.eq(SESSION_EXPIRED)),
            )
            .secure()
            .scope_with(engine)
            .exec(conn)
            .await?;
        Ok(())
    }

    async fn overdue_tasks<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        slots: SlotRange,
        limit: u64,
        now: OffsetDateTime,
    ) -> Result<Vec<(Uuid, LeaseEndCause)>, StoreError> {
        use task_state::Column;
        let in_range = || {
            Condition::all()
                .add(Column::BgSlot.gte(slots.0))
                .add(Column::BgSlot.lte(slots.1))
        };
        let mut overdue = Vec::new();
        for (state, deadline, cause) in [
            (
                TaskState::Running,
                Column::ExecutionDeadline,
                LeaseEndCause::ExecutionTimeout,
            ),
            (
                TaskState::Claimed,
                Column::AssignmentDeadline,
                LeaseEndCause::AssignmentTimeout,
            ),
        ] {
            let late = ids_of(
                task_state::Entity::find()
                    .secure()
                    .scope_with(engine)
                    .filter(
                        in_range()
                            .add(Column::StateCode.eq(code(state)))
                            .add(deadline.lte(now)),
                    )
                    .order_by(deadline, Order::Asc)
                    .limit(limit),
                conn,
                Column::TaskId,
            )
            .await?;
            overdue.extend(late.into_iter().map(|task_id| (task_id, cause)));
        }
        Ok(overdue)
    }

    async fn expired_tasks<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        now: OffsetDateTime,
        limit: u64,
    ) -> Result<Vec<Uuid>, StoreError> {
        Self::expired_tasks_of(conn, engine, now, limit).await
    }

    async fn purge_tasks<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        task_ids: &[Uuid],
        now: OffsetDateTime,
    ) -> Result<u64, StoreError> {
        Self::purge_tasks_of(conn, engine, task_ids, now).await
    }

    async fn stale_tasks<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        created_before: OffsetDateTime,
        limit: u64,
    ) -> Result<Vec<Uuid>, StoreError> {
        Self::stale_tasks_of(conn, engine, created_before, limit).await
    }

    async fn end_stale<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        task_id: Uuid,
        now: OffsetDateTime,
    ) -> Result<bool, StoreError> {
        self.end_stale_of(conn, engine, task_id, now).await
    }

    async fn last_cleanup<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
    ) -> Result<Option<OffsetDateTime>, StoreError> {
        background_state::read(conn, engine, background_state::CLEANUP).await
    }

    async fn finish_cleanup<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        now: OffsetDateTime,
    ) -> Result<(), StoreError> {
        background_state::write(conn, engine, background_state::CLEANUP, now).await
    }

    async fn purge_keys<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        now: OffsetDateTime,
        limit: u64,
    ) -> Result<u64, StoreError> {
        Self::purge_keys_of(conn, engine, now, limit).await
    }

    async fn next_counters<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        kind: CounterKind,
        limit: u64,
    ) -> Result<Vec<CounterRef>, StoreError> {
        let name = format!("{}{}", background_state::RECONCILE_PREFIX, kind.name());
        let cursor = background_state::read_value(conn, engine, &name)
            .await?
            .and_then(|text| super::retention::cursor_of(kind, &text));
        Self::counters_after(conn, engine, kind, cursor, limit).await
    }

    async fn counters_checked<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        kind: CounterKind,
        last: Option<CounterRef>,
        now: OffsetDateTime,
    ) -> Result<(), StoreError> {
        let name = format!("{}{}", background_state::RECONCILE_PREFIX, kind.name());
        let value = last.as_ref().map(super::retention::cursor_text);
        background_state::write_value(conn, engine, &name, now, value).await
    }

    async fn reconcile<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        counter: &CounterRef,
        now: OffsetDateTime,
    ) -> Result<bool, StoreError> {
        Self::reconcile_of(conn, engine, counter, now).await
    }

    async fn end_lease<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        task_id: Uuid,
        cause: LeaseEndCause,
        rules: &ScanRules,
        now: OffsetDateTime,
    ) -> Result<Outcome, StoreError> {
        let Some(live) = Self::live(conn, engine, task_id).await? else {
            return Ok(Outcome::Nothing);
        };
        if !state_of(&live).is_leased() || !Self::still_due(conn, engine, &live, cause, now).await?
        {
            return Ok(Outcome::Nothing);
        }
        let record = self.tasks.find(conn, engine, task_id).await?;
        let settings = record.as_ref().and_then(|record| record.settings.as_ref());
        let retry = settings.map(|settings| &settings.retry);
        let facts = LeaseFacts {
            state: state_of(&live),
            execution_deadline: live.execution_deadline,
            liveness_requeues: u32::try_from(live.liveness_requeues).unwrap_or(0),
            retry,
            worker_lost_ends: settings.is_some_and(|settings| settings.worker_lost_ends),
            chance: u64::from_be_bytes(Uuid::new_v4().as_bytes()[..8].try_into().unwrap_or([0; 8])),
        };
        match lease_end(&facts, cause, now) {
            LeaseEnd::TimedOut { cause } => {
                let from = [TaskState::Claimed, TaskState::Running];
                self.time_out(conn, engine, task_id, &from, Some(cause.as_str()), now)
                    .await
            }
            LeaseEnd::Requeue { delay_secs } => {
                let requeue = Requeue {
                    delay_secs: Some(delay_secs),
                    cause: cause.as_str(),
                    reason: None,
                    actor: Actor::Engine,
                    liveness_failure: true,
                    park: None,
                    retry_error: None,
                    queued_limit: rules.queued_limit,
                    deferred_limit: rules.deferred_limit,
                    now,
                };
                let back = self
                    .tasks
                    .requeue(conn, engine, engine, task_id, None, &requeue)
                    .await?;
                // A task that was asked to cancel is not put back: it ends.
                // One that is put back for later still gave its slot back,
                // and a claim that waits for the slot is told.
                Ok(if back.record.state.is_terminal() {
                    Outcome::Ended
                } else if delay_secs == 0 || back.slot_freed {
                    Outcome::Ready
                } else {
                    Outcome::Deferred
                })
            }
        }
    }
}
