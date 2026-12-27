//! `SQLite` unit tests for [`account_management::infra::lease::LeaseManager`].
//!
//! Covers the acquire path: fresh INSERT, contention rejection, and
//! expired-row steal with `attempts` bump. The fence-in-tx and
//! heartbeat paths live in `lease_guard_sqlite.rs`; multi-replica
//! contention (40001 retry, concurrent acquire races) is exercised by
//! `coord_lease_integration_pg.rs` because the `SQLite` single-writer
//! model does not surface those scenarios.

#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, coverage(off))]
#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::time::Duration;

use sea_orm::sea_query::Expr;
use sea_orm::{ActiveValue, ColumnTrait, EntityTrait, QueryFilter};
use time::OffsetDateTime;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use toolkit_db::secure::{SecureEntityExt, SecureUpdateExt};
use toolkit_security::AccessScope;
use uuid::Uuid;

use account_management::infra::lease::{CoordError, LeaseManager};
use account_management::infra::storage::entity::am_leases;

use common::{setup_sqlite, setup_sqlite_file};

const KEY: &str = "hierarchy_integrity";
const TTL: Duration = Duration::from_mins(10);

#[tokio::test]
async fn acquire_inserts_when_free() {
    let harness = setup_sqlite().await.expect("setup_sqlite");
    let db = harness.provider.db();
    let mgr = LeaseManager::new(db.clone());

    let guard = mgr.acquire(KEY, TTL).await.expect("acquire");

    let row = read_row(&harness.provider, KEY).await.expect("row present");
    assert_eq!(row.key, KEY);
    assert_eq!(row.locked_by, Some(guard.locked_by()));
    assert_eq!(row.attempts, 1, "fresh acquire records attempts=1");
    assert!(
        row.locked_until > OffsetDateTime::now_utc(),
        "locked_until must be in the future ({} vs now)",
        row.locked_until
    );
}

#[tokio::test]
async fn acquire_returns_held_when_active() {
    let harness = setup_sqlite().await.expect("setup_sqlite");
    let db = harness.provider.db();
    let mgr = LeaseManager::new(db.clone());

    // Pre-seed an active lease held by someone else.
    let peer = Uuid::new_v4();
    let far_future = OffsetDateTime::now_utc() + Duration::from_hours(1);
    insert_lease_row(&harness.provider, KEY, Some(peer), far_future, 1)
        .await
        .expect("seed peer lease");

    match mgr.acquire(KEY, TTL).await {
        Err(CoordError::LeaseHeld) => {}
        other => panic!("expected LeaseHeld, got {other:?}"),
    }

    // Row unchanged: still held by the peer with attempts=1.
    let row = read_row(&harness.provider, KEY).await.expect("row present");
    assert_eq!(row.locked_by, Some(peer));
    assert_eq!(row.attempts, 1, "rejected acquire must not bump attempts");
}

#[tokio::test]
async fn acquire_steals_when_expired() {
    let harness = setup_sqlite().await.expect("setup_sqlite");
    let db = harness.provider.db();
    let mgr = LeaseManager::new(db.clone());

    // Pre-seed an expired lease held by someone else.
    let peer = Uuid::new_v4();
    let epoch = OffsetDateTime::UNIX_EPOCH;
    insert_lease_row(&harness.provider, KEY, Some(peer), epoch, 1)
        .await
        .expect("seed expired peer lease");

    let guard = mgr.acquire(KEY, TTL).await.expect("steal expired lease");
    assert_ne!(
        guard.locked_by(),
        peer,
        "stealer must hold a fresh uuid, not the peer's"
    );

    let row = read_row(&harness.provider, KEY).await.expect("row present");
    assert_eq!(
        row.locked_by,
        Some(guard.locked_by()),
        "row's locked_by switched to the stealer"
    );
    assert_eq!(
        row.attempts, 2,
        "steal must bump attempts (peer's 1 -> 2 for the takeover)"
    );
    assert!(
        row.locked_until > OffsetDateTime::now_utc(),
        "locked_until pushed forward by ttl"
    );
}

