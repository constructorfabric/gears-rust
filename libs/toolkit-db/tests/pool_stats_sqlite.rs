#![allow(clippy::unwrap_used, clippy::expect_used)]
#![cfg(feature = "sqlite")]

//! [`Db::pool_stats`] reads the pool's counters: the ceiling it was given,
//! and a checked-out connection counted as in use until it is returned.

use toolkit_db::{ConnectOpts, connect_db};

#[tokio::test]
async fn pool_stats_report_the_ceiling_and_a_held_connection() {
    let db = connect_db(
        "sqlite::memory:",
        ConnectOpts {
            max_conns: Some(3),
            ..ConnectOpts::default()
        },
    )
    .await
    .expect("connects");

    let before = db.pool_stats().expect("a sqlx pool is behind the handle");
    assert_eq!(before.max, 3, "the configured ceiling");
    assert!(before.size >= 1, "connecting opened one");

    let inside = db.clone();
    let stats = db
        .transaction_ref(move |_tx| Box::pin(async move { Ok(inside.pool_stats()) }))
        .await
        .expect("the transaction runs")
        .expect("stats inside");
    assert!(
        stats.in_use() >= 1,
        "the transaction holds a connection: {stats:?}"
    );
}
