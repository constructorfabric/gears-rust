//! The counters of the engine: concurrency slots and queue depth.
//!
//! Every counter is a small set of rows (shards). A place is taken by an
//! update guarded on the shard's share of the limit, so the statement that
//! takes the place also checks the limit. All transactions touch counter
//! rows before task rows, concurrency slots before depth, each kind sorted.

use sea_orm::sea_query::{Expr, ExprTrait, OnConflict};
use sea_orm::{ActiveValue::Set, ColumnTrait, Condition, DbErr, EntityTrait, QueryFilter};
use time::OffsetDateTime;
use toolkit_db::secure::{DBRunner, ScopeError, SecureEntityExt, SecureInsertExt, SecureUpdateExt};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::entity::{concurrency_slot, tenant_concurrency_slot, tenant_queue_backlog};
use crate::domain::authz::untenanted_scope;
use crate::domain::dispatch::{SLOT_QUEUE_GLOBAL, SLOT_QUEUE_TENANT, SlotKey};
use crate::domain::error::DepthDimension;
use crate::domain::repos::StoreError;
use crate::domain::tasks::model::shard_shares;

/// One slot of a concurrency counter: the counter and its shard.
pub type Slot = (SlotKey, i16);

/// One shard of a depth counter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct BacklogKey {
    /// The tenant.
    pub tenant: Uuid,
    /// Stored code of the counted set.
    pub dimension: i16,
    /// The queue; nil for the deferred tasks of the tenant.
    pub queue: Uuid,
    /// The shard.
    pub shard: i16,
}

impl BacklogKey {
    /// The shard that counts a task in the given set; `None` for a set that
    /// has no exact counter.
    #[must_use]
    pub fn of(dimension: DepthDimension, tenant: Uuid, queue: Uuid, shard: i16) -> Option<Self> {
        Some(Self {
            tenant,
            dimension: dimension.code()?,
            // Deferred tasks are counted per tenant, across queues.
            queue: match dimension {
                DepthDimension::TenantDeferred => Uuid::nil(),
                _ => queue,
            },
            shard,
        })
    }
}

