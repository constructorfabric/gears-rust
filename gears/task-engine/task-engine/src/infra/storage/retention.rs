//! Removal of what the engine no longer has to keep, and correction of its
//! counters (DESIGN §3.7 Retention).
//!
//! Every statement here is bounded: it reads or removes one batch, found by
//! an index. The caller repeats it until nothing is left.

use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, Condition, EntityTrait, Order, QueryFilter};
use task_engine_sdk::TaskState;
use time::OffsetDateTime;
use toolkit_db::secure::{DBRunner, SecureDeleteExt, SecureEntityExt, SecureUpdateExt};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::background_store::SqlBackgroundStore;
use super::controls::CancelledBy;
use super::entity::{
    concurrency_slot, dedup, event, task, task_entry, task_notes, task_result, task_state,
    tenant_concurrency_slot, tenant_queue_backlog, timer, wait_condition,
};
use super::ids_of;
use crate::domain::dispatch::{SLOT_QUEUE_GLOBAL, SLOT_QUEUE_TENANT};
use crate::domain::error::DepthDimension;
use crate::domain::events::Actor;
use crate::domain::repos::{CounterKind, CounterRef, StoreError};

/// The stored codes of the states in which a task holds a concurrency slot.
fn leased_states() -> [i16; 2] {
    [
        state_code(TaskState::Claimed),
        state_code(TaskState::Running),
    ]
}

/// The rows that come after a key of several columns, in the order of
/// that key. `steps` holds, for each column of the key in order, the
/// comparison "greater than the value of the key" and "equal to it".
fn after(mut steps: Vec<(Expr, Expr)>) -> Condition {
    let mut rest: Option<Condition> = None;
    while let Some((greater, equal)) = steps.pop() {
        rest = Some(match rest {
            None => Condition::all().add(greater),
            Some(inner) => Condition::any()
                .add(greater)
                .add(Condition::all().add(equal).add(inner)),
        });
    }
    rest.unwrap_or_else(Condition::all)
}

/// The place of a counter in the walk over its kind, as it is stored.
pub(super) fn cursor_text(counter: &CounterRef) -> String {
    match *counter {
        CounterRef::Backlog {
            tenant,
            dimension,
            queue,
            shard,
        } => format!("{tenant}/{dimension}/{queue}/{shard}"),
        CounterRef::QueueSlots { queue, shard } => format!("{queue}/{shard}"),
        CounterRef::TenantQueueSlots {
            tenant,
            queue,
            shard,
        } => format!("{tenant}/{queue}/{shard}"),
    }
}

/// The counter a stored place names. `None` for a text that names none:
/// the walk then starts at the first counter.
pub(super) fn cursor_of(kind: CounterKind, text: &str) -> Option<CounterRef> {
    let parts: Vec<&str> = text.split('/').collect();
    let id = |part: &str| Uuid::parse_str(part).ok();
    let number = |part: &str| part.parse::<i16>().ok();
    match (kind, parts.as_slice()) {
        (CounterKind::Backlog, [tenant, dimension, queue, shard]) => Some(CounterRef::Backlog {
            tenant: id(tenant)?,
            dimension: number(dimension)?,
            queue: id(queue)?,
            shard: number(shard)?,
        }),
        (CounterKind::QueueSlots, [queue, shard]) => Some(CounterRef::QueueSlots {
            queue: id(queue)?,
            shard: number(shard)?,
        }),
        (CounterKind::TenantQueueSlots, [tenant, queue, shard]) => {
            Some(CounterRef::TenantQueueSlots {
                tenant: id(tenant)?,
                queue: id(queue)?,
                shard: number(shard)?,
            })
        }
        _ => None,
    }
}

/// The smallest identifier a task created at `at` can have. Identifiers are
/// UUID v7: their first 48 bits are the creation time in milliseconds.
fn first_id_at(at: OffsetDateTime) -> Uuid {
    let millis = u128::try_from(at.unix_timestamp_nanos().div_euclid(1_000_000)).unwrap_or(0);
    Uuid::from_u128((millis & 0xFFFF_FFFF_FFFF) << 80)
}

fn state_code(state: TaskState) -> i16 {
    state.code().map_or(0, i16::from)
}

impl SqlBackgroundStore {
    pub(super) async fn expired_tasks_of<C: DBRunner>(
        conn: &C,
        engine: &AccessScope,
        now: OffsetDateTime,
        limit: u64,
    ) -> Result<Vec<Uuid>, StoreError> {
        use task_result::Column;
        // Identifiers only: a result row carries the output of its task.
        Ok(ids_of(
            task_result::Entity::find()
                .secure()
                .scope_with(engine)
                .filter(Condition::all().add(Column::PurgeAfter.lte(now)))
                .order_by(Column::PurgeAfter, Order::Asc)
                .limit(limit),
            conn,
            Column::TaskId,
        )
        .await?)
    }

