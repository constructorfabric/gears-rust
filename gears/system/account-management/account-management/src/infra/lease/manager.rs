//! `LeaseManager` — acquire path for the AM-local distributed lease.
//!
//! [`LeaseManager::acquire`] writes first and never reads. It takes over the row
//! of an expired lease, and if there is none, it inserts the row, unless
//! somebody else has it. If neither changes a row, a peer holds the lease
//! ([`CoordError::LeaseHeld`]).
//!
//! Each of the two statements decides by itself, so the transaction needs no
//! `SERIALIZABLE`. Two workers that take over the same expired lease meet at the
//! row. The second one waits for the first, and `PostgreSQL` then looks at the
//! condition again and finds a live lease.
//!
//! `SQLite` needs the write to come first. A transaction that starts with a read
//! fails at once when it wants to write while another connection writes, without
//! the busy timeout.
//!
//! A take-over uses the DB clock only (`locked_until < NOW()`), so a worker whose
//! clock is ahead cannot take a live lease. The INSERT writes the first
//! `locked_until` with the clock of the worker.

use std::time::Duration;

use sea_orm::ExprTrait;
use sea_orm::sea_query::{Expr, Func, SimpleExpr};
use sea_orm::{ActiveValue, ColumnTrait, DbErr, EntityTrait, QueryFilter};
use time::OffsetDateTime;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use toolkit_db::Db;
use toolkit_db::secure::{
    DbTx, ScopeError, SecureInsertExt, SecureOnConflict, SecureUpdateExt, TxConfig,
    TxIsolationLevel,
};
use toolkit_security::AccessScope;
use uuid::Uuid;

use crate::infra::storage::entity::am_leases;

use super::error::CoordError;
use super::guard::{LeaseGuard, RenewalState};

/// How long [`LeaseManager::run_exclusively`] may need after its work, or after a stop
/// on the way to the lease. It is short for the stop of the process, which has more to
/// do.
const LONGEST_END: Duration = Duration::from_secs(5);

/// How long [`LeaseManager::acquire`] waits for the row of a lease that is over. A
/// peer that takes the lease has the row for two statements. Whoever has it for
/// longer works on the database by hand.
const LONGEST_WAIT: Duration = Duration::from_secs(5);

/// Acquire-side entry point for the AM-local lease primitive. Cheap
/// to construct (clones an `Arc<DbHandle>` internally via `Db`) and
/// safe to keep behind an `Arc` shared across reconciler ticks.
#[derive(Clone)]
pub struct LeaseManager {
    db: Db,
}

impl LeaseManager {
    #[must_use]
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    /// Try to acquire the lease keyed by `key` with the given `ttl`.
    ///
    /// On success returns a [`LeaseGuard`] bound to a fresh
    /// `locked_by` UUID; on a peer already holding the slot returns
    /// [`CoordError::LeaseHeld`]. Transient contention is retried by
    /// the underlying [`toolkit_db::Db::transaction_with_retry`]
    /// helper; persistent DB failures surface via
    /// [`CoordError::Db`].
    ///
    /// # Errors
    ///
    /// * [`CoordError::LeaseHeld`] — peer holds the slot (live row,
    ///   non-expired `locked_until`).
    /// * [`CoordError::Db`] — any DB failure not covered by the
    ///   retry helper's contention classification, and the end of the wait for
    ///   the row after [`LONGEST_WAIT`] on `PostgreSQL`.
    pub async fn acquire(&self, key: &str, ttl: Duration) -> Result<LeaseGuard, CoordError> {
        let my_uuid = Uuid::new_v4();
        let engine = self.db.db_engine();
        let key_owned = key.to_owned();

        self.db
            .transaction_with_retry::<(), CoordError, _, _>(
                TxConfig::with_isolation(TxIsolationLevel::ReadCommitted),
                CoordError::db_err,
                move |tx| {
                    // FnMut body — clone the captured key on every
                    // attempt so a retried iteration owns a fresh
                    // String. `my_uuid` is `Copy`.
                    let key = key_owned.clone();
                    Box::pin(async move {
                        tx.set_lock_timeout(LONGEST_WAIT).await?;
                        if take_over_expired(tx, engine, &key, my_uuid, ttl).await?
                            || insert_unless_there(tx, &key, my_uuid, ttl).await?
                        {
                            Ok(())
                        } else {
                            Err(CoordError::LeaseHeld)
                        }
                    })
                },
            )
            .await?;

        Ok(LeaseGuard::new(
            self.db.clone(),
            key.to_owned(),
            my_uuid,
            ttl,
        ))
    }

