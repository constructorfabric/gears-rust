//! Opening a transaction on a pool, safe to cancel.
//!
//! `sqlx` counts a `MySQL` transaction only once the server has answered its
//! `BEGIN`. A caller dropped while it waits for that answer would leave its
//! connection inside a transaction that nothing rolls back, and the pool's
//! next user would run inside it: what it writes outside a transaction of its
//! own is not committed.
//!
//! The model is `libs/toolkit-db/src/tx_begin.rs`, which cannot be called
//! from here: its module is private, and it begins on a `SeaORM` connection,
//! where this plugin holds a `sqlx` pool (see the crate docs).

use sqlx::{MySql, MySqlPool, Transaction};
use tokio::sync::oneshot;
use tracing::Instrument;
use tracing::instrument::WithSubscriber;

/// Begins a transaction on `pool`.
///
/// The `BEGIN` runs in a task of its own, in the caller's span and under its
/// subscriber, so it always finishes. When the caller has gone, that task
/// drops the finished transaction, which queues its `ROLLBACK` before the
/// connection goes back to the pool. A panic in the task is resumed here.
///
/// The task also waits for the connection, so a caller cancelled in that wait
/// still takes one when its turn comes; the pool's acquire timeout bounds it.
pub async fn begin(pool: &MySqlPool) -> Result<Transaction<'static, MySql>, sqlx::Error> {
    let pool = pool.clone();
    let (answer, answered) = oneshot::channel();
    let task = tokio::spawn(
        async move {
            match answer.send(pool.begin().await) {
                Ok(()) => {}
                // The caller has gone. Dropping the transaction queues its
                // ROLLBACK.
                Err(Ok(transaction)) => {
                    tracing::debug!(
                        "transaction begun after its caller went away; rolling it back"
                    );
                    drop(transaction);
                }
                Err(Err(error)) => {
                    tracing::debug!(%error, "transaction begin failed after its caller went away");
                }
            }
        }
        .in_current_span()
        .with_current_subscriber(),
    );
    if let Ok(begun) = answered.await {
        return begun;
    }
    // The task ended without an answer: it panicked, or the runtime is
    // shutting down.
    match task.await {
        Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
        _ => Err(sqlx::Error::WorkerCrashed),
    }
}