    pub(super) async fn purge_tasks_of<C: DBRunner>(
        conn: &C,
        engine: &AccessScope,
        task_ids: &[Uuid],
        now: OffsetDateTime,
    ) -> Result<u64, StoreError> {
        // The result row goes first, and only while the task is still
        // ended and expired: a manual retry may have taken it meanwhile.
        let mut gone: Vec<Uuid> = Vec::with_capacity(task_ids.len());
        for task_id in task_ids {
            let removed = task_result::Entity::delete_many()
                .filter(
                    Condition::all()
                        .add(task_result::Column::TaskId.eq(*task_id))
                        .add(task_result::Column::PurgeAfter.lte(now)),
                )
                .secure()
                .scope_with(engine)
                .exec(conn)
                .await?;
            if removed.rows_affected > 0 {
                gone.push(*task_id);
            }
        }
        if gone.is_empty() {
            return Ok(0);
        }
        macro_rules! remove {
            ($entity:ident, $column:expr) => {
                $entity::Entity::delete_many()
                    .filter(Condition::all().add($column.is_in(gone.clone())))
                    .secure()
                    .scope_with(engine)
                    .exec(conn)
                    .await?
            };
        }
        remove!(task_entry, task_entry::Column::TaskId);
        remove!(event, event::Column::TaskId);
        remove!(task_notes, task_notes::Column::TaskId);
        remove!(wait_condition, wait_condition::Column::TaskId);
        remove!(timer, timer::Column::TaskId);
        remove!(dedup, dedup::Column::TaskId);
        remove!(task, task::Column::Id);
        Ok(gone.len() as u64)
    }

    pub(super) async fn stale_tasks_of<C: DBRunner>(
        conn: &C,
        engine: &AccessScope,
        created_before: OffsetDateTime,
        limit: u64,
    ) -> Result<Vec<Uuid>, StoreError> {
        use task_state::Column;
        Ok(ids_of(
            task_state::Entity::find()
                .secure()
                .scope_with(engine)
                .filter(Condition::all().add(Column::TaskId.lt(first_id_at(created_before))))
                .order_by(Column::TaskId, Order::Asc)
                .limit(limit),
            conn,
            Column::TaskId,
        )
        .await?)
    }

    pub(super) async fn end_stale_of<C: DBRunner>(
        &self,
        conn: &C,
        engine: &AccessScope,
        task_id: Uuid,
        now: OffsetDateTime,
    ) -> Result<bool, StoreError> {
        let by = CancelledBy::anywhere(true, Actor::Engine, now);
        // A lost race stays an error. The end of a task gives back its
        // slots and its place in the depth counter before the guarded
        // write of the task, and counts on a rollback when that write
        // loses. An `Ok` here would let the caller commit those counters
        // for a task that is still there.
        // The rows only: a stale task that cannot be read must end too, or
        // it would be the oldest stale task in every cleanup.
        self.tasks
            .end_cancelled_rows(conn, engine, engine, task_id, &by)
            .await
            .map(|_| true)
    }

    pub(super) async fn purge_keys_of<C: DBRunner>(
        conn: &C,
        engine: &AccessScope,
        now: OffsetDateTime,
        limit: u64,
    ) -> Result<u64, StoreError> {
        use dedup::Column;
        // One batch: the keys that expired first, up to the last of them.
        let batch = dedup::Entity::find()
            .secure()
            .scope_with(engine)
            .filter(Condition::all().add(Column::ExpiresAt.lte(now)))
            .order_by(Column::ExpiresAt, Order::Asc)
            .limit(limit)
            .all(conn)
            .await?;
        let Some(last) = batch.last().and_then(|row| row.expires_at) else {
            return Ok(0);
        };
        let removed = dedup::Entity::delete_many()
            .filter(Condition::all().add(Column::ExpiresAt.lte(last)))
            .secure()
            .scope_with(engine)
            .exec(conn)
            .await?;
        Ok(removed.rows_affected)
    }

