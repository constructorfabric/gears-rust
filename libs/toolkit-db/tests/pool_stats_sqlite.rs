#![allow(
    clippy::expect_used,
    reason = "a test states what it expects and fails loudly"
)]
#![cfg(feature = "sqlite")]

//! [`Db::pool_stats`] reads the pool's counters: the ceiling it was given,
//! and a checked-out connection counted as in use until it is returned.

use std::time::Duration;

use toolkit_db::{ConnectOpts, Db, DbError, PoolStats, TxConfig, connect_db};

/// Wait for every connection to be back: the pool takes one back in the
/// background, after the call that held it has answered.
async fn all_returned(db: &Db) -> PoolStats {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let stats = db.pool_stats().expect("a sqlx pool is behind the handle");
            if stats.in_use() == 0 {
                return stats;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the connections come back")
}

#[tokio::test]
async fn pool_stats_follow_a_connection_out_and_back() {
    let db = connect_db(
        "sqlite::memory:",
        ConnectOpts {
            max_conns: Some(3),
            ..ConnectOpts::default()
        },
    )
    .await
    .expect("connects");

    let before = all_returned(&db).await;
    assert_eq!(before.max, 3, "the configured ceiling");
    assert!(before.idle >= 1, "connecting left one open: {before:?}");

    let held = db
        .transaction(TxConfig::read_write(), async |_tx| {
            Ok::<_, DbError>(db.pool_stats())
        })
        .await
        .expect("the transaction runs")
        .expect("stats inside");
    assert_eq!(held.in_use(), 1, "the transaction holds one: {held:?}");

    let after = all_returned(&db).await;
    assert!(after.idle >= 1, "it is open and free again: {after:?}");
}