fn ignored(result: Result<impl Sized, ScopeError>) -> Result<(), StoreError> {
    match result {
        Ok(_) | Err(ScopeError::Db(DbErr::RecordNotInserted)) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// The places used in each shard of a concurrency counter.
///
/// `tenants` is the scope for the counter of a tenant; the counter of a
/// whole queue has no tenant and is read under [`untenanted_scope`]. The
/// same holds for every function of this file that takes `tenants`.
pub async fn used<C: DBRunner>(
    conn: &C,
    tenants: &AccessScope,
    key: SlotKey,
) -> Result<Vec<(i16, i32)>, StoreError> {
    if let Some(tenant) = key.tenant {
        use tenant_concurrency_slot::Column;
        let rows = tenant_concurrency_slot::Entity::find()
            .secure()
            .scope_with(tenants)
            .filter(
                Condition::all()
                    .add(Column::OwnerTenantId.eq(tenant))
                    .add(Column::DimensionCode.eq(SLOT_QUEUE_TENANT))
                    .add(Column::ScopeId.eq(key.queue)),
            )
            .all(conn)
            .await?;
        Ok(rows.into_iter().map(|row| (row.shard, row.used)).collect())
    } else {
        use concurrency_slot::Column;
        let rows = concurrency_slot::Entity::find()
            .secure()
            .scope_with(&untenanted_scope())
            .filter(
                Condition::all()
                    .add(Column::DimensionCode.eq(SLOT_QUEUE_GLOBAL))
                    .add(Column::ScopeId.eq(key.queue)),
            )
            .all(conn)
            .await?;
        Ok(rows.into_iter().map(|row| (row.shard, row.used)).collect())
    }
}

/// Makes sure the row of a concurrency slot exists.
pub async fn ensure_slot_row<C: DBRunner>(
    conn: &C,
    tenants: &AccessScope,
    (key, shard): Slot,
    quota: i32,
    now: OffsetDateTime,
) -> Result<(), StoreError> {
    if let Some(tenant) = key.tenant {
        use tenant_concurrency_slot::Column;
        let row = tenant_concurrency_slot::ActiveModel {
            owner_tenant_id: Set(tenant),
            dimension_code: Set(SLOT_QUEUE_TENANT),
            scope_id: Set(key.queue),
            shard: Set(shard),
            limit_value: Set(quota),
            used: Set(0),
            updated_at: Set(now),
        };
        let pk = [
            Column::OwnerTenantId,
            Column::DimensionCode,
            Column::ScopeId,
            Column::Shard,
        ];
        ignored(
            tenant_concurrency_slot::Entity::insert(row.clone())
                .secure()
                .scope_with_model(tenants, &row)?
                .on_conflict_raw(OnConflict::columns(pk).do_nothing_on(pk).to_owned())
                .exec(conn)
                .await,
        )
    } else {
        use concurrency_slot::Column;
        let row = concurrency_slot::ActiveModel {
            dimension_code: Set(SLOT_QUEUE_GLOBAL),
            scope_id: Set(key.queue),
            shard: Set(shard),
            limit_value: Set(quota),
            used: Set(0),
            updated_at: Set(now),
        };
        let pk = [Column::DimensionCode, Column::ScopeId, Column::Shard];
        ignored(
            concurrency_slot::Entity::insert(row.clone())
                .secure()
                .scope_with_model(&untenanted_scope(), &row)?
                .on_conflict_raw(OnConflict::columns(pk).do_nothing_on(pk).to_owned())
                .exec(conn)
                .await,
        )
    }
}

/// Changes a concurrency slot by `delta` places. A positive delta is taken
/// only while it fits under `quota`; a negative one never goes below zero.
/// `true` when the row changed.
pub async fn change_slot<C: DBRunner>(
    conn: &C,
    tenants: &AccessScope,
    (key, shard): Slot,
    delta: i32,
    quota: i32,
    now: OffsetDateTime,
) -> Result<bool, StoreError> {
    let changed = if let Some(tenant) = key.tenant {
        use tenant_concurrency_slot::Column;
        let mut guard = Condition::all()
            .add(Column::OwnerTenantId.eq(tenant))
            .add(Column::DimensionCode.eq(SLOT_QUEUE_TENANT))
            .add(Column::ScopeId.eq(key.queue))
            .add(Column::Shard.eq(shard));
        let mut update = tenant_concurrency_slot::Entity::update_many()
            .col_expr(Column::Used, Expr::col(Column::Used).add(delta))
            .col_expr(Column::UpdatedAt, Expr::value(now));
        if delta > 0 {
            guard = guard.add(Column::Used.lte(quota - delta));
            update = update.col_expr(Column::LimitValue, Expr::value(quota));
        } else {
            guard = guard.add(Column::Used.gte(-delta));
        }
        update
            .filter(guard)
            .secure()
            .scope_with(tenants)
            .exec(conn)
            .await?
    } else {
        use concurrency_slot::Column;
        let mut guard = Condition::all()
            .add(Column::DimensionCode.eq(SLOT_QUEUE_GLOBAL))
            .add(Column::ScopeId.eq(key.queue))
            .add(Column::Shard.eq(shard));
        let mut update = concurrency_slot::Entity::update_many()
            .col_expr(Column::Used, Expr::col(Column::Used).add(delta))
            .col_expr(Column::UpdatedAt, Expr::value(now));
        if delta > 0 {
            guard = guard.add(Column::Used.lte(quota - delta));
            update = update.col_expr(Column::LimitValue, Expr::value(quota));
        } else {
            guard = guard.add(Column::Used.gte(-delta));
        }
        update
            .filter(guard)
            .secure()
            .scope_with(&untenanted_scope())
            .exec(conn)
            .await?
    };
    Ok(changed.rows_affected > 0)
}

/// Gives back the concurrency slots a leased task holds, in counter order.
pub async fn release_slots<C: DBRunner>(
    conn: &C,
    tenants: &AccessScope,
    queue: Uuid,
    tenant: Uuid,
    queue_shard: Option<i16>,
    tenant_shard: Option<i16>,
    now: OffsetDateTime,
) -> Result<bool, StoreError> {
    let mut freed = false;
    if let Some(shard) = queue_shard {
        let key = SlotKey {
            tenant: None,
            queue,
        };
        freed |= change_slot(conn, tenants, (key, shard), -1, 0, now).await?;
    }
    if let Some(shard) = tenant_shard {
        let key = SlotKey {
            tenant: Some(tenant),
            queue,
        };
        freed |= change_slot(conn, tenants, (key, shard), -1, 0, now).await?;
    }
    Ok(freed)
}

/// Changes one shard of a depth counter, without a limit check. It never
/// goes below zero: a decrement that is larger than the counter changes
/// nothing, and then takes no lock on the row.
///
/// A change of zero only locks the row for the rest of the transaction, so
/// that a later change of it cannot wait for another transaction.
pub async fn change_backlog<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    key: BacklogKey,
    delta: i32,
    now: OffsetDateTime,
) -> Result<(), StoreError> {
    use tenant_queue_backlog::Column;
    let mut guard = Condition::all()
        .add(Column::OwnerTenantId.eq(key.tenant))
        .add(Column::DimensionCode.eq(key.dimension))
        .add(Column::QueueId.eq(key.queue))
        .add(Column::Shard.eq(key.shard));
    if delta < 0 {
        guard = guard.add(Column::Used.gte(-delta));
    }
    tenant_queue_backlog::Entity::update_many()
        .col_expr(Column::Used, Expr::col(Column::Used).add(delta))
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .filter(guard)
        .secure()
        .scope_with(scope)
        .exec(conn)
        .await?;
    Ok(())
}

/// A request for one place in a depth counter.
#[derive(Debug, Clone, Copy)]
pub struct BacklogPlace {
    /// The counted set.
    pub dimension: DepthDimension,
    /// The tenant.
    pub tenant: Uuid,
    /// The queue of the task.
    pub queue: Uuid,
    /// The most tasks of the set; zero for no limit.
    pub limit: u64,
    /// Most shards of the counter.
    pub max_shards: u16,
    /// Picks the shard to try first.
    pub spread: usize,
    /// `false` for a task that re-enters the set and is never refused.
    pub guarded: bool,
}

/// Whether, of the two depth counters a task moves between, the one it
/// enters is written first.
///
/// The rows of the depth counters are locked in the order of their key:
/// tenant, dimension, queue, shard (DESIGN §3.7, Lock ordering). A move
/// stays with one tenant, so the dimension decides. Every move follows
/// this one rule, whatever its direction: two transactions that move
/// tasks of one tenant in opposite directions then wait for each other in
/// a line and never in a circle.
#[must_use]
pub(super) const fn enters_first(leaves_dimension: i16, enters_dimension: i16) -> bool {
    enters_dimension < leaves_dimension
}

/// Moves a task from one depth counter to another: gives back the place it
/// had (`leaves`, when the set it leaves is counted) and takes one in the
/// set it enters. The two rows are written in lock order, see
/// [`enters_first`]. Returns the shard of the new place.
///
/// # Errors
///
/// As [`take_backlog`].
pub async fn move_backlog<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    leaves: Option<BacklogKey>,
    enters: BacklogPlace,
    now: OffsetDateTime,
) -> Result<Option<i16>, StoreError> {
    let Some(leaves) = leaves else {
        return take_backlog(conn, scope, enters, now).await;
    };
    let enters_dimension = enters.dimension.code().unwrap_or(i16::MAX);
    if enters_first(leaves.dimension, enters_dimension) {
        let shard = take_backlog(conn, scope, enters, now).await?;
        change_backlog(conn, scope, leaves, -1, now).await?;
        Ok(shard)
    } else {
        change_backlog(conn, scope, leaves, -1, now).await?;
        take_backlog(conn, scope, enters, now).await
    }
}