#[tokio::test]
async fn acquire_writes_db_clock_locked_until() {
    let harness = setup_sqlite().await.expect("setup_sqlite");
    let db = harness.provider.db();
    let mgr = LeaseManager::new(db.clone());

    let before = OffsetDateTime::now_utc();
    let _guard = mgr
        .acquire(KEY, Duration::from_mins(1))
        .await
        .expect("acquire");
    let after = OffsetDateTime::now_utc();

    let row = read_row(&harness.provider, KEY).await.expect("row present");
    // Worker-clock INSERT (variant (a) in plan §4.3): locked_until ~
    // now + ttl. Allow a wide window to absorb test-runner jitter.
    assert!(
        row.locked_until > before,
        "locked_until {} must be after acquire start {}",
        row.locked_until,
        before
    );
    assert!(
        row.locked_until < after + Duration::from_secs(70),
        "locked_until {} must be at most ttl past acquire end {}",
        row.locked_until,
        after
    );
}

/// The first holder has died before it renewed its lease. The slot must be free
/// when the lease has expired, and not only on the next day.
#[tokio::test]
async fn acquire_steals_what_expired_a_moment_ago() {
    let harness = setup_sqlite().await.expect("setup_sqlite");
    let expired = OffsetDateTime::now_utc() - Duration::from_secs(2);
    insert_lease_row(&harness.provider, KEY, Some(Uuid::new_v4()), expired, 1)
        .await
        .expect("seed the lease of a dead holder");

    let guard = LeaseManager::new(harness.provider.db())
        .acquire(KEY, TTL)
        .await;

    guard.expect("steal the expired lease");
}

/// Another connection writes, as the outbox does when a process starts. `SQLite`
/// lets a transaction wait for it only if that one begins with a write. After a
/// read it fails at once, and the sweep then skips its first pass.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn acquire_waits_for_another_writer() {
    let dir = tempfile::tempdir().expect("temp dir");
    let harness = setup_sqlite_file(&dir).await.expect("setup_sqlite_file");
    let expired = OffsetDateTime::now_utc() - Duration::from_secs(2);
    insert_lease_row(&harness.provider, KEY, Some(Uuid::new_v4()), expired, 1)
        .await
        .expect("seed the lease of a dead holder");
    let mgr = LeaseManager::new(harness.provider.db());
    for key in [KEY, "a new key"] {
        let (writes, is_writing) = oneshot::channel();
        let other = harness.provider.db();
        let other = tokio::spawn(async move {
            let write = other.transaction_ref(|tx| {
                Box::pin(async move {
                    // It changes nothing and has the write lock all the same.
                    am_leases::Entity::update_many()
                        .col_expr(am_leases::Column::Attempts, Expr::value(0))
                        .filter(am_leases::Column::Key.eq("nobody"))
                        .secure()
                        .scope_with(&AccessScope::allow_all())
                        .exec(tx)
                        .await
                        .expect("write");
                    writes.send(()).expect("the test listens");
                    tokio::time::sleep(Duration::from_millis(500)).await;
                    Ok(())
                })
            });
            write.await.expect("commit");
        });
        is_writing.await.expect("it has the write lock");

        let guard = mgr.acquire(key, TTL).await;

        guard.unwrap_or_else(|err| panic!("{key}: {err:?}"));
        other.await.expect("join");
    }
}

#[tokio::test]
async fn exclusive_work_keeps_the_others_out_and_frees_the_slot() {
    let harness = setup_sqlite().await.expect("setup_sqlite");
    let mgr = LeaseManager::new(harness.provider.db());
    let stop = CancellationToken::new();

    for round in 0..2 {
        let work = async {
            let peer = mgr.run_exclusively(KEY, TTL, &stop, async { panic!("a peer works too") });
            assert!(matches!(peer.await, Err(CoordError::LeaseHeld)));
            round
        };
        let done = mgr.run_exclusively(KEY, TTL, &stop, work).await;
        assert_eq!(done.expect("the slot is free"), Some(round));
    }

    let work = async {
        stop.cancel();
        std::future::pending::<()>().await;
    };
    let stopped = mgr.run_exclusively(KEY, TTL, &stop, work).await;
    assert_eq!(stopped.expect("the slot is free"), None);
    let guard = mgr.acquire(KEY, TTL).await;
    guard.expect("a stop frees the slot too");
}