    /// Run `work` while this process holds the lease `key`. The lease is
    /// renewed for as long as `work` takes, and released after it.
    ///
    /// On `stop` the work ends at once, and the answer is `None`. The lease is
    /// released, so that a restarted process need not wait for it. That is also so when
    /// the stop comes while the lease is taken: the COMMIT can be under way then, so
    /// this waits for its answer first.
    ///
    /// Everything after the work or the stop has [`LONGEST_END`] together. A database
    /// that does not answer then keeps nobody here: the lease expires by itself.
    ///
    /// When the lease is lost, `work` is dropped where it stands, but another
    /// holder may have begun a moment before. So this is for work whose steps
    /// check for themselves that they are still right.
    ///
    /// # Errors
    ///
    /// * [`CoordError::LeaseHeld`] — another process has the lease, and `work`
    ///   has not begun.
    /// * [`CoordError::LeaseLost`] — the lease was lost before `work` ended.
    /// * [`CoordError::Db`] — the lease could not be acquired.
    pub async fn run_exclusively<T>(
        &self,
        key: &str,
        ttl: Duration,
        stop: &CancellationToken,
        work: impl Future<Output = T>,
    ) -> Result<Option<T>, CoordError> {
        let Some(guard) = self.acquire_unless_stopped(key, ttl, stop).await? else {
            return Ok(None);
        };
        let mut renewal = guard.spawn_renewal(ttl / 3);
        let done = tokio::select! {
            biased;
            _ = renewal.state.wait_for(|state| *state == RenewalState::Lost) => None,
            done = stop.run_until_cancelled(work) => Some(done),
        };
        let until = Instant::now() + LONGEST_END;
        renewal.shutdown_until(until).await;
        let done = done.ok_or(CoordError::LeaseLost)?;
        release_until(guard, until).await;
        Ok(done)
    }

    /// [`Self::acquire`], or `None` on `stop`. A lease that was taken all the same is
    /// released again.
    async fn acquire_unless_stopped(
        &self,
        key: &str,
        ttl: Duration,
        stop: &CancellationToken,
    ) -> Result<Option<LeaseGuard>, CoordError> {
        if stop.is_cancelled() {
            return Ok(None);
        }
        let mut acquire = Box::pin(self.acquire(key, ttl));
        if let Some(acquired) = stop.run_until_cancelled(&mut acquire).await {
            return acquired.map(Some);
        }
        let until = Instant::now() + LONGEST_END;
        match tokio::time::timeout_at(until, acquire).await {
            Ok(Ok(guard)) => release_until(guard, until).await,
            // A peer has it, or it was not taken.
            Ok(Err(_)) => {}
            Err(_elapsed) => tracing::warn!(
                target: "am.lease",
                key,
                "the database did not say in time whether a lease was taken; if it was, it \
                 stays taken until it expires"
            ),
        }
        Ok(None)
    }
}

/// Release the lease. If that takes longer than `until` or fails, the lease expires
/// by itself, and the log says so.
async fn release_until(guard: LeaseGuard, until: Instant) {
    let key = guard.key().to_owned();
    let failure = match tokio::time::timeout_at(until, guard.release()).await {
        Ok(Ok(())) => return,
        Ok(Err(err)) => err.to_string(),
        Err(_elapsed) => "the database did not answer in time".to_owned(),
    };
    tracing::warn!(
        target: "am.lease",
        key,
        error = %failure,
        "a lease could not be released; it stays taken until it expires"
    );
}

/// Take the row of a lease that is over, or that its holder has released.
/// `false` when there is no such row.
async fn take_over_expired(
    tx: &DbTx<'_>,
    engine: &str,
    key: &str,
    holder: Uuid,
    ttl: Duration,
) -> Result<bool, CoordError> {
    let expired = am_leases::Column::Key
        .eq(key)
        .and(locked_until_expr(engine).lt(now_expr(engine)));
    let updated = am_leases::Entity::update_many()
        .col_expr(am_leases::Column::LockedBy, Expr::value(holder))
        .col_expr(
            am_leases::Column::LockedUntil,
            ttl_expr(engine, ttl_secs_i64(ttl)),
        )
        .col_expr(
            am_leases::Column::Attempts,
            Expr::col(am_leases::Column::Attempts).add(1),
        )
        .filter(expired)
        .secure()
        .scope_with(&AccessScope::allow_all())
        .exec(tx)
        .await
        .map_err(map_scope_err)?;
    Ok(updated.rows_affected > 0)
}