/// Takes one place in a depth counter and returns the shard that gave it;
/// `None` when the set is not limited.
///
/// # Errors
///
/// [`StoreError::DepthLimit`] when the place is guarded and every shard is
/// full.
pub async fn take_backlog<C: DBRunner>(
    conn: &C,
    scope: &AccessScope,
    place: BacklogPlace,
    now: OffsetDateTime,
) -> Result<Option<i16>, StoreError> {
    use tenant_queue_backlog::Column;

    if place.limit == 0 {
        return Ok(None);
    }
    let shares = shard_shares(place.limit, place.max_shards);
    let first = place.spread % shares.len();
    for step in 0..shares.len() {
        let index = (first + step) % shares.len();
        let shard = i16::try_from(index).unwrap_or(0);
        let room = i32::try_from(shares[index]).unwrap_or(i32::MAX);
        if room == 0 {
            continue;
        }
        let Some(key) = BacklogKey::of(place.dimension, place.tenant, place.queue, shard) else {
            return Ok(None);
        };
        let row = tenant_queue_backlog::ActiveModel {
            owner_tenant_id: Set(key.tenant),
            dimension_code: Set(key.dimension),
            queue_id: Set(key.queue),
            shard: Set(shard),
            limit_value: Set(room),
            used: Set(0),
            updated_at: Set(now),
        };
        let pk = [
            Column::OwnerTenantId,
            Column::DimensionCode,
            Column::QueueId,
            Column::Shard,
        ];
        ignored(
            tenant_queue_backlog::Entity::insert(row.clone())
                .secure()
                .scope_with_model(scope, &row)?
                .on_conflict_raw(OnConflict::columns(pk).do_nothing_on(pk).to_owned())
                .exec(conn)
                .await,
        )?;
        // The limit is checked by the statement that takes the place, and
        // the row follows the configured limit.
        let mut guard = Condition::all()
            .add(Column::OwnerTenantId.eq(key.tenant))
            .add(Column::DimensionCode.eq(key.dimension))
            .add(Column::QueueId.eq(key.queue))
            .add(Column::Shard.eq(shard));
        if place.guarded {
            guard = guard.add(Column::Used.lt(room));
        }
        let taken = tenant_queue_backlog::Entity::update_many()
            .col_expr(Column::Used, Expr::col(Column::Used).add(1))
            .col_expr(Column::LimitValue, Expr::value(room))
            .col_expr(Column::UpdatedAt, Expr::value(now))
            .filter(guard)
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await?;
        if taken.rows_affected > 0 {
            return Ok(Some(shard));
        }
    }
    Err(StoreError::DepthLimit(place.dimension))
}

#[cfg(test)]
#[path = "counters_tests.rs"]
mod counters_tests;