    /// The next `limit` counters of a kind in the order of their keys,
    /// after `cursor`. The key is the primary key of the table, so the
    /// rows come from its index in order and nothing is sorted. The
    /// condition is written with `OR`: `MySQL` reads from the place of
    /// the cursor on, `PostgreSQL` reads the index from its start and
    /// passes over the entries before the cursor.
    pub(super) async fn counters_after<C: DBRunner>(
        conn: &C,
        engine: &AccessScope,
        kind: CounterKind,
        cursor: Option<CounterRef>,
        limit: u64,
    ) -> Result<Vec<CounterRef>, StoreError> {
        match kind {
            CounterKind::Backlog => {
                use tenant_queue_backlog::Column;
                let mut filter = Condition::all();
                if let Some(CounterRef::Backlog {
                    tenant,
                    dimension,
                    queue,
                    shard,
                }) = cursor
                {
                    filter = filter.add(after(vec![
                        (
                            Column::OwnerTenantId.gt(tenant),
                            Column::OwnerTenantId.eq(tenant),
                        ),
                        (
                            Column::DimensionCode.gt(dimension),
                            Column::DimensionCode.eq(dimension),
                        ),
                        (Column::QueueId.gt(queue), Column::QueueId.eq(queue)),
                        (Column::Shard.gt(shard), Column::Shard.eq(shard)),
                    ]));
                }
                let rows = tenant_queue_backlog::Entity::find()
                    .secure()
                    .scope_with(engine)
                    .filter(filter)
                    .order_by(Column::OwnerTenantId, Order::Asc)
                    .order_by(Column::DimensionCode, Order::Asc)
                    .order_by(Column::QueueId, Order::Asc)
                    .order_by(Column::Shard, Order::Asc)
                    .limit(limit)
                    .all(conn)
                    .await?;
                Ok(rows
                    .into_iter()
                    .map(|row| CounterRef::Backlog {
                        tenant: row.owner_tenant_id,
                        dimension: row.dimension_code,
                        queue: row.queue_id,
                        shard: row.shard,
                    })
                    .collect())
            }
            CounterKind::QueueSlots => {
                use concurrency_slot::Column;
                let mut filter = Condition::all().add(Column::DimensionCode.eq(SLOT_QUEUE_GLOBAL));
                if let Some(CounterRef::QueueSlots { queue, shard }) = cursor {
                    filter = filter.add(after(vec![
                        (Column::ScopeId.gt(queue), Column::ScopeId.eq(queue)),
                        (Column::Shard.gt(shard), Column::Shard.eq(shard)),
                    ]));
                }
                let rows = concurrency_slot::Entity::find()
                    .secure()
                    .scope_with(engine)
                    .filter(filter)
                    // The whole primary key: the order of its index.
                    .order_by(Column::DimensionCode, Order::Asc)
                    .order_by(Column::ScopeId, Order::Asc)
                    .order_by(Column::Shard, Order::Asc)
                    .limit(limit)
                    .all(conn)
                    .await?;
                Ok(rows
                    .into_iter()
                    .map(|row| CounterRef::QueueSlots {
                        queue: row.scope_id,
                        shard: row.shard,
                    })
                    .collect())
            }
            CounterKind::TenantQueueSlots => {
                use tenant_concurrency_slot::Column;
                let mut filter = Condition::all().add(Column::DimensionCode.eq(SLOT_QUEUE_TENANT));
                if let Some(CounterRef::TenantQueueSlots {
                    tenant,
                    queue,
                    shard,
                }) = cursor
                {
                    filter = filter.add(after(vec![
                        (
                            Column::OwnerTenantId.gt(tenant),
                            Column::OwnerTenantId.eq(tenant),
                        ),
                        (Column::ScopeId.gt(queue), Column::ScopeId.eq(queue)),
                        (Column::Shard.gt(shard), Column::Shard.eq(shard)),
                    ]));
                }
                let rows = tenant_concurrency_slot::Entity::find()
                    .secure()
                    .scope_with(engine)
                    .filter(filter)
                    .order_by(Column::OwnerTenantId, Order::Asc)
                    .order_by(Column::DimensionCode, Order::Asc)
                    .order_by(Column::ScopeId, Order::Asc)
                    .order_by(Column::Shard, Order::Asc)
                    .limit(limit)
                    .all(conn)
                    .await?;
                Ok(rows
                    .into_iter()
                    .map(|row| CounterRef::TenantQueueSlots {
                        tenant: row.owner_tenant_id,
                        queue: row.scope_id,
                        shard: row.shard,
                    })
                    .collect())
            }
        }
    }