/// Insert the row of a lease that nobody has ever held. `false` when there is a
/// row: its lease is live, or a peer was faster.
async fn insert_unless_there(
    tx: &DbTx<'_>,
    key: &str,
    holder: Uuid,
    ttl: Duration,
) -> Result<bool, CoordError> {
    let row = am_leases::ActiveModel {
        key: ActiveValue::Set(key.to_owned()),
        locked_by: ActiveValue::Set(Some(holder)),
        locked_until: ActiveValue::Set(OffsetDateTime::now_utc() + ttl),
        attempts: ActiveValue::Set(1),
    };
    let mut keep_the_other =
        SecureOnConflict::<am_leases::Entity>::columns([am_leases::Column::Key]);
    keep_the_other.inner_mut().do_nothing();
    let inserted = am_leases::Entity::insert(row)
        .secure()
        .scope_unchecked(&AccessScope::allow_all())
        .map_err(map_scope_err)?
        .on_conflict(keep_the_other)
        .exec(tx)
        .await;
    match inserted {
        Ok(_) => Ok(true),
        // The `DO NOTHING` arm.
        Err(ScopeError::Db(DbErr::RecordNotInserted)) => Ok(false),
        Err(err) => Err(map_scope_err(err)),
    }
}

/// SQL expression for "DB-side now" per dialect.
///
/// Used by the steal-path filter (`WHERE locked_until < NOW()`) and
/// by the renewal UPDATE in [`super::guard::LeaseGuard::renew`].
/// Mirrors the existing `integrity::lock::build_db_cutoff_expr`
/// pattern at [`crate::infra::storage::integrity::lock`].
pub(super) fn now_expr(engine: &str) -> SimpleExpr {
    match engine {
        "postgres" => Expr::cust("NOW()"),
        "sqlite" => Expr::cust("datetime('now')"),
        other => panic!("am.lease: unsupported db_engine for now_expr: {other}"),
    }
}

/// `locked_until` in a form that can be compared with [`now_expr`]. `SQLite`
/// compares text, and the INSERT of `acquire` writes a time in another form
/// than `datetime` does.
pub(super) fn locked_until_expr(engine: &str) -> SimpleExpr {
    match engine {
        "sqlite" => Func::cust("datetime")
            .arg(Expr::col(am_leases::Column::LockedUntil))
            .into(),
        _ => Expr::col(am_leases::Column::LockedUntil),
    }
}

/// SQL expression for "DB-side now + `ttl_secs`" per dialect.
///
/// Used by acquire (steal path), renew, and any future fenced-write
/// that needs to bump `locked_until` while staying anchored on the
/// DB clock.
pub(super) fn ttl_expr(engine: &str, ttl_secs: i64) -> SimpleExpr {
    match engine {
        "postgres" => Expr::cust(format!("NOW() + INTERVAL '{ttl_secs} seconds'")),
        "sqlite" => Expr::cust(format!("datetime('now', '+{ttl_secs} seconds')")),
        other => panic!("am.lease: unsupported db_engine for ttl_expr: {other}"),
    }
}

/// SQL expression for the epoch sentinel per dialect — used by
/// `release` to mark a row as free without deleting it (preserves
/// the `attempts` counter as a forensic streak across the row's
/// lifetime).
pub(super) fn epoch_expr(engine: &str) -> SimpleExpr {
    match engine {
        "postgres" => Expr::cust("TIMESTAMP 'epoch'"),
        "sqlite" => Expr::cust("'1970-01-01 00:00:00+00:00'"),
        other => panic!("am.lease: unsupported db_engine for epoch_expr: {other}"),
    }
}

/// Lift a [`ScopeError`] surfaced from a secure-extension call into
/// [`CoordError::Db`]. `ScopeError::Db` carries the raw `DbErr`
/// straight through; the scope-shape variants are unexpected on the
/// `am_leases` table (no tenant column) and surface as `Db` failures
/// with a synthetic `Custom` `DbErr` so the retry classifier sees
/// `None` and propagates.
pub(super) fn map_scope_err(err: ScopeError) -> CoordError {
    match err {
        ScopeError::Db(db) => CoordError::Db(toolkit_db::DbError::Sea(db)),
        other => CoordError::Db(toolkit_db::DbError::Sea(sea_orm::DbErr::Custom(format!(
            "am.lease: unexpected ScopeError on no-scope am_leases table: {other:?}"
        )))),
    }
}

#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
pub(super) fn ttl_secs_i64(ttl: Duration) -> i64 {
    // `as_secs() -> u64`; coordinator-side TTLs are minutes (15 min
    // by default), well within `i64::MAX`. Saturate as a defensive
    // floor against pathological inputs.
    // `Ord::min` spelled explicitly: `ExprTrait` (in scope for the SQL builders
    // in this module) also has a `min`, which makes the method call ambiguous.
    Ord::min(ttl.as_secs(), i64::MAX as u64) as i64
}