/// The process stops while it takes the lease, at any point on the way. Also when its
/// COMMIT is under way the next process need not wait until the lease expires.
#[tokio::test]
async fn a_stop_on_the_way_to_the_lease_frees_the_slot() {
    let harness = setup_sqlite().await.expect("setup_sqlite");
    let mgr = LeaseManager::new(harness.provider.db());

    for polls in 0_u32.. {
        let stop = CancellationToken::new();
        let has_begun = std::cell::Cell::new(false);
        let work = async {
            // The lease was faster than the stop.
            has_begun.set(true);
            stop.cancel();
            std::future::pending::<()>().await;
        };
        let ended = {
            let mut run = std::pin::pin!(mgr.run_exclusively(KEY, TTL, &stop, work));
            let mut left = polls;
            std::future::poll_fn(|cx| {
                if left == 0 {
                    stop.cancel();
                }
                left = left.saturating_sub(1);
                run.as_mut().poll(cx)
            })
            .await
        };

        assert_eq!(ended.expect("no peer has it"), None);
        let next = mgr.acquire(KEY, TTL).await;
        let next = next.unwrap_or_else(|err| panic!("stopped after {polls} polls: {err:?}"));
        next.release().await.expect("release");
        if has_begun.get() {
            assert!(polls > 1, "the stop has come on the way too");
            return;
        }
    }
}

/// A peer has taken the lease over. The holder must not go on as if nothing
/// had happened, and must not free the slot of the peer.
#[tokio::test]
async fn exclusive_work_ends_when_the_lease_is_lost() {
    let harness = setup_sqlite().await.expect("setup_sqlite");
    let mgr = LeaseManager::new(harness.provider.db());
    let peer = Uuid::new_v4();
    let work = async {
        let conn = harness.provider.conn().expect("conn");
        am_leases::Entity::update_many()
            .col_expr(am_leases::Column::LockedBy, Expr::value(peer))
            .filter(am_leases::Column::Key.eq(KEY))
            .secure()
            .scope_with(&AccessScope::allow_all())
            .exec(&conn)
            .await
            .expect("take the lease over");
        std::future::pending::<()>().await;
    };

    let stop = CancellationToken::new();
    let lost = mgr
        .run_exclusively(KEY, Duration::from_secs(3), &stop, work)
        .await;

    assert!(matches!(lost, Err(CoordError::LeaseLost)), "{lost:?}");
    let row = read_row(&harness.provider, KEY).await.expect("row present");
    assert_eq!(row.locked_by, Some(peer));
}

// ---------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------

async fn read_row(
    provider: &std::sync::Arc<account_management::infra::storage::repo_impl::AmDbProvider>,
    key: &str,
) -> Option<am_leases::Model> {
    let conn = provider.conn().expect("conn");
    am_leases::Entity::find()
        .filter(am_leases::Column::Key.eq(key))
        .secure()
        .scope_with(&AccessScope::allow_all())
        .one(&conn)
        .await
        .expect("read am_leases row")
}

async fn insert_lease_row(
    provider: &std::sync::Arc<account_management::infra::storage::repo_impl::AmDbProvider>,
    key: &str,
    locked_by: Option<Uuid>,
    locked_until: OffsetDateTime,
    attempts: i32,
) -> anyhow::Result<()> {
    let conn = provider.conn()?;
    let am = am_leases::ActiveModel {
        key: ActiveValue::Set(key.to_owned()),
        locked_by: ActiveValue::Set(locked_by),
        locked_until: ActiveValue::Set(locked_until),
        attempts: ActiveValue::Set(attempts),
    };
    toolkit_db::secure::secure_insert::<am_leases::Entity>(am, &AccessScope::allow_all(), &conn)
        .await
        .map_err(|e| anyhow::anyhow!("insert am_leases failed: {e:?}"))?;
    Ok(())
}