    /// The rows a counter counts.
    fn counted(counter: &CounterRef) -> Condition {
        use task_state::Column;
        match *counter {
            CounterRef::Backlog {
                tenant,
                dimension,
                queue,
                shard,
            } => {
                let queued = state_code(TaskState::Queued);
                let set = Condition::all()
                    .add(Column::OwnerTenantId.eq(tenant))
                    .add(Column::BacklogShard.eq(shard));
                if Some(dimension) == DepthDimension::QueueTenant.code() {
                    set.add(Column::QueueId.eq(queue))
                        .add(Column::StateCode.eq(queued))
                } else {
                    set.add(Column::StateCode.ne(queued))
                }
            }
            // A slot is held by a leased task only. The states are named so
            // that the count reads the leased tasks of the queue through
            // its index, not every task that waits in it.
            CounterRef::QueueSlots { queue, shard } => Condition::all()
                .add(Column::QueueId.eq(queue))
                .add(Column::StateCode.is_in(leased_states()))
                .add(Column::QueueSlotShard.eq(shard)),
            CounterRef::TenantQueueSlots {
                tenant,
                queue,
                shard,
            } => Condition::all()
                .add(Column::OwnerTenantId.eq(tenant))
                .add(Column::QueueId.eq(queue))
                .add(Column::StateCode.is_in(leased_states()))
                .add(Column::TenantQueueSlotShard.eq(shard)),
        }
    }

    pub(super) async fn reconcile_of<C: DBRunner>(
        conn: &C,
        engine: &AccessScope,
        counter: &CounterRef,
        now: OffsetDateTime,
    ) -> Result<bool, StoreError> {
        // 0. Count without a lock, and compare with the counter. The count
        //    reads every row the counter counts; under the lock of the
        //    counter row it would stop every create, claim and finish of
        //    that shard for as long as it runs. A counter that agrees is
        //    only marked as checked.
        // 1. Otherwise take the counter row. Every writer of a counted task
        //    writes this row in the same transaction, so from here to the
        //    commit the count below and the counter cannot drift apart.
        // 2. Count again. 3. Write the count if the counter says otherwise.
        //    A difference at step 0 that was only a transaction in flight
        //    ends here, with nothing written.
        macro_rules! corrected {
            ($entity:ident, $key:expr) => {{
                use $entity::Column;
                let key: Condition = $key;
                let unlocked = task_state::Entity::find()
                    .secure()
                    .scope_with(engine)
                    .filter(Self::counted(counter))
                    .count(conn)
                    .await?;
                let unlocked = i32::try_from(unlocked).unwrap_or(i32::MAX);
                let agrees = $entity::Entity::update_many()
                    .col_expr(Column::UpdatedAt, Expr::value(now))
                    .filter(key.clone().add(Column::Used.eq(unlocked)))
                    .secure()
                    .scope_with(engine)
                    .exec(conn)
                    .await?;
                if agrees.rows_affected > 0 {
                    return Ok(false);
                }
                let held = $entity::Entity::update_many()
                    .col_expr(Column::UpdatedAt, Expr::value(now))
                    .filter(key.clone())
                    .secure()
                    .scope_with(engine)
                    .exec(conn)
                    .await?;
                if held.rows_affected == 0 {
                    return Ok(false);
                }
                let real = task_state::Entity::find()
                    .secure()
                    .scope_with(engine)
                    .filter(Self::counted(counter))
                    .count(conn)
                    .await?;
                let real = i32::try_from(real).unwrap_or(i32::MAX);
                let fixed = $entity::Entity::update_many()
                    .col_expr(Column::Used, Expr::value(real))
                    .filter(key.add(Column::Used.ne(real)))
                    .secure()
                    .scope_with(engine)
                    .exec(conn)
                    .await?;
                fixed.rows_affected > 0
            }};
        }
        Ok(match *counter {
            CounterRef::Backlog {
                tenant,
                dimension,
                queue,
                shard,
            } => corrected!(
                tenant_queue_backlog,
                Condition::all()
                    .add(tenant_queue_backlog::Column::OwnerTenantId.eq(tenant))
                    .add(tenant_queue_backlog::Column::DimensionCode.eq(dimension))
                    .add(tenant_queue_backlog::Column::QueueId.eq(queue))
                    .add(tenant_queue_backlog::Column::Shard.eq(shard))
            ),
            CounterRef::QueueSlots { queue, shard } => corrected!(
                concurrency_slot,
                Condition::all()
                    .add(concurrency_slot::Column::DimensionCode.eq(SLOT_QUEUE_GLOBAL))
                    .add(concurrency_slot::Column::ScopeId.eq(queue))
                    .add(concurrency_slot::Column::Shard.eq(shard))
            ),
            CounterRef::TenantQueueSlots {
                tenant,
                queue,
                shard,
            } => corrected!(
                tenant_concurrency_slot,
                Condition::all()
                    .add(tenant_concurrency_slot::Column::OwnerTenantId.eq(tenant))
                    .add(tenant_concurrency_slot::Column::DimensionCode.eq(SLOT_QUEUE_TENANT))
                    .add(tenant_concurrency_slot::Column::ScopeId.eq(queue))
                    .add(tenant_concurrency_slot::Column::Shard.eq(shard))
            ),
        })
    }
}
