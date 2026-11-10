//! Exercise SKIP LOCKED and guarded lease acquisition on native backends.
#[path = "../../tests/common.rs"]
mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use sea_orm::{ConnectionTrait, DatabaseExecutor, Statement};
use tokio_util::sync::CancellationToken;
use toolkit_taskward::WorkerAction;

use super::prioritizer::SharedPrioritizer;
use super::store::OutboxStore;
use super::strategy::{
    LeasedStrategy, Pass, ProcessContext, ProcessResult, ProcessingStrategy, TransactionalStrategy,
};
use super::types::{LeaseConfig, OutboxConfig, SequencerConfig};
use super::workers::sequencer::Sequencer;
use super::{
    HandlerResult, LeasedMessageHandler, MessageResult, Outbox, OutboxMessage, Record,
    TransactionalHandler, outbox_migrations,
};
use crate::migration_runner::run_migrations_for_testing;
use crate::{ConnectOpts, connect_db};

struct UnexpectedHandler;

#[async_trait::async_trait]
impl TransactionalHandler for UnexpectedHandler {
    async fn handle(&self, _: &DatabaseExecutor<'_>, _: &[OutboxMessage]) -> HandlerResult {
        panic!("neither a contended nor an empty pass should call the handler");
    }
}

#[derive(Default)]
struct DeliveryCount(AtomicUsize);

#[async_trait::async_trait]
impl LeasedMessageHandler for DeliveryCount {
    async fn handle(&self, _: &OutboxMessage) -> MessageResult {
        self.0.fetch_add(1, Ordering::Relaxed);
        MessageResult::Ok
    }
}

async fn check_partition_contention(url: &str) -> anyhow::Result<()> {
    let db = connect_db(url, ConnectOpts::default()).await?;
    run_migrations_for_testing(&db, outbox_migrations()).await?;
    let outbox = Arc::new(Outbox::new_with_backend(
        OutboxConfig::default(),
        db.backend(),
    ));
    outbox.register_queue(&db, "contended", 1).await?;
    let partitions = outbox.all_partition_ids();
    let [partition_id] = partitions.as_slice() else {
        anyhow::bail!("expected one registered partition, got {partitions:?}");
    };

    let lock = db.begin_tx().await?;
    let row = lock
        .query_one_raw(Statement::from_string(
            db.backend(),
            "SELECT partition_id FROM toolkit_outbox_processor FOR UPDATE",
        ))
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing registered processor row"))?;
    assert_eq!(row.try_get_by_index::<i64>(0)?, *partition_id);

    let statements = outbox.statements_arc();
    let mailbox = outbox.trace_mailbox();
    let ctx = ProcessContext {
        db: &db,
        store: OutboxStore::new(&statements),
        partition_id: *partition_id,
        trace_mailbox: &mailbox,
        cancel: &CancellationToken::new(),
        stop_grace: Duration::from_secs(1),
    };
    let strategy = TransactionalStrategy::new(Box::new(UnexpectedHandler));
    let pass = tokio::time::timeout(Duration::from_secs(5), strategy.process(&ctx, 1)).await??;
    assert!(matches!(pass, Pass::Contended), "{pass:?}");

    lock.rollback().await?;
    let pass = strategy.process(&ctx, 1).await?;
    assert!(matches!(pass, Pass::Empty), "{pass:?}");

    check_foreign_lease(&ctx, outbox).await
}

async fn check_foreign_lease(ctx: &ProcessContext<'_>, outbox: Arc<Outbox>) -> anyhow::Result<()> {
    let db = ctx.db;
    let prioritizer = Arc::new(SharedPrioritizer::new());
    outbox.set_prioritizer(Arc::clone(&prioritizer));
    let record = Record::to("contended", 0)
        .payload(b"work".to_vec(), "text/plain")
        .build()?;
    outbox.enqueue(&db.conn()?, record).await?.fire();
    let mut sequencer = Sequencer::new(SequencerConfig::default(), outbox, db.clone(), prioritizer);
    sequencer.execute(ctx.cancel).await?;

    let holder = db.begin_tx().await?;
    let lease = ctx
        .store
        .exec_lease_acquire(
            &DatabaseExecutor::Transaction(&holder),
            "holder",
            30,
            ctx.partition_id,
        )
        .await?;
    assert!(lease.is_some());
    holder.commit().await?;
    let count = Arc::new(DeliveryCount::default());
    let strategy = LeasedStrategy::new(count.clone(), "waiting".into(), LeaseConfig::default());
    let pass = strategy.process(ctx, 1).await?;
    assert!(matches!(pass, Pass::Contended), "{pass:?}");
    assert_eq!(count.0.load(Ordering::Relaxed), 0);

    let released = db
        .sea_internal()
        .execute_raw(Statement::from_sql_and_values(
            db.backend(),
            ctx.store.lease_release(),
            [ctx.partition_id.into(), "holder".into()],
        ))
        .await?;
    assert_eq!(released.rows_affected(), 1);
    let pass = strategy.process(ctx, 1).await?;
    assert!(
        matches!(pass, Pass::Processed(ProcessResult { count: 1, .. })),
        "{pass:?}"
    );
    assert_eq!(count.0.load(Ordering::Relaxed), 1);
    Ok(())
}

#[cfg(feature = "pg")]
#[tokio::test]
async fn postgres_reports_contention_for_row_locks_and_leases() -> anyhow::Result<()> {
    let server = common::bring_up_postgres().await?;
    check_partition_contention(&server.url).await
}

#[cfg(feature = "mysql")]
#[tokio::test]
async fn mysql_reports_contention_for_row_locks_and_leases() -> anyhow::Result<()> {
    let server = common::bring_up_mysql().await?;
    check_partition_contention(&server.url).await
}
