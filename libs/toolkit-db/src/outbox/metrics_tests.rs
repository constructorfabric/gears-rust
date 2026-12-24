#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed database setup or assertion is a test failure"
)]
//! The outbox's metrics end to end, read back through an in-memory exporter.
//!
//! Every check runs on `SQLite` (feature `sqlite`), and on `PostgreSQL` and
//! `MySQL` (features `pg` or `mysql`, and `integration`, each in a container).

#[cfg(all(feature = "integration", any(feature = "pg", feature = "mysql")))]
use super::test_common as common;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};
use sea_orm::{ConnectionTrait, DatabaseExecutor, DbBackend, FromQueryResult, Statement};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use toolkit_taskward::{Directive, WorkerAction as _, WorkerBuilder, WorkerListener};

use super::metrics::names::{
    BATCH_SIZE, DEAD_LETTERED, DEAD_LETTERS, DELIVERY_LAG, ENQUEUED, HANDLED, HANDLER_DURATION,
    LAG_UNSTAMPED, LEASE_LOST, OLDEST_DEAD_LETTER_AGE, OLDEST_PENDING_AGE, OLDEST_RETRY_AGE,
    PENDING, RETRYING_PARTITIONS, SEQUENCING_LAG, VACUUMED, WORKER_ERRORS,
};
use super::metrics::{GaugeSampler, Worker};
use super::prioritizer::SharedPrioritizer;
use super::statements::{GAUGE_COUNT_CAP, OutboxStatements};
use super::store::OutboxStore;
use super::strategy::{
    LeasedStrategy, PassOutcome, ProcessContext, ProcessResult, ProcessingStrategy as _,
};
use super::tables::OutboxTables;
use super::types::{OutboxConfig, OutboxError};
#[cfg(feature = "sqlite")]
use super::workers::processor::{PartitionProcessor, ProcessorReport};
use super::workers::reconciler::reconcile_dirty;
use super::workers::sequencer::{Sequencer, SequencerReport};
use super::workers::vacuum::{CollectableTraces, VacuumReport, VacuumTask};
use super::{
    Batch, HandlerResult, LeaseConfig, LeasedHandler, LeasedMessageHandler, MessageResult, Outbox,
    OutboxHandle, OutboxMessage, Partitions, Record, Records, TransactionalHandler,
    TransactionalMessageHandler, Wake, WorkerTuning, in_transaction, outbox_migrations,
    outbox_migrations_with_prefix,
};
use crate::Db;
use crate::migration_runner::run_migrations_for_testing;

const GAUGES: [&str; 6] = [
    PENDING,
    OLDEST_PENDING_AGE,
    DEAD_LETTERS,
    OLDEST_DEAD_LETTER_AGE,
    RETRYING_PARTITIONS,
    OLDEST_RETRY_AGE,
];

const PREFIX: &str = "toolkit_outbox";

/// Hang guard for joining a worker the test has cancelled: a stopped worker
/// returns within its stop grace, so reaching this bound is a bug.
const JOIN_BOUND: Duration = Duration::from_secs(10);

/// Deadline of a wait for the passes a worker runs after a failure: far above
/// the first few waits of its backoff, so a worker that runs its failed pass
/// again gets there, and one that waits for a wake that never comes does not.
const BOUND: Duration = Duration::from_secs(40);

// ======================================================================
// Reading the metrics back
// ======================================================================

/// A meter provider whose exports land in memory. It collects only when
/// [`Recorder::read`] asks: its reader's timer never fires within a test,
/// whatever `OTEL_METRIC_EXPORT_INTERVAL` says.
struct Recorder {
    provider: std::sync::Arc<SdkMeterProvider>,
    exporter: InMemoryMetricExporter,
}

impl Recorder {
    fn new() -> Self {
        let exporter = InMemoryMetricExporter::default();
        let reader = PeriodicReader::builder(exporter.clone())
            .with_interval(Duration::from_hours(365 * 24))
            .build();
        let provider = SdkMeterProvider::builder().with_reader(reader).build();
        Self {
            provider: std::sync::Arc::new(provider),
            exporter,
        }
    }

    fn provider(&self) -> Arc<dyn opentelemetry::metrics::MeterProvider + Send + Sync> {
        self.provider.clone()
    }

    /// Everything recorded so far, as one export.
    fn read(&self) -> Snapshot {
        self.exporter.reset();
        self.provider.force_flush().unwrap();
        Snapshot::of(&self.exporter.get_finished_metrics().unwrap())
    }

    /// Read until `ready` holds, or fail after `within`.
    async fn wait_for(&self, within: Duration, ready: impl Fn(&Snapshot) -> bool) -> Snapshot {
        let deadline = Instant::now() + within;
        loop {
            let snapshot = self.read();
            if ready(&snapshot) {
                return snapshot;
            }
            assert!(
                Instant::now() < deadline,
                "metrics did not reach the expected state within {within:?}: {snapshot:#?}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Point {
    Count(u64),
    Value(f64),
    Histogram { count: u64, sum: f64, max: f64 },
}

type Attributes = Vec<(String, String)>;

/// One export, by metric name and exact attribute set.
#[derive(Debug)]
struct Snapshot(BTreeMap<(String, Attributes), Point>);

impl Snapshot {
    fn of(batches: &[ResourceMetrics]) -> Self {
        let mut points = BTreeMap::new();
        let key = |name: &str, attrs: &mut dyn Iterator<Item = &opentelemetry::KeyValue>| {
            let mut attrs: Attributes = attrs
                .map(|kv| (kv.key.as_str().to_owned(), kv.value.to_string()))
                .collect();
            attrs.sort();
            (name.to_owned(), attrs)
        };
        for metric in batches
            .iter()
            .flat_map(ResourceMetrics::scope_metrics)
            .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
        {
            let name = metric.name();
            match metric.data() {
                AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                    for dp in sum.data_points() {
                        points.insert(key(name, &mut dp.attributes()), Point::Count(dp.value()));
                    }
                }
                AggregatedMetrics::U64(MetricData::Gauge(gauge)) => {
                    for dp in gauge.data_points() {
                        points.insert(key(name, &mut dp.attributes()), Point::Count(dp.value()));
                    }
                }
                AggregatedMetrics::F64(MetricData::Gauge(gauge)) => {
                    for dp in gauge.data_points() {
                        points.insert(key(name, &mut dp.attributes()), Point::Value(dp.value()));
                    }
                }
                AggregatedMetrics::F64(MetricData::Histogram(hist)) => {
                    for dp in hist.data_points() {
                        points.insert(
                            key(name, &mut dp.attributes()),
                            Point::Histogram {
                                count: dp.count(),
                                sum: dp.sum(),
                                max: dp.max().unwrap_or(0.0),
                            },
                        );
                    }
                }
                AggregatedMetrics::U64(MetricData::Histogram(hist)) => {
                    for dp in hist.data_points() {
                        #[allow(clippy::cast_precision_loss, reason = "small test values")]
                        let point = Point::Histogram {
                            count: dp.count(),
                            sum: dp.sum() as f64,
                            max: dp.max().unwrap_or(0) as f64,
                        };
                        points.insert(key(name, &mut dp.attributes()), point);
                    }
                }
                other => panic!("unexpected aggregation for {name}: {other:?}"),
            }
        }
        Self(points)
    }

    fn point(&self, name: &str, attrs: &[(&str, &str)]) -> Option<Point> {
        let mut attrs: Attributes = attrs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        attrs.sort();
        self.0.get(&(name.to_owned(), attrs)).copied()
    }

    /// A counter or count gauge; a missing series reads as zero.
    fn count(&self, name: &str, attrs: &[(&str, &str)]) -> u64 {
        match self.point(name, attrs) {
            None => 0,
            Some(Point::Count(n)) => n,
            Some(other) => panic!("{name} is not a count: {other:?}"),
        }
    }

    /// An age gauge; `None` when it has no series.
    fn age(&self, name: &str, attrs: &[(&str, &str)]) -> Option<f64> {
        match self.point(name, attrs) {
            None => None,
            Some(Point::Value(v)) => Some(v),
            Some(other) => panic!("{name} is not an age: {other:?}"),
        }
    }

    /// A histogram's `(count, sum, max)`; zeros when it has no series.
    fn histogram(&self, name: &str, attrs: &[(&str, &str)]) -> (u64, f64, f64) {
        match self.point(name, attrs) {
            None => (0, 0.0, 0.0),
            Some(Point::Histogram { count, sum, max }) => (count, sum, max),
            Some(other) => panic!("{name} is not a histogram: {other:?}"),
        }
    }

    /// The delivery lags of a queue, whichever clock they start from.
    fn delivered(&self, queue: &[(&'static str, &str); 2]) -> (u64, f64, f64) {
        ["commit", "row"]
            .map(|clock| self.histogram(DELIVERY_LAG, &[queue[0], queue[1], ("clock", clock)]))
            .into_iter()
            .fold((0, 0.0, 0.0), |(count, sum, max), (n, lag, slowest)| {
                (count + n, sum + lag, f64::max(max, slowest))
            })
    }

    fn has(&self, name: &str) -> bool {
        self.0.keys().any(|(n, _)| n == name)
    }

    /// Every attribute key any outbox series carries.
    fn attribute_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self
            .0
            .keys()
            .filter(|(name, _)| name.starts_with("toolkit.outbox."))
            .flat_map(|(_, attrs)| attrs.iter().map(|(k, _)| k.clone()))
            .collect();
        keys.sort();
        keys.dedup();
        keys
    }
}

fn q<'a>(outbox: &'a str, queue: &'a str) -> [(&'static str, &'a str); 2] {
    [("outbox", outbox), ("queue", queue)]
}

fn with<'a>(
    outbox: &'a str,
    queue: &'a str,
    key: &'static str,
    value: &'a str,
) -> [(&'static str, &'a str); 3] {
    [("outbox", outbox), ("queue", queue), (key, value)]
}

// ======================================================================
// Databases and pipelines
// ======================================================================

/// A migrated database, and the server that holds it when there is one.
struct TestDb {
    db: Db,
    url: String,
    opts: crate::ConnectOpts,
    /// The next explicit id of a row inserted by hand: `MySQL`'s outbox ids
    /// come from reservation tables, not from the columns.
    next_id: AtomicI64,
    #[cfg(all(feature = "integration", any(feature = "pg", feature = "mysql")))]
    _server: Option<common::DbUnderTest>,
}

/// Every SQL statement a connection ran.
type Log = Arc<Mutex<Vec<String>>>;

impl TestDb {
    fn backend(&self) -> DbBackend {
        self.db.backend()
    }

    async fn exec(&self, sql: &str) {
        self.db
            .sea_internal()
            .execute_raw(Statement::from_string(self.backend(), sql.to_owned()))
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    async fn migrate(&self, prefix: &str) {
        let migrations = if prefix == PREFIX {
            outbox_migrations()
        } else {
            outbox_migrations_with_prefix(prefix).unwrap()
        };
        run_migrations_for_testing(&self.db, migrations)
            .await
            .unwrap();
    }

    /// A second connection to the same database that logs every statement.
    async fn logged_connection(&self) -> (Db, Log) {
        let log = Log::default();
        let sink = Arc::clone(&log);
        let db =
            crate::connect_db_with_metric_callback(&self.url, self.opts.clone(), move |info| {
                sink.lock().unwrap().push(info.statement.sql.clone());
            })
            .await
            .unwrap();
        (db, log)
    }

    /// The database's clock, `secs` seconds ago, as SQL.
    fn ago(&self, secs: u32) -> String {
        match self.backend() {
            DbBackend::Postgres => format!("now() - INTERVAL '{secs} seconds'"),
            DbBackend::MySql => format!("NOW(6) - INTERVAL {secs} SECOND"),
            _ => format!("datetime('now', '-{secs} seconds')"),
        }
    }

    /// The database's clock, `secs` seconds ahead, as SQL.
    fn ahead(&self, secs: u32) -> String {
        match self.backend() {
            DbBackend::Postgres => format!("now() + INTERVAL '{secs} seconds'"),
            DbBackend::MySql => format!("NOW(6) + INTERVAL {secs} SECOND"),
            _ => format!("datetime('now', '+{secs} seconds')"),
        }
    }

    fn payload(&self) -> &'static str {
        match self.backend() {
            DbBackend::Postgres => "'\\x00'::bytea",
            _ => "x'00'",
        }
    }

    /// A message body written `secs` ago; its id.
    async fn body(&self, secs: u32) -> i64 {
        let (payload, at) = (self.payload(), self.ago(secs));
        if self.backend() == DbBackend::MySql {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            self.exec(&format!(
                "INSERT INTO {PREFIX}_body (id, payload, payload_type, created_at) \
                 VALUES ({id}, {payload}, 't', {at})"
            ))
            .await;
            return id;
        }
        let sql = format!(
            "INSERT INTO {PREFIX}_body (payload, payload_type, created_at) \
             VALUES ({payload}, 't', {at}) RETURNING id"
        );
        let row = self
            .db
            .sea_internal()
            .query_one_raw(Statement::from_string(self.backend(), sql))
            .await
            .unwrap()
            .unwrap();
        row.try_get_by_index::<i64>(0).unwrap()
    }

    /// An unsequenced message of `partition_id`, written `secs` ago.
    async fn incoming(&self, partition_id: i64, secs: u32) {
        let body = self.body(secs).await;
        if self.backend() == DbBackend::MySql {
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            self.exec(&format!(
                "INSERT INTO {PREFIX}_incoming (id, partition_id, body_id) \
                 VALUES ({id}, {partition_id}, {body})"
            ))
            .await;
        } else {
            self.exec(&format!(
                "INSERT INTO {PREFIX}_incoming (partition_id, body_id) \
                 VALUES ({partition_id}, {body})"
            ))
            .await;
        }
    }

    /// Message `seq` of `partition_id`, written `written` seconds ago and
    /// sequenced `sequenced` seconds ago.
    async fn outgoing(&self, partition_id: i64, seq: i64, written: u32, sequenced: u32) {
        let body = self.body(written).await;
        self.exec(&format!(
            "INSERT INTO {PREFIX}_outgoing (partition_id, body_id, seq, sequenced_at) \
             VALUES ({partition_id}, {body}, {seq}, {})",
            self.ago(sequenced)
        ))
        .await;
    }

    /// A dead letter of `partition_id` in `status`, failed `secs` ago.
    async fn dead_letter(&self, partition_id: i64, seq: i64, status: &str, secs: u32) {
        self.exec(&format!(
            "INSERT INTO {PREFIX}_dead_letters \
             (partition_id, seq, payload, payload_type, created_at, failed_at, attempts, status) \
             VALUES ({partition_id}, {seq}, {}, 't', {}, {}, 0, '{status}')",
            self.payload(),
            self.ago(secs),
            self.ago(secs),
        ))
        .await;
    }
}

#[cfg(feature = "sqlite")]
async fn sqlite(name: &str) -> TestDb {
    // One connection: an in-memory database shared by name, as the other
    // outbox tests use it.
    sqlite_with_conns(name, 1).await
}

#[cfg(feature = "sqlite")]
async fn sqlite_with_conns(name: &str, max_conns: u32) -> TestDb {
    let opts = crate::ConnectOpts {
        max_conns: Some(max_conns),
        ..Default::default()
    };
    let url = format!("sqlite:file:metrics_{name}?mode=memory&cache=shared");
    let test = TestDb {
        db: crate::connect_db(&url, opts.clone()).await.unwrap(),
        url,
        opts,
        next_id: AtomicI64::new(1_000_000),
        #[cfg(all(feature = "integration", any(feature = "pg", feature = "mysql")))]
        _server: None,
    };
    test.migrate(PREFIX).await;
    test
}

#[cfg(all(feature = "integration", feature = "pg"))]
async fn postgres() -> TestDb {
    let server = common::bring_up_postgres().await.unwrap();
    let opts = crate::ConnectOpts::default();
    let test = TestDb {
        db: crate::connect_db(&server.url, opts.clone()).await.unwrap(),
        url: server.url.clone(),
        opts,
        next_id: AtomicI64::new(1_000_000),
        _server: Some(server),
    };
    test.migrate(PREFIX).await;
    test
}

#[cfg(all(feature = "integration", feature = "mysql"))]
async fn mysql() -> TestDb {
    let server = common::bring_up_mysql().await.unwrap();
    let opts = crate::ConnectOpts::default();
    // The port opens before the server takes logins.
    let deadline = Instant::now() + Duration::from_mins(2);
    let db = loop {
        match crate::connect_db(&server.url, opts.clone()).await {
            Ok(db) => break db,
            Err(error) => {
                assert!(
                    Instant::now() < deadline,
                    "MySQL did not take logins: {error}"
                );
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        }
    };
    let test = TestDb {
        db,
        url: server.url.clone(),
        opts,
        next_id: AtomicI64::new(1_000_000),
        _server: Some(server),
    };
    test.migrate(PREFIX).await;
    test
}

/// Processors move on the sequencer's notifications alone (their idle poll is
/// the default ten minutes), and a retry waits a minute, so a partition that
/// answers `retry` stays retrying, once, for the whole test.
fn processor_tuning() -> WorkerTuning {
    WorkerTuning::processor_default()
        .batch_size(10)
        .retry_base(Duration::from_mins(1))
        .retry_max(Duration::from_mins(1))
        .stop_grace(Duration::from_millis(200))
}

fn sequencer_tuning() -> WorkerTuning {
    WorkerTuning::sequencer_default().idle_interval(Duration::from_millis(50))
}

fn record<'a>(queue: &'a str, partition: u32, payload: &str) -> Record<'a> {
    Record::to(queue, partition)
        .payload(payload.as_bytes().to_vec(), "text/plain")
        .build()
        .unwrap()
}

/// Answers by payload: `reject` is dead-lettered, `retry` is retried, `steal`
/// loses its lease the first time, `stall` never returns, and anything else is
/// handled `ok`.
struct Script {
    db: Db,
    stolen: AtomicBool,
}

impl Script {
    fn new(db: &Db) -> Arc<Self> {
        Arc::new(Self {
            db: db.clone(),
            stolen: AtomicBool::new(false),
        })
    }

    /// Take the lease away and let it expire, so the ack that follows finds
    /// another holder and rolls back, and the next pass may take it again.
    async fn steal_lease(&self, partition_id: i64) {
        let backend = self.db.backend();
        let (expired, bind) = match backend {
            DbBackend::Postgres => ("now() - INTERVAL '1 hour'", "$1"),
            DbBackend::MySql => ("NOW(6) - INTERVAL 1 HOUR", "?"),
            _ => ("datetime('now', '-1 hour')", "$1"),
        };
        self.db
            .sea_internal()
            .execute_raw(Statement::from_sql_and_values(
                backend,
                format!(
                    "UPDATE {PREFIX}_processor SET locked_by = 'thief', \
                     locked_until = {expired} WHERE partition_id = {bind}"
                ),
                [partition_id.into()],
            ))
            .await
            .unwrap();
    }
}

struct Handler(Arc<Script>);

#[async_trait::async_trait]
impl LeasedMessageHandler for Handler {
    async fn handle(&self, msg: &OutboxMessage) -> MessageResult {
        match msg.payload.as_slice() {
            b"reject" => MessageResult::Reject("poison".to_owned()),
            b"retry" => MessageResult::Retry,
            b"steal" if !self.0.stolen.swap(true, Ordering::SeqCst) => {
                self.0.steal_lease(msg.partition_id).await;
                MessageResult::Ok
            }
            b"stall" => std::future::pending().await,
            _ => MessageResult::Ok,
        }
    }
}

/// A raw leased handler that, the first time, takes the lease away and
/// answers `Success` without acking a message (an ack with no progress, which
/// only releases the lease), and then acks every message.
struct Abandon(Arc<Script>);

#[async_trait::async_trait]
impl LeasedHandler for Abandon {
    async fn handle(&self, batch: &mut Batch<'_>) -> HandlerResult {
        if !self.0.stolen.swap(true, Ordering::SeqCst) {
            let partition_id = batch.next_msg().map(|msg| msg.partition_id);
            if let Some(partition_id) = partition_id {
                self.0.steal_lease(partition_id).await;
            }
            return HandlerResult::Success;
        }
        while batch.next_msg().is_some() {
            batch.ack();
        }
        HandlerResult::Success
    }
}

/// The transactional counterpart: `reject` and `retry` answer for the whole
/// batch, anything else is `ok`.
struct Ledger;

#[async_trait::async_trait]
impl TransactionalMessageHandler for Ledger {
    async fn handle(&self, _txn: &DatabaseExecutor<'_>, msg: &OutboxMessage) -> HandlerResult {
        match msg.payload.as_slice() {
            b"reject" => HandlerResult::Reject {
                reason: "poison".to_owned(),
            },
            b"retry" => HandlerResult::Retry {
                reason: "later".to_owned(),
            },
            _ => HandlerResult::Success,
        }
    }
}

async fn start(
    db: &TestDb,
    recorder: &Recorder,
    prefix: &str,
    queue: &str,
    partitions: u16,
    gauge_interval: Duration,
) -> OutboxHandle {
    let builder = Outbox::builder(db.db.clone());
    let builder = if prefix == PREFIX {
        builder
    } else {
        builder.table_prefix(prefix).unwrap()
    };
    let handle = builder
        .meter_provider(recorder.provider())
        .gauge_interval(gauge_interval)
        .processor_tuning(processor_tuning())
        .sequencer_tuning(sequencer_tuning())
        .queue(queue, Partitions::of(partitions))
        .leased(Handler(Script::new(&db.db)))
        .start()
        .await
        .unwrap();
    // A row no wake is sent for stays put from here until the reconciler's
    // next pass, a minute away.
    handle.first_reconcile_pass().await;
    // A first collection asks the sampler for its initial sample.
    recorder.read();
    handle
}

// ======================================================================
// The checks, each run on every backend
// ======================================================================

/// Enqueue, handle, retry, reject, dead-letter and lose a lease, then read
/// every counter, the lag histograms and every gauge.
async fn every_metric(db: TestDb) {
    let recorder = Recorder::new();
    let handle = start(
        &db,
        &recorder,
        PREFIX,
        "orders",
        8,
        Duration::from_millis(100),
    )
    .await;
    let outbox = Arc::clone(handle.outbox());
    let conn = db.db.conn().unwrap();
    let enqueue = |partition, payload| {
        let outbox = Arc::clone(&outbox);
        let conn = &conn;
        async move {
            outbox
                .enqueue(conn, record("orders", partition, payload))
                .await
                .unwrap()
        }
    };

    // Partition 0: three messages, one unit of work, one wake.
    let mut wake = Wake::empty();
    for payload in ["ok-1", "ok-2", "ok-3"] {
        wake += enqueue(0, payload).await;
    }
    wake.fire();
    // Partition 1: a message the handler rejects.
    enqueue(1, "reject").await.fire();
    // Partition 2: a retry, with a message queued behind it.
    (enqueue(2, "retry").await + enqueue(2, "behind-the-retry").await).fire();
    // Partition 3: the lease is lost before the ack.
    enqueue(3, "steal").await.fire();
    // Partition 4: committed but never signalled, as an instance that crashed
    // before its wake leaves it. Discarded, so it is not counted as enqueued.
    enqueue(4, "parked").await.discard();

    let orders = q(PREFIX, "orders");
    let ok = with(PREFIX, "orders", "result", "ok");
    let retry = with(PREFIX, "orders", "result", "retry");
    let reject = with(PREFIX, "orders", "result", "reject");
    let incoming = with(PREFIX, "orders", "stage", "incoming");
    let outgoing = with(PREFIX, "orders", "stage", "outgoing");

    // The lost lease leaves the message for the next pass, which the next
    // message of its partition brings.
    recorder
        .wait_for(Duration::from_secs(20), |s| {
            s.count(LEASE_LOST, &orders) >= 1
        })
        .await;
    enqueue(3, "after-the-steal").await.fire();

    let s = recorder
        .wait_for(Duration::from_secs(20), |s| {
            s.count(HANDLED, &ok) >= 5
                && s.count(HANDLED, &retry) >= 2
                // Not between a retried call and its ack.
                && s.count(HANDLED, &retry) == 2 * s.histogram(HANDLER_DURATION, &retry).0
                && s.count(HANDLED, &reject) >= 1
                && s.count(LEASE_LOST, &orders) >= 1
                && s.count(DEAD_LETTERS, &orders) >= 1
                && s.count(RETRYING_PARTITIONS, &orders) >= 1
                // A sample taken after the last message was sequenced: the
                // gauges report the sample before the collection's.
                && s.count(PENDING, &incoming) == 1
                && s.count(PENDING, &outgoing) == 2
                && [
                    s.age(OLDEST_PENDING_AGE, &incoming),
                    s.age(OLDEST_PENDING_AGE, &outgoing),
                    s.age(OLDEST_DEAD_LETTER_AGE, &orders),
                    s.age(OLDEST_RETRY_AGE, &orders),
                ]
                .iter()
                .all(|age| age.is_some_and(|age| age >= 1.0))
        })
        .await;

    // Counters.
    assert_eq!(
        s.count(ENQUEUED, &orders),
        8,
        "the discarded wake is not counted"
    );
    assert_eq!(
        s.count(HANDLED, &ok),
        5,
        "three, the one whose lease was lost, and the one after it"
    );
    assert_eq!(
        s.histogram(HANDLER_DURATION, &retry).0,
        1,
        "no wakeup ends the wait after a retry"
    );
    assert_eq!(
        s.count(HANDLED, &retry),
        2,
        "the retried call held two messages"
    );
    assert_eq!(s.count(HANDLED, &reject), 1);
    assert_eq!(s.count(DEAD_LETTERED, &orders), 1);
    assert_eq!(s.count(LEASE_LOST, &orders), 1);

    // Histograms.
    let (delivered, _, slowest) = s.delivered(&orders);
    assert_eq!(delivered, 5, "one delivery lag per message handled ok");
    // Far above any real delay: only a wrong clock gives such a value.
    assert!(slowest < 3600.0, "delivery lag {slowest}s");
    let (sequenced, _, _) = s.histogram(SEQUENCING_LAG, &orders);
    assert_eq!(
        sequenced + s.count(LAG_UNSTAMPED, &with(PREFIX, "orders", "lag", "sequencing")),
        8,
        "each sequenced message has either a stamp or an explicit fallback"
    );
    // A processor can ack between the sequencer's DB commit and its local
    // stamp remap. This is a legitimate delivery fallback even in one process.
    assert_eq!(
        s.count(LAG_UNSTAMPED, &with(PREFIX, "orders", "lag", "delivery")),
        s.histogram(DELIVERY_LAG, &with(PREFIX, "orders", "clock", "row"))
            .0,
        "a lag from the row's clock is a counted miss, and only that"
    );
    assert!(s.histogram(HANDLER_DURATION, &ok).0 >= 3);
    assert_eq!(
        s.histogram(HANDLER_DURATION, &reject).0,
        0,
        "the call that rejected one message answered ok for the batch"
    );
    assert!(
        s.histogram(BATCH_SIZE, &orders).0 >= 5,
        "one batch per handler call"
    );

    // Gauges.
    assert_eq!(s.count(PENDING, &incoming), 1, "the unsignalled message");
    assert_eq!(
        s.count(PENDING, &outgoing),
        2,
        "the retry and the one behind it"
    );
    assert_eq!(s.count(DEAD_LETTERS, &orders), 1);
    assert_eq!(s.count(RETRYING_PARTITIONS, &orders), 1);

    // Closed label sets only: no partition, message or payload attribute.
    for key in s.attribute_keys() {
        assert!(
            [
                "outbox", "queue", "result", "stage", "worker", "lag", "clock"
            ]
            .contains(&key.as_str()),
            "unexpected attribute {key}: {s:#?}"
        );
    }

    // A failing sample counts against the sampler.
    let dead_letters = format!("{PREFIX}_dead_letters");
    db.exec(&format!(
        "ALTER TABLE {dead_letters} RENAME TO {dead_letters}_away"
    ))
    .await;
    let sampler = [("outbox", PREFIX), ("worker", "sampler")];
    let s = recorder
        .wait_for(Duration::from_secs(10), |s| {
            s.count(WORKER_ERRORS, &sampler) >= 1
        })
        .await;
    db.exec(&format!(
        "ALTER TABLE {dead_letters}_away RENAME TO {dead_letters}"
    ))
    .await;
    assert_eq!(
        s.count(
            WORKER_ERRORS,
            &[("outbox", PREFIX), ("worker", "processor")]
        ),
        0
    );

    handle.stop().await;
}

/// The same through a transactional handler, whose ack commits with the
/// handler's own writes.
async fn transactional_results(db: TestDb) {
    let recorder = Recorder::new();
    let handle = Outbox::builder(db.db.clone())
        .meter_provider(recorder.provider())
        .gauge_interval(Duration::from_millis(100))
        .processor_tuning(processor_tuning())
        .sequencer_tuning(sequencer_tuning())
        .queue("ledger", Partitions::of(4))
        .transactional(Ledger)
        .start()
        .await
        .unwrap();
    // The reconciler's first pass must not sequence half a batch.
    handle.first_reconcile_pass().await;
    recorder.read();
    let outbox = Arc::clone(handle.outbox());
    let conn = db.db.conn().unwrap();
    let enqueue = |partition, payload| {
        let outbox = Arc::clone(&outbox);
        let conn = &conn;
        async move {
            outbox
                .enqueue(conn, record("ledger", partition, payload))
                .await
                .unwrap()
        }
    };
    (enqueue(0, "ok-1").await + enqueue(0, "ok-2").await).fire();
    enqueue(1, "reject").await.fire();
    enqueue(2, "retry").await.fire();

    let ledger = q(PREFIX, "ledger");
    let ok = with(PREFIX, "ledger", "result", "ok");
    let retry = with(PREFIX, "ledger", "result", "retry");
    let reject = with(PREFIX, "ledger", "result", "reject");
    let s = recorder
        .wait_for(Duration::from_secs(20), |s| {
            s.count(HANDLED, &ok) >= 2
                && s.count(HANDLED, &reject) >= 1
                && s.count(HANDLED, &retry) >= 1
                && s.count(HANDLED, &retry) == s.histogram(HANDLER_DURATION, &retry).0
                && s.count(DEAD_LETTERS, &ledger) >= 1
                && s.count(RETRYING_PARTITIONS, &ledger) >= 1
                // Not between a call's duration and its batch size.
                && s.histogram(BATCH_SIZE, &ledger).0
                    == [&ok, &retry, &reject]
                        .iter()
                        .map(|result| s.histogram(HANDLER_DURATION, *result).0)
                        .sum::<u64>()
        })
        .await;
    assert_eq!(s.count(ENQUEUED, &ledger), 4);
    assert_eq!(s.count(HANDLED, &ok), 2);
    assert_eq!(s.count(HANDLED, &reject), 1);
    assert_eq!(s.count(HANDLED, &retry), 1);
    assert_eq!(s.count(DEAD_LETTERED, &ledger), 1);
    assert_eq!(s.delivered(&ledger).0, 2);
    assert_eq!(
        s.histogram(HANDLER_DURATION, &reject).0,
        1,
        "a transactional call answers for its batch"
    );
    assert_eq!(s.count(DEAD_LETTERS, &ledger), 1);
    assert_eq!(s.count(RETRYING_PARTITIONS, &ledger), 1);
    assert_eq!(s.count(LEASE_LOST, &ledger), 0);
    // One call of two messages (partition 0) and two calls of one.
    let (batches, messages, largest) = s.histogram(BATCH_SIZE, &ledger);
    assert_eq!(batches, 3, "one batch size per handler call");
    assert!(
        (largest - 2.0).abs() < f64::EPSILON,
        "largest batch {largest}"
    );
    assert!(
        (messages - 4.0).abs() < f64::EPSILON,
        "{messages} messages in {batches} calls"
    );
    handle.stop().await;
}

/// An ack with no progress that finds another lease holder is a lost lease,
/// as an ack that moves the cursor is: counted once, and the message is
/// handled by the next pass.
async fn no_progress_after_a_takeover(db: TestDb) {
    let recorder = Recorder::new();
    let handle = Outbox::builder(db.db.clone())
        .meter_provider(recorder.provider())
        .gauge_interval(Duration::ZERO)
        .processor_tuning(processor_tuning())
        .sequencer_tuning(sequencer_tuning())
        .queue("abandon", Partitions::of(1))
        .leased(Abandon(Script::new(&db.db)))
        .start()
        .await
        .unwrap();
    handle.first_reconcile_pass().await;
    recorder.read();
    let outbox = Arc::clone(handle.outbox());
    let conn = db.db.conn().unwrap();

    outbox
        .enqueue(&conn, record("abandon", 0, "first"))
        .await
        .unwrap()
        .fire();
    let queue = q(PREFIX, "abandon");
    recorder
        .wait_for(Duration::from_secs(10), |s| {
            s.count(LEASE_LOST, &queue) >= 1
        })
        .await;

    // The next message brings the next pass, which takes the expired lease.
    outbox
        .enqueue(&conn, record("abandon", 0, "second"))
        .await
        .unwrap()
        .fire();
    let ok = with(PREFIX, "abandon", "result", "ok");
    let s = recorder
        .wait_for(Duration::from_secs(10), |s| s.count(HANDLED, &ok) >= 2)
        .await;
    assert_eq!(s.count(LEASE_LOST, &queue), 1);
    assert_eq!(s.count(HANDLED, &ok), 2);
    handle.stop().await;
}

/// A handler that never returns: the age of the oldest pending message grows
/// while every counter stands still.
async fn stalled_handler(db: TestDb) {
    let recorder = Recorder::new();
    let handle = start(
        &db,
        &recorder,
        PREFIX,
        "stuck",
        1,
        Duration::from_millis(100),
    )
    .await;
    let conn = db.db.conn().unwrap();
    handle
        .outbox()
        .enqueue(&conn, record("stuck", 0, "stall"))
        .await
        .unwrap()
        .fire();

    let stuck = q(PREFIX, "stuck");
    let outgoing = with(PREFIX, "stuck", "stage", "outgoing");
    let first = recorder
        .wait_for(Duration::from_secs(10), |s| {
            s.count(PENDING, &outgoing) == 1 && s.age(OLDEST_PENDING_AGE, &outgoing).is_some()
        })
        .await;
    let age = |s: &Snapshot| s.age(OLDEST_PENDING_AGE, &outgoing);
    let first_age = age(&first).unwrap();
    // The handler stays stuck for the next two and a half seconds; a
    // collection reports the sample taken after the one before it.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let later = recorder
        .wait_for(Duration::from_secs(10), |s| {
            age(s).is_some_and(|later| later >= first_age + 2.0)
        })
        .await;
    assert_eq!(later.count(PENDING, &outgoing), 1);
    for s in [&first, &later] {
        assert_eq!(s.count(ENQUEUED, &stuck), 1);
        for result in ["ok", "retry", "reject"] {
            assert_eq!(
                s.count(HANDLED, &with(PREFIX, "stuck", "result", result)),
                0
            );
        }
        assert_eq!(s.delivered(&stuck).0, 0);
        assert_eq!(s.count(DEAD_LETTERED, &stuck), 0);
    }

    handle.stop().await;
}

/// Two outboxes, under two prefixes, with a queue of the same name.
async fn two_outboxes(db: TestDb) {
    const OTHER: &str = "other_outbox";
    db.migrate(OTHER).await;
    let recorder = Recorder::new();
    let first = start(
        &db,
        &recorder,
        PREFIX,
        "events",
        1,
        Duration::from_millis(100),
    )
    .await;
    let second = start(
        &db,
        &recorder,
        OTHER,
        "events",
        1,
        Duration::from_millis(100),
    )
    .await;
    let conn = db.db.conn().unwrap();
    first
        .outbox()
        .enqueue(&conn, record("events", 0, "a"))
        .await
        .unwrap()
        .fire();
    for payload in ["b", "c"] {
        second
            .outbox()
            .enqueue(&conn, record("events", 0, payload))
            .await
            .unwrap()
            .fire();
    }

    // A gauge reports the sample taken after the previous collection, so the
    // gauges are waited for along with the counters.
    let s = recorder
        .wait_for(Duration::from_secs(20), |s| {
            s.count(HANDLED, &with(PREFIX, "events", "result", "ok")) == 1
                && s.count(HANDLED, &with(OTHER, "events", "result", "ok")) == 2
                && [PREFIX, OTHER].iter().all(|outbox| {
                    s.point(PENDING, &with(outbox, "events", "stage", "incoming"))
                        .is_some()
                })
        })
        .await;
    assert_eq!(s.count(ENQUEUED, &q(PREFIX, "events")), 1);
    assert_eq!(s.count(ENQUEUED, &q(OTHER, "events")), 2);
    assert_eq!(s.delivered(&q(PREFIX, "events")).0, 1);
    assert_eq!(s.delivered(&q(OTHER, "events")).0, 2);
    for outbox in [PREFIX, OTHER] {
        assert!(
            s.point(PENDING, &with(outbox, "events", "stage", "incoming"))
                .is_some(),
            "{outbox} has its own gauge series: {s:#?}"
        );
    }

    first.stop().await;
    second.stop().await;
}

/// `1..=rows` as `nums.n`, for a `FROM` clause: a cross join of digits, as
/// `MySQL` recurses only a thousand times.
fn numbers(rows: i64) -> String {
    let digits = (0..10)
        .map(|d| format!("SELECT {d} AS x"))
        .collect::<Vec<_>>()
        .join(" UNION ALL ");
    let d = format!("({digits})");
    format!(
        "(SELECT a.x + 10 * b.x + 100 * c.x + 1000 * e.x + 10000 * f.x + 1 AS n \
         FROM {d} a CROSS JOIN {d} b CROSS JOIN {d} c CROSS JOIN {d} e CROSS JOIN {d} f) nums \
         WHERE nums.n <= {rows}"
    )
}

/// An outbox that is never started, for the sampler alone.
async fn sampled_outbox(db: &TestDb, recorder: &Recorder, queues: &[(&str, u16)]) -> Arc<Outbox> {
    let outbox = Arc::new(Outbox::new_with_provider(
        OutboxConfig::default(),
        db.backend(),
        &recorder.provider(),
    ));
    for &(queue, partitions) in queues {
        outbox
            .register_queue(&db.db, queue, partitions)
            .await
            .unwrap();
    }
    outbox
}

/// The sampler over a backlog larger than the cap: the incoming and
/// dead-letter counts report the cap, the outgoing count is exact, the age
/// queries probe an index, and no plan reads the backlog. The time of one
/// sample is printed, not checked: it depends on the machine.
async fn backlog_beyond_the_cap(db: TestDb) {
    // `idle` has no rows: its gauges must not read the backlog of `bulk`.
    // Many partitions, the backlog in two of them: the statistics then show
    // few rows per partition on average, which is what tempts a planner to
    // walk the message table first and look the partitions up.
    const PARTITIONS: u16 = 64;
    let recorder = Recorder::new();
    let outbox = sampled_outbox(
        &db,
        &recorder,
        &[("bulk", PARTITIONS), ("idle", PARTITIONS)],
    )
    .await;
    let [first, second, ..] = outbox.partition_ids_for_queue("bulk")[..] else {
        panic!("{PARTITIONS} partitions");
    };

    let rows = GAUGE_COUNT_CAP * 3;
    let payload = db.payload();
    let mysql = db.backend() == DbBackend::MySql;
    let (id, id_value) = if mysql { ("id, ", "n, ") } else { ("", "") };
    db.exec(&format!(
        "INSERT INTO {PREFIX}_body ({id}payload, payload_type) \
         SELECT {id_value}{payload}, 'bulk' FROM {}",
        numbers(rows)
    ))
    .await;
    // Partition one has the backlog in incoming and in the dead letters; the
    // second one in outgoing, sequences 1 to `rows`, its cursor still at 0.
    let id_value = if mysql { "id, " } else { "" };
    db.exec(&format!(
        "INSERT INTO {PREFIX}_incoming ({id}partition_id, body_id) \
         SELECT {id_value}{first}, id FROM {PREFIX}_body"
    ))
    .await;
    db.exec(&format!(
        "INSERT INTO {PREFIX}_outgoing (partition_id, body_id, seq) \
         SELECT {second}, id, id FROM {PREFIX}_body"
    ))
    .await;
    db.exec(&format!(
        "UPDATE {PREFIX}_partitions SET sequence = {rows} WHERE id = {second}"
    ))
    .await;
    db.exec(&format!(
        "INSERT INTO {PREFIX}_dead_letters \
         (partition_id, seq, payload, payload_type, created_at, attempts) \
         SELECT {first}, id, payload, payload_type, created_at, 0 FROM {PREFIX}_body"
    ))
    .await;

    let statements = OutboxStatements::new(db.backend(), &OutboxTables::default());
    // Each gauge reads the partitions' own index entries: a probe per
    // partition for an age, at most the cap for a count. No plan walks the
    // backlog, for the queue that has it or for the idle one next to it
    // (statistics that see one partition holding every row are what lead a
    // planner to a scan, or to an index that does not start with the
    // partition). So each database first takes the statistics of these rows.
    if mysql {
        db.exec(&format!(
            "ANALYZE TABLE {PREFIX}_body, {PREFIX}_incoming, {PREFIX}_outgoing, \
             {PREFIX}_dead_letters, {PREFIX}_partitions, {PREFIX}_processor"
        ))
        .await;
    } else {
        db.exec("ANALYZE").await;
    }
    let gauges = statements.gauges();
    let cap_rows = u64::try_from(GAUGE_COUNT_CAP).unwrap();
    for queue in ["bulk", "idle"] {
        for (gauge, sql, binds) in [
            ("incoming count", gauges.incoming_count(), 1),
            ("incoming age", gauges.incoming_oldest(), 1),
            ("outgoing count", gauges.outgoing_count(), 1),
            ("outgoing age", gauges.outgoing_oldest(), 1),
            ("dead-letter count", gauges.dead_letter_count(), 1),
            ("dead-letter age", gauges.dead_letter_oldest(), 2),
            ("retrying count", gauges.retrying_count(), 1),
            ("retrying age", gauges.retrying_oldest(), 1),
        ] {
            let plan = explain(&db, sql, queue, binds).await;
            // A few rows per partition (a dead-letter age reads one per
            // partition and status), far below the 30,000 of the backlog.
            let bound = if queue == "bulk" && gauge.ends_with("count") {
                cap_rows
            } else {
                4 * u64::from(PARTITIONS)
            };
            assert!(
                !reads_the_backlog(db.backend(), &plan, bound),
                "the {gauge} gauge of {queue} reads the backlog:\n{}",
                plan.join("\n")
            );
        }
    }

    let mut sampler =
        GaugeSampler::new(Arc::clone(&outbox), db.db.clone(), Duration::from_secs(30));
    let started = Instant::now();
    let report = sampler.sample().await;
    let took = started.elapsed();
    eprintln!(
        "one sample over {rows} rows per table took {:.1} ms",
        took.as_secs_f64() * 1e3
    );
    assert_eq!((report.sampled, report.failed), (2, 0));

    let s = recorder.read();
    let cap = u64::try_from(GAUGE_COUNT_CAP).unwrap();
    assert_eq!(
        s.count(PENDING, &with(PREFIX, "bulk", "stage", "incoming")),
        cap
    );
    assert_eq!(
        s.count(PENDING, &with(PREFIX, "bulk", "stage", "outgoing")),
        u64::try_from(rows).unwrap(),
        "the outgoing count is exact"
    );
    assert_eq!(s.count(DEAD_LETTERS, &q(PREFIX, "bulk")), cap);
    assert_eq!(s.count(RETRYING_PARTITIONS, &q(PREFIX, "bulk")), 0);
    for age in [
        s.age(
            OLDEST_PENDING_AGE,
            &with(PREFIX, "bulk", "stage", "incoming"),
        ),
        s.age(
            OLDEST_PENDING_AGE,
            &with(PREFIX, "bulk", "stage", "outgoing"),
        ),
        s.age(OLDEST_DEAD_LETTER_AGE, &q(PREFIX, "bulk")),
    ] {
        assert!(age.is_some_and(|age| (0.0..60.0).contains(&age)), "{age:?}");
    }
    assert!(
        s.age(OLDEST_RETRY_AGE, &q(PREFIX, "bulk"))
            .is_some_and(|age| age.abs() < f64::EPSILON),
        "nothing retries"
    );
    // The idle queue counts none of the other queue's rows.
    for stage in ["incoming", "outgoing"] {
        let idle = with(PREFIX, "idle", "stage", stage);
        assert_eq!(s.count(PENDING, &idle), 0, "idle {stage}");
        assert!(
            s.age(OLDEST_PENDING_AGE, &idle)
                .is_some_and(|age| age.abs() < f64::EPSILON),
            "idle {stage} age"
        );
    }
    assert_eq!(s.count(DEAD_LETTERS, &q(PREFIX, "idle")), 0);

    // Closed history must cost no more than an empty queue, even though
    // MySQL and SQLite keep it in the non-partial dead-letter index. Check
    // both no open rows and a few of each open status among that history.
    db.exec(&format!(
        "UPDATE {PREFIX}_dead_letters SET status = \
         CASE WHEN seq % 2 = 0 THEN 'resolved' ELSE 'discarded' END"
    ))
    .await;
    for expected in [0, 2] {
        if expected == 2 {
            db.exec(&format!(
                "UPDATE {PREFIX}_dead_letters SET status = \
                 CASE WHEN seq = 1 THEN 'pending' ELSE 'reprocessing' END \
                 WHERE seq IN (1, 2)"
            ))
            .await;
        }
        let analyze = if mysql { "ANALYZE TABLE" } else { "ANALYZE" };
        db.exec(&format!("{analyze} {PREFIX}_dead_letters")).await;
        for queue in ["bulk", "idle"] {
            let plan = explain(&db, gauges.dead_letter_count(), queue, 1).await;
            assert!(
                !reads_the_backlog(db.backend(), &plan, 4 * u64::from(PARTITIONS)),
                "the dead-letter count of {queue} scans closed history:\n{}",
                plan.join("\n")
            );
        }
        assert_eq!(sampler.sample().await.sampled, 2);
        let s = recorder.read();
        assert_eq!(s.count(DEAD_LETTERS, &q(PREFIX, "bulk")), expected);
        assert_eq!(s.count(DEAD_LETTERS, &q(PREFIX, "idle")), 0);
    }
}

/// The plan of `sql`, with `binds` copies of `queue` bound, one line per
/// entry: run with `EXPLAIN ANALYZE` on `PostgreSQL` and `MySQL`, so each node
/// shows the rows it read; only planned on `SQLite`.
async fn explain(db: &TestDb, sql: &str, queue: &str, binds: usize) -> Vec<String> {
    let backend = db.backend();
    let (explain, column) = match backend {
        DbBackend::Postgres => ("EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF)", 0),
        DbBackend::MySql => ("EXPLAIN ANALYZE", 0),
        _ => ("EXPLAIN QUERY PLAN", 3),
    };
    db.db
        .sea_internal()
        .query_all_raw(Statement::from_sql_and_values(
            backend,
            format!("{explain} {sql}"),
            vec![sea_orm::Value::from(queue); binds],
        ))
        .await
        .unwrap()
        .iter()
        .flat_map(|row| {
            row.try_get_by_index::<String>(column)
                .unwrap()
                .lines()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// Whether a plan reads more than `bound` rows in one node across all its
/// loops, including rows filtered out on `PostgreSQL`. `SQLite`
/// reports no rows: there, a plan reads the backlog when it scans a message
/// table or searches one through an index other than its partition index. A
/// dead-letter search must also name the status: by partition alone it walks
/// the closed history.
fn reads_the_backlog(backend: DbBackend, plan: &[String], bound: u64) -> bool {
    let number = |text: &str| -> f64 {
        // Preserve fractional averages and scientific notation in actual rows.
        text.split([' ', ')'])
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or(0.0)
    };
    let mut loops = 1.0;
    let mut read = 0.0;
    #[allow(
        clippy::cast_precision_loss,
        reason = "these small test bounds fit exactly in f64"
    )]
    let bound = bound as f64;
    plan.iter().any(|line| {
        let line = line.trim().trim_start_matches("->").trim_start();
        if backend == DbBackend::Sqlite {
            let uses = |alias: &str, index: &str| {
                line.starts_with(&format!("SEARCH {alias} ")) && !line.contains(index)
            };
            return ["i", "d", "o", "b"].iter().any(|alias| {
                line == format!("SCAN {alias}") || line.starts_with(&format!("SCAN {alias} "))
            }) || uses("i", &format!("idx_{PREFIX}_incoming_partition"))
                || uses(
                    "d",
                    &format!("idx_{PREFIX}_dl_open (partition_id=? AND status=?"),
                );
        }
        if let Some((_, actual)) = line.split_once("(actual") {
            loops = actual.split_once("loops=").map_or(1.0, |(_, n)| number(n));
            // Start a new node's budget. Its following filter lines add to
            // this count, rather than each getting the full bound themselves.
            read = actual
                .split_once("rows=")
                .map_or(0.0, |(_, n)| number(n) * loops);
        }
        if let Some(removed) = line
            .strip_prefix("Rows Removed by Filter: ")
            .or_else(|| line.strip_prefix("Rows Removed by Join Filter: "))
        {
            read += number(removed) * loops;
        }
        read > bound
    })
}

#[test]
fn plan_row_budget_includes_every_loop() {
    for (backend, lines) in [
        (
            DbBackend::MySql,
            vec!["-> Covering index lookup (actual time=0.1..1 rows=1562.5 loops=64)"],
        ),
        (
            DbBackend::MySql,
            vec!["-> Covering index lookup (actual time=0.1..1 rows=1e+5 loops=1)"],
        ),
        (
            DbBackend::Postgres,
            vec![
                "Index Scan (actual rows=0 loops=64)",
                "Rows Removed by Filter: 1562",
            ],
        ),
    ] {
        let plan = lines.into_iter().map(str::to_owned).collect::<Vec<_>>();
        assert!(reads_the_backlog(backend, &plan, 10_000), "{plan:?}");
        assert!(!reads_the_backlog(backend, &plan, 100_000), "{plan:?}");
    }
}

#[test]
fn a_sqlite_dead_letter_search_must_constrain_the_status() {
    let reads = |constraint: &str| {
        let line = format!("SEARCH d USING COVERING INDEX idx_{PREFIX}_dl_open ({constraint})");
        reads_the_backlog(DbBackend::Sqlite, &[line], 10_000)
    };
    assert!(!reads("partition_id=? AND status=?"));
    assert!(reads("partition_id=?"), "walks the closed history");
}

#[test]
fn a_plan_node_shares_one_budget_for_returned_and_filtered_rows() {
    for (loops, rows) in [(1, 6000), (2, 3000)] {
        let plan = [
            format!("Index Scan (actual rows={rows} loops={loops})"),
            format!("Rows Removed by Filter: {rows}"),
        ];
        assert!(reads_the_backlog(DbBackend::Postgres, &plan, 10_000));
        assert!(!reads_the_backlog(DbBackend::Postgres, &plan, 12_000));
    }
    let separate_nodes = [
        "Index Scan (actual rows=6000 loops=1)".to_owned(),
        "Index Scan (actual rows=6000 loops=1)".to_owned(),
    ];
    assert!(!reads_the_backlog(
        DbBackend::Postgres,
        &separate_nodes,
        10_000
    ));
}

/// Each gauge over rows with known ages: the oldest row of the right stage,
/// timestamp and status, across partitions.
async fn exact_ages(db: TestDb) {
    let recorder = Recorder::new();
    let outbox = sampled_outbox(&db, &recorder, &[("aged", 2), ("later", 1)]).await;
    let [a, b] = outbox.partition_ids_for_queue("aged")[..] else {
        panic!("two partitions");
    };
    let [later] = outbox.partition_ids_for_queue("later")[..] else {
        panic!("one partition");
    };
    assert!(later > b, "the next queue's partition follows B");
    // Incoming: the first row of A is the oldest of the queue. B has none, and
    // the next partition's older row is another queue's.
    db.incoming(a, 300).await;
    db.incoming(a, 200).await;
    db.incoming(a, 100).await;
    db.incoming(later, 900).await;
    // Outgoing: A's next message was written long before it was sequenced.
    db.outgoing(a, 1, 500, 50).await;
    db.outgoing(a, 2, 30, 20).await;
    db.exec(&format!(
        "UPDATE {PREFIX}_partitions SET sequence = 2 WHERE id = {a}"
    ))
    .await;
    // Dead letters: two open ones, and an older closed one.
    db.dead_letter(a, 7, "pending", 400).await;
    db.dead_letter(b, 8, "reprocessing", 600).await;
    db.dead_letter(a, 9, "resolved", 1000).await;
    // A waits for a retry of its next message.
    db.exec(&format!(
        "UPDATE {PREFIX}_processor SET last_error = 'later' WHERE partition_id = {a}"
    ))
    .await;

    let mut sampler =
        GaugeSampler::new(Arc::clone(&outbox), db.db.clone(), Duration::from_secs(30));
    assert_eq!(sampler.sample().await.failed, 0);
    let s = recorder.read();
    let incoming = with(PREFIX, "aged", "stage", "incoming");
    let outgoing = with(PREFIX, "aged", "stage", "outgoing");
    let aged = q(PREFIX, "aged");
    let near = |age: Option<f64>, expected: f64, what: &str| {
        let age = age.unwrap_or_else(|| panic!("{what}: no series"));
        assert!(
            (age - expected).abs() <= 5.0,
            "{what}: {age}s, expected {expected}s"
        );
    };
    assert_eq!(s.count(PENDING, &incoming), 3);
    near(
        s.age(OLDEST_PENDING_AGE, &incoming),
        300.0,
        "oldest incoming",
    );
    near(
        s.age(
            OLDEST_PENDING_AGE,
            &with(PREFIX, "later", "stage", "incoming"),
        ),
        900.0,
        "the next queue's oldest incoming",
    );
    assert_eq!(s.count(PENDING, &outgoing), 2);
    near(
        s.age(OLDEST_PENDING_AGE, &outgoing),
        50.0,
        "oldest outgoing",
    );
    assert_eq!(s.count(DEAD_LETTERS, &aged), 2);
    near(
        s.age(OLDEST_DEAD_LETTER_AGE, &aged),
        600.0,
        "oldest dead letter",
    );
    assert_eq!(s.count(RETRYING_PARTITIONS, &aged), 1);
    near(s.age(OLDEST_RETRY_AGE, &aged), 50.0, "oldest retry");
}

/// Take passes until a collection reports the sample of one, and return a wait
/// after which that sample has certainly expired.
///
/// A sample lives for three times the longer of the interval and the period the
/// sampler measured, which is as long as the machine makes it: a slow pass
/// keeps the next one's sample longer. So the wait comes from the same period,
/// measured here from outside and never shorter than the sampler's own. And a
/// stall can outlast a sample before the collection reads it, which the next
/// pass makes up for.
async fn sample_until_reported(
    sampler: &mut GaugeSampler,
    recorder: &Recorder,
    interval: Duration,
    outgoing: &[(&str, &str)],
) -> Duration {
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut started = Instant::now();
    // The initial pass has the longer startup cutoff: never the one reported.
    assert_eq!(sampler.sample().await.sampled, 1);
    loop {
        let previous = std::mem::replace(&mut started, Instant::now());
        assert_eq!(sampler.sample().await.sampled, 1);
        // From before the previous pass started to after this one did.
        let period = previous.elapsed().max(interval);
        if recorder.read().point(PENDING, outgoing).is_some() {
            return period * 3;
        }
        assert!(Instant::now() < deadline, "no pass was ever reported");
    }
}

/// After the initial pass, a sample older than three sampling periods is not
/// reported.
async fn stale_samples_end(db: TestDb) {
    const INTERVAL: Duration = Duration::from_millis(100);
    let recorder = Recorder::new();
    let outbox = sampled_outbox(&db, &recorder, &[("stale", 1)]).await;
    let mut sampler = GaugeSampler::new(Arc::clone(&outbox), db.db.clone(), INTERVAL);
    let outgoing = with(PREFIX, "stale", "stage", "outgoing");
    let expired = sample_until_reported(&mut sampler, &recorder, INTERVAL, &outgoing).await;
    tokio::time::sleep(expired).await;
    let s = recorder.read();
    for gauge in GAUGES {
        assert!(!s.has(gauge), "{gauge} reported a stale sample: {s:#?}");
    }
}

/// A sample that has expired stays unreported. A later pass measures a longer
/// period between samples, which applies to the samples it takes, not to one
/// already expired, even when that pass fails.
async fn expired_samples_stay_expired(db: TestDb) {
    const INTERVAL: Duration = Duration::from_millis(100);
    let recorder = Recorder::new();
    let outbox = sampled_outbox(&db, &recorder, &[("lapse", 1)]).await;
    let [partition] = outbox.partition_ids_for_queue("lapse")[..] else {
        panic!("one partition");
    };
    let mut sampler = GaugeSampler::new(Arc::clone(&outbox), db.db.clone(), INTERVAL);
    let outgoing = with(PREFIX, "lapse", "stage", "outgoing");
    // No pass for more than three periods: the sample expires.
    let expired = sample_until_reported(&mut sampler, &recorder, INTERVAL, &outgoing).await;
    tokio::time::sleep(expired).await;
    let s = recorder.read();
    assert!(!s.has(PENDING), "the sample expired: {s:#?}");

    // The next pass measures a period longer than that wait, long enough to
    // keep a sample of that age, and fails.
    break_outgoing_count(&db, partition).await;
    assert_eq!(sampler.sample().await.failed, 1);
    let s = recorder.read();
    for gauge in GAUGES {
        assert!(!s.has(gauge), "{gauge} reported an expired sample: {s:#?}");
    }
}

/// The longest gauge interval starts the outbox and samples: the staleness
/// and the first delay it derives saturate instead of overflowing.
async fn longest_gauge_interval(db: TestDb) {
    let recorder = Recorder::new();
    let handle = start(&db, &recorder, PREFIX, "slow", 1, Duration::MAX).await;
    handle.stop().await;

    let outbox = sampled_outbox(&db, &recorder, &[("slowest", 1)]).await;
    let mut sampler = GaugeSampler::new(Arc::clone(&outbox), db.db.clone(), Duration::MAX);
    for _ in 0..2 {
        assert_eq!(sampler.sample().await.sampled, 1);
        let s = recorder.read();
        assert!(
            s.point(PENDING, &with(PREFIX, "slowest", "stage", "outgoing"))
                .is_some(),
            "{s:#?}"
        );
    }
}

/// Make the outgoing count of `partition` overflow a 64-bit integer, so its
/// queue's sample fails.
async fn break_outgoing_count(db: &TestDb, partition: i64) {
    db.exec(&format!(
        "UPDATE {PREFIX}_partitions SET sequence = {} WHERE id = {partition}",
        i64::MAX
    ))
    .await;
    db.exec(&format!(
        "UPDATE {PREFIX}_processor SET processed_seq = -1 WHERE partition_id = {partition}"
    ))
    .await;
}

/// A queue whose sample fails is counted against the sampler and keeps no
/// series; the next queue is sampled all the same.
async fn one_failing_queue(db: TestDb) {
    let recorder = Recorder::new();
    let outbox = sampled_outbox(&db, &recorder, &[("a-broken", 1), ("b-healthy", 1)]).await;
    let [broken] = outbox.partition_ids_for_queue("a-broken")[..] else {
        panic!("one partition");
    };
    break_outgoing_count(&db, broken).await;

    let mut sampler =
        GaugeSampler::new(Arc::clone(&outbox), db.db.clone(), Duration::from_secs(30));
    let report = sampler.sample().await;
    assert_eq!((report.sampled, report.failed), (1, 1));
    let s = recorder.read();
    assert!(
        s.point(PENDING, &with(PREFIX, "b-healthy", "stage", "outgoing"))
            .is_some(),
        "the healthy queue is reported: {s:#?}"
    );
    assert!(
        s.point(PENDING, &with(PREFIX, "a-broken", "stage", "incoming"))
            .is_none(),
        "the failed queue has no sample: {s:#?}"
    );
    assert_eq!(
        s.count(WORKER_ERRORS, &[("outbox", PREFIX), ("worker", "sampler")]),
        1
    );
}

/// With no meter provider (the no-op global one), nothing ever collects, so
/// the sampler issues no query; a collecting provider makes it sample.
async fn no_provider_no_queries(db: TestDb) {
    let gauge_sql: Vec<String> = {
        let statements = OutboxStatements::new(db.backend(), &OutboxTables::default());
        let g = statements.gauges();
        [
            g.incoming_count(),
            g.incoming_oldest(),
            g.outgoing_count(),
            g.outgoing_oldest(),
            g.dead_letter_count(),
            g.dead_letter_oldest(),
            g.retrying_count(),
            g.retrying_oldest(),
        ]
        .map(str::to_owned)
        .to_vec()
    };
    let (logged, log) = db.logged_connection().await;
    let gauge_queries = || {
        log.lock()
            .unwrap()
            .iter()
            .filter(|sql| gauge_sql.contains(sql))
            .count()
    };

    let handle = Outbox::builder(logged.clone())
        .gauge_interval(Duration::from_millis(100))
        .processor_tuning(processor_tuning())
        .queue("noop", Partitions::of(1))
        .leased(Handler(Script::new(&logged)))
        .start()
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    handle.stop().await;
    assert_eq!(gauge_queries(), 0, "the sampler queried with no provider");

    // The control: a provider that collects.
    let recorder = Recorder::new();
    let handle = Outbox::builder(logged.clone())
        .meter_provider(recorder.provider())
        .gauge_interval(Duration::from_millis(100))
        .processor_tuning(processor_tuning())
        .queue("noop", Partitions::of(1))
        .leased(Handler(Script::new(&logged)))
        .start()
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while gauge_queries() == 0 {
        assert!(Instant::now() < deadline, "the sampler never sampled");
        recorder.read();
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    handle.stop().await;
}

/// Counts the sequencer passes that end in the error arm for one partition.
/// With the outgoing table renamed away every pass on that partition ends
/// there, and the arm answers `Proceed` with no rows claimed.
struct FailedSequencerPasses {
    partition_id: i64,
    passes: Arc<AtomicU64>,
}

impl WorkerListener<SequencerReport> for FailedSequencerPasses {
    fn on_complete(&self, _duration: Duration, directive: &Directive<SequencerReport>) {
        if let Directive::Proceed(report) = directive
            && report.partition_id == self.partition_id
            && report.rows_claimed == 0
        {
            self.passes.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// The failures a worker absorbs itself are counted once each: the
/// sequencer's partition errors, the reconciler's failed discovery, and the
/// partitions a vacuum pass fails to drain. The sequencer retries a failed
/// partition after its cooldown, so its errors are compared with the failed
/// passes the test itself counts, not with a fixed number.
async fn absorbed_worker_errors(db: TestDb) {
    let recorder = Recorder::new();
    let outbox = sampled_outbox(&db, &recorder, &[("w", 2)]).await;
    let [a, b] = outbox.partition_ids_for_queue("w")[..] else {
        panic!("two partitions");
    };
    let conn = db.db.conn().unwrap();
    for partition in [0, 1] {
        outbox
            .enqueue(&conn, record("w", partition, "x"))
            .await
            .unwrap()
            .discard();
    }
    let rename = |table: &str, from: &str, to: &str| {
        format!("ALTER TABLE {PREFIX}_{table}{from} RENAME TO {PREFIX}_{table}{to}")
    };
    let cancel = CancellationToken::new();

    // The sequencer, as the outbox runs it: a partition error is logged,
    // counted, and the pass goes on.
    let prioritizer = Arc::new(SharedPrioritizer::new());
    let sequencer = Sequencer::new(
        OutboxConfig::default().sequencer,
        Arc::clone(&outbox),
        db.db.clone(),
        Arc::clone(&prioritizer),
    );
    let sequencer_cancel = cancel.child_token();
    let failed_passes = Arc::new(AtomicU64::new(0));
    let builder = WorkerBuilder::<SequencerReport>::new("sequencer", sequencer_cancel.clone())
        .notifier(prioritizer.notifier())
        .listener(FailedSequencerPasses {
            partition_id: a,
            passes: Arc::clone(&failed_passes),
        });
    let worker = outbox
        .metrics()
        .listen(builder, Worker::Sequencer)
        .build(sequencer);
    db.exec(&rename("outgoing", "", "_away")).await;
    let sequencing = tokio::spawn(worker.run());
    prioritizer.push_dirty(a);
    prioritizer.wake_sequencers();
    recorder
        .wait_for(Duration::from_secs(10), |s| {
            worker_errors(s, "sequencer") >= 1
        })
        .await;
    // Stop the worker first: with no pass running, the failed passes and the
    // counted errors are final and can be compared.
    sequencer_cancel.cancel();
    tokio::time::timeout(JOIN_BOUND, sequencing)
        .await
        .expect("the sequencer stops")
        .unwrap();
    let passes = failed_passes.load(Ordering::SeqCst);
    assert!(passes >= 1);
    assert_eq!(worker_errors(&recorder.read(), "sequencer"), passes);
    db.exec(&rename("outgoing", "_away", "")).await;

    // The reconciler counts a failed discovery itself.
    db.exec(&rename("incoming", "", "_away")).await;
    reconcile_dirty(&outbox, &db.db, &prioritizer).await;
    assert_eq!(worker_errors(&recorder.read(), "reconciler"), 1);
    db.exec(&rename("incoming", "_away", "")).await;

    // The vacuum, as the outbox runs it: two partitions fail to drain in one
    // pass that itself succeeds.
    db.exec(&format!(
        "UPDATE {PREFIX}_vacuum_counter SET counter = 1 WHERE partition_id IN ({a}, {b})"
    ))
    .await;
    let mut probe = VacuumTask::new(
        db.db.clone(),
        outbox.statements_arc(),
        10,
        CollectableTraces::new(),
    );
    db.exec(&rename("processor", "", "_away")).await;
    let report: VacuumReport = probe.execute(&cancel).await.unwrap().payload().clone();
    assert_eq!(report.drain_errors, 2, "{report:?}");
    let vacuum = VacuumTask::new(
        db.db.clone(),
        outbox.statements_arc(),
        10,
        CollectableTraces::new(),
    );
    let poke = Arc::new(Notify::new());
    let builder =
        WorkerBuilder::<VacuumReport>::new("vacuum", cancel.clone()).notifier(Arc::clone(&poke));
    let worker = outbox.metrics().listen_vacuum(builder).build(vacuum);
    let vacuuming = tokio::spawn(worker.run());
    poke.notify_one();
    recorder
        .wait_for(Duration::from_secs(10), |s| worker_errors(s, "vacuum") >= 2)
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let s = recorder.read();
    assert_eq!(worker_errors(&s, "vacuum"), 2, "one pass, two partitions");
    db.exec(&rename("processor", "_away", "")).await;

    for worker in ["processor", "sampler", "notifier"] {
        assert_eq!(worker_errors(&s, worker), 0, "{worker}");
    }
    cancel.cancel();
    vacuuming.await.unwrap();
}

/// The workers as `start()` runs them, each made to fail alone: every one
/// counts its failed passes under its own label.
async fn failing_workers_are_counted(db: TestDb) {
    const WITHIN: Duration = Duration::from_secs(30);
    let recorder = Recorder::new();
    let handle = Outbox::builder(db.db.clone())
        .meter_provider(recorder.provider())
        .gauge_interval(Duration::ZERO)
        .processor_tuning(processor_tuning().idle_interval(Duration::from_millis(100)))
        .sequencer_tuning(sequencer_tuning())
        .vacuum_tuning(WorkerTuning::vacuum().idle_interval(Duration::from_millis(100)))
        .queue("w", Partitions::of(1))
        .leased(Handler(Script::new(&db.db)))
        .start()
        .await
        .unwrap();
    handle.first_reconcile_pass().await;
    let outbox = handle.outbox();
    let conn = db.db.conn().unwrap();
    let away =
        |table: &str| format!("ALTER TABLE {PREFIX}_{table} RENAME TO {PREFIX}_{table}_away");

    db.exec(&away("trace")).await;
    // The notifier reads the trace table while a subscription waits, the
    // retry reporter only while somebody follows the retry states.
    let mut waiting = outbox.subscribe("t-1").unwrap();
    let s = recorder
        .wait_for(WITHIN, |s| worker_errors(s, "notifier") >= 1)
        .await;
    assert_eq!(
        worker_errors(&s, "retry_reporter"),
        0,
        "nobody follows the retries"
    );
    let following = tokio::spawn(async move { waiting.next().await });
    recorder
        .wait_for(WITHIN, |s| worker_errors(s, "retry_reporter") >= 1)
        .await;

    // The vacuum nudges the trace sweeper when it has deleted a message.
    outbox
        .enqueue(&conn, record("w", 0, "ok"))
        .await
        .unwrap()
        .fire();
    let s = recorder
        .wait_for(WITHIN, |s| {
            worker_errors(s, "trace_sweeper") >= 1 && s.count(VACUUMED, &[("outbox", PREFIX)]) >= 1
        })
        .await;
    assert_eq!(s.count(VACUUMED, &[("outbox", PREFIX)]), 1, "one message");
    assert_eq!(worker_errors(&s, "processor"), 0);

    db.exec(&away("processor")).await;
    recorder
        .wait_for(WITHIN, |s| worker_errors(s, "processor") >= 1)
        .await;

    following.abort();
    handle.stop().await;
}

/// The handler kinds a queue registers, one check each.
#[derive(Debug, Clone, Copy)]
enum HandlerKind {
    BatchTransactional,
    TransactionalMessage,
    LeasedBatch,
    LeasedMessage,
}

/// A per-message handler that passes every payload on, for the leased and the
/// transactional registration. The test holds the receiver until it has
/// stopped the outbox, so a send does not fail.
struct Forward(tokio::sync::mpsc::UnboundedSender<Vec<u8>>);

#[async_trait::async_trait]
impl LeasedMessageHandler for Forward {
    async fn handle(&self, msg: &OutboxMessage) -> MessageResult {
        self.0.send(msg.payload.clone()).unwrap();
        MessageResult::Ok
    }
}

#[async_trait::async_trait]
impl TransactionalMessageHandler for Forward {
    async fn handle(&self, _txn: &DatabaseExecutor<'_>, msg: &OutboxMessage) -> HandlerResult {
        self.0.send(msg.payload.clone()).unwrap();
        HandlerResult::Success
    }
}

/// The batch counterpart of [`Forward`].
struct ForwardBatch(tokio::sync::mpsc::UnboundedSender<Vec<u8>>);

#[async_trait::async_trait]
impl LeasedHandler for ForwardBatch {
    async fn handle(&self, batch: &mut Batch<'_>) -> HandlerResult {
        while let Some(payload) = batch.next_msg().map(|msg| msg.payload.clone()) {
            self.0.send(payload).unwrap();
            batch.ack();
        }
        HandlerResult::Success
    }
}

#[async_trait::async_trait]
impl TransactionalHandler for ForwardBatch {
    async fn handle(&self, _txn: &DatabaseExecutor<'_>, msgs: &[OutboxMessage]) -> HandlerResult {
        for msg in msgs {
            self.0.send(msg.payload.clone()).unwrap();
        }
        HandlerResult::Success
    }
}

/// The failure count of `worker` in a snapshot.
fn worker_errors(s: &Snapshot, worker: &str) -> u64 {
    s.count(WORKER_ERRORS, &[("outbox", PREFIX), ("worker", worker)])
}

/// A processor pass that fails runs again after its backoff, with no new
/// message and no idle poll, and delivers the message once the table is back.
///
/// One message is enqueued, the message body table is renamed away, and only
/// then is the sequencer woken. Every kind fails where it reads the body,
/// inside the transaction that read the partition's state or took its lease,
/// so a failed pass holds no lease. A processor that waits for a wake after a
/// failure runs at most two failed passes here: one for the sequencer's
/// notification of the new message, one for the start signal if it was not
/// used yet. Its idle poll is an hour away. So the wait asks for three.
async fn a_failed_processor_pass_is_retried(db: TestDb, kind: HandlerKind) {
    let recorder = Recorder::new();
    let (delivered, mut deliveries) = tokio::sync::mpsc::unbounded_channel();
    let queue = Outbox::builder(db.db.clone())
        .meter_provider(recorder.provider())
        .gauge_interval(Duration::ZERO)
        .processor_tuning(processor_tuning().idle_interval(Duration::from_hours(1)))
        .queue("r", Partitions::of(1));
    let builder = match kind {
        HandlerKind::BatchTransactional => queue.batch_transactional(ForwardBatch(delivered)),
        HandlerKind::TransactionalMessage => queue.transactional(Forward(delivered)),
        HandlerKind::LeasedBatch => queue.leased(ForwardBatch(delivered)).done(),
        HandlerKind::LeasedMessage => queue.leased(Forward(delivered)).done(),
    };
    let handle = builder.start().await.unwrap();
    handle.first_reconcile_pass().await;
    let conn = db.db.conn().unwrap();

    let wake = handle
        .outbox()
        .enqueue(&conn, record("r", 0, "only"))
        .await
        .unwrap();
    db.exec(&format!(
        "ALTER TABLE {PREFIX}_body RENAME TO {PREFIX}_body_away"
    ))
    .await;
    wake.fire();
    recorder
        .wait_for(BOUND, |s| worker_errors(s, "processor") >= 3)
        .await;
    db.exec(&format!(
        "ALTER TABLE {PREFIX}_body_away RENAME TO {PREFIX}_body"
    ))
    .await;

    let first = tokio::time::timeout(BOUND, deliveries.recv())
        .await
        .expect("the message is delivered once the table is back");
    assert_eq!(first, Some(b"only".to_vec()));
    // Stopped, so no pass is left to deliver the message a second time.
    handle.stop().await;
    let second = deliveries.try_recv();
    assert!(
        matches!(
            second,
            Err(tokio::sync::mpsc::error::TryRecvError::Empty
                | tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ),
        "{second:?}"
    );
}

/// A notifier pass that fails runs again after its backoff, with no new
/// subscription.
///
/// The trace table is renamed away after start, then a subscription is taken.
/// A notifier that waits for a wake after a failure runs at most two failed
/// passes here: one for the subscription, one for the start signal if it was
/// not used yet. It has no timer. So the wait asks for three. The subscription
/// is held to the end: with nobody waiting the notifier reads nothing.
async fn a_failed_notifier_pass_is_retried(db: TestDb) {
    let recorder = Recorder::new();
    let handle = Outbox::builder(db.db.clone())
        .meter_provider(recorder.provider())
        .gauge_interval(Duration::ZERO)
        .queue("n", Partitions::of(1))
        .leased(Handler(Script::new(&db.db)))
        .start()
        .await
        .unwrap();
    handle.first_reconcile_pass().await;

    db.exec(&format!(
        "ALTER TABLE {PREFIX}_trace RENAME TO {PREFIX}_trace_away"
    ))
    .await;
    let waiting = handle.outbox().subscribe("t-1").unwrap();
    recorder
        .wait_for(BOUND, |s| worker_errors(s, "notifier") >= 3)
        .await;
    db.exec(&format!(
        "ALTER TABLE {PREFIX}_trace_away RENAME TO {PREFIX}_trace"
    ))
    .await;

    drop(waiting);
    handle.stop().await;
}

/// A trace sweeper pass that fails runs again after its backoff, with no
/// further nudge from the vacuum.
///
/// The trace table is renamed away after start, then one untraced message is
/// enqueued and delivered; its ack does not read the trace table. The vacuum
/// deletes it and nudges the sweeper once. A sweeper that waits for a wake
/// after a failure runs at most two failed passes here: one for that nudge,
/// one for the start signal if it was not used yet. Its own timer is five
/// minutes away. So the wait asks for three.
async fn a_failed_trace_sweeper_pass_is_retried(db: TestDb) {
    let recorder = Recorder::new();
    let handle = Outbox::builder(db.db.clone())
        .meter_provider(recorder.provider())
        .gauge_interval(Duration::ZERO)
        .vacuum_tuning(WorkerTuning::vacuum().idle_interval(Duration::from_millis(100)))
        .queue("s", Partitions::of(1))
        .leased(Handler(Script::new(&db.db)))
        .start()
        .await
        .unwrap();
    handle.first_reconcile_pass().await;
    let conn = db.db.conn().unwrap();

    db.exec(&format!(
        "ALTER TABLE {PREFIX}_trace RENAME TO {PREFIX}_trace_away"
    ))
    .await;
    handle
        .outbox()
        .enqueue(&conn, record("s", 0, "ok"))
        .await
        .unwrap()
        .fire();
    recorder
        .wait_for(BOUND, |s| worker_errors(s, "trace_sweeper") >= 3)
        .await;
    db.exec(&format!(
        "ALTER TABLE {PREFIX}_trace_away RENAME TO {PREFIX}_trace"
    ))
    .await;

    handle.stop().await;
}

/// A vacuum pass that fails runs again after its backoff, with no idle poll,
/// and deletes the handled message once the table is back.
///
/// The table that the vacuum reads first is renamed away before the start, so
/// the pass that the start signal wakes fails. Nothing else wakes the vacuum:
/// its idle poll is an hour away. A vacuum that waits for a wake after a
/// failure runs one failed pass here. The wait asks for three, so a retry
/// that fails is retried too. The first waits, about 0.5, 1 and 2 s, are far
/// below [`BOUND`].
///
/// The outbox starts without a queue, because registering one writes to the
/// renamed table. The partition is registered before.
async fn a_failed_vacuum_pass_is_retried(db: TestDb) {
    let recorder = Recorder::new();
    let registered = sampled_outbox(&db, &recorder, &[("v", 1)]).await;
    let [partition] = registered.partition_ids_for_queue("v")[..] else {
        panic!("one partition");
    };
    db.outgoing(partition, 1, 0, 0).await;
    db.exec(&format!(
        "UPDATE {PREFIX}_processor SET processed_seq = 1 WHERE partition_id = {partition}"
    ))
    .await;
    db.exec(&format!(
        "UPDATE {PREFIX}_vacuum_counter SET counter = 1 WHERE partition_id = {partition}"
    ))
    .await;
    rename_table(&db, "vacuum_counter", "vacuum_counter_away").await;

    let handle = Outbox::builder(db.db.clone())
        .meter_provider(recorder.provider())
        .gauge_interval(Duration::ZERO)
        .vacuum_tuning(WorkerTuning::vacuum().idle_interval(Duration::from_hours(1)))
        .start()
        .await
        .unwrap();
    recorder
        .wait_for(BOUND, |s| worker_errors(s, "vacuum") >= 3)
        .await;
    rename_table(&db, "vacuum_counter_away", "vacuum_counter").await;

    let s = recorder
        .wait_for(BOUND, |s| s.count(VACUUMED, &[("outbox", PREFIX)]) >= 1)
        .await;
    assert_eq!(s.count(VACUUMED, &[("outbox", PREFIX)]), 1, "one message");
    handle.stop().await;
}

/// One handler call.
#[derive(Debug)]
struct Call {
    /// The label of the handler.
    label: &'static str,
    payload: Vec<u8>,
    /// The failed deliveries of the message before this one.
    attempts: i16,
    /// When the call began.
    at: Instant,
}

/// Records every call and answers `Retry` to its first `retries` calls, then
/// `Ok`.
struct RetryFirst {
    label: &'static str,
    retries: AtomicU64,
    calls: tokio::sync::mpsc::UnboundedSender<Call>,
}

#[async_trait::async_trait]
impl LeasedMessageHandler for RetryFirst {
    async fn handle(&self, msg: &OutboxMessage) -> MessageResult {
        self.calls
            .send(Call {
                label: self.label,
                payload: msg.payload.clone(),
                attempts: msg.attempts,
                at: Instant::now(),
            })
            .unwrap();
        let retry = self
            .retries
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                left.checked_sub(1)
            })
            .is_ok();
        if retry {
            MessageResult::Retry
        } else {
            MessageResult::Ok
        }
    }
}

/// Records every call as [`RetryFirst`] does, and panics in the first one.
struct PanicFirst {
    recording: RetryFirst,
    panicked: AtomicBool,
}

#[async_trait::async_trait]
impl LeasedMessageHandler for PanicFirst {
    async fn handle(&self, msg: &OutboxMessage) -> MessageResult {
        let result = LeasedMessageHandler::handle(&self.recording, msg).await;
        assert!(
            self.panicked.swap(true, Ordering::SeqCst),
            "the first call panics"
        );
        result
    }
}

/// The calls of the [`RetryFirst`] handlers of one test, in order. A wait of
/// the processor starts after the call that asked for it began, so the gap
/// between two calls is never shorter than the wait between them.
struct Calls {
    sender: tokio::sync::mpsc::UnboundedSender<Call>,
    receiver: tokio::sync::mpsc::UnboundedReceiver<Call>,
    seen: Vec<Call>,
}

impl Calls {
    fn new() -> Self {
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        Self {
            sender,
            receiver,
            seen: Vec::new(),
        }
    }

    fn handler(&self, label: &'static str, retries: u64) -> RetryFirst {
        RetryFirst {
            label,
            retries: AtomicU64::new(retries),
            calls: self.sender.clone(),
        }
    }

    /// Waits until the handlers have been called `count` times.
    async fn wait_for(&mut self, count: usize) {
        while self.seen.len() < count {
            let call = tokio::time::timeout(BOUND, self.receiver.recv())
                .await
                .unwrap_or_else(|_| panic!("no call after {:?}", self.seen))
                .unwrap();
            self.seen.push(call);
        }
    }

    /// The label and payload of every call so far.
    fn all(&mut self) -> Vec<(&str, &str)> {
        while let Ok(call) = self.receiver.try_recv() {
            self.seen.push(call);
        }
        self.seen
            .iter()
            .map(|call| (call.label, std::str::from_utf8(&call.payload).unwrap()))
            .collect()
    }

    /// The time between two calls, counted from 1.
    fn gap(&self, from: usize, to: usize) -> Duration {
        self.seen[to - 1].at - self.seen[from - 1].at
    }
}

/// An outbox over the one partition of queue `r`, past its first reconcile
/// pass.
async fn start_retry_first(db: &TestDb, tuning: WorkerTuning, handler: RetryFirst) -> OutboxHandle {
    let handle = Outbox::builder(db.db.clone())
        .processor_tuning(tuning)
        .sequencer_tuning(sequencer_tuning())
        .queue("r", Partitions::of(1))
        .leased(handler)
        .done()
        .start()
        .await
        .unwrap();
    handle.first_reconcile_pass().await;
    handle
}

async fn publish(db: &TestDb, handle: &OutboxHandle, payload: &str) {
    let conn = db.db.conn().unwrap();
    handle
        .outbox()
        .enqueue(&conn, record("r", 0, payload))
        .await
        .unwrap()
        .fire();
}

/// A message published while its partition waits out a handler `Retry` does
/// not call the handler: the retried message is called again after the whole
/// wait, and the new one after it.
async fn a_publish_during_a_retry_wait(db: TestDb) {
    let wait = Duration::from_secs(2);
    let mut calls = Calls::new();
    let tuning = processor_tuning()
        .retry_base(wait)
        .retry_max(wait)
        .idle_interval(Duration::from_hours(1));
    let handle = start_retry_first(&db, tuning, calls.handler("one", 1)).await;

    publish(&db, &handle, "a").await;
    calls.wait_for(1).await;
    publish(&db, &handle, "b").await;
    calls.wait_for(3).await;
    handle.stop().await;

    assert_eq!(calls.all(), [("one", "a"), ("one", "a"), ("one", "b")]);
    assert!(calls.gap(1, 2) >= wait, "{:?}", calls.gap(1, 2));
}

/// The idle poll ticks all through the wait after a handler `Retry` and does
/// not end it.
#[cfg(feature = "sqlite")]
async fn an_idle_poll_during_a_retry_wait(db: TestDb) {
    let wait = Duration::from_secs(2);
    let mut calls = Calls::new();
    let tuning = processor_tuning()
        .retry_base(wait)
        .retry_max(wait)
        .idle_interval(Duration::from_millis(10));
    let handle = start_retry_first(&db, tuning, calls.handler("one", 1)).await;

    publish(&db, &handle, "a").await;
    calls.wait_for(2).await;
    handle.stop().await;

    assert_eq!(calls.all(), [("one", "a"), ("one", "a")]);
    assert!(calls.gap(1, 2) >= wait, "{:?}", calls.gap(1, 2));
}

/// Waits until the only partition's processor row meets `condition`.
async fn wait_for_processor_row(db: &TestDb, condition: &str) {
    let sql = format!("SELECT COUNT(*) FROM {PREFIX}_processor WHERE {condition}");
    let deadline = Instant::now() + BOUND;
    loop {
        let row = db
            .db
            .sea_internal()
            .query_one_raw(Statement::from_string(db.backend(), sql.clone()))
            .await
            .unwrap()
            .unwrap();
        if row.try_get_by_index::<i64>(0).unwrap() == 1 {
            return;
        }
        assert!(Instant::now() < deadline, "never {condition}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// A pass that another holder's lease turns away is no answer of the handler:
/// the next `Retry` waits the next step of the curve, not the first one.
///
/// The waits are 1, 2 and 4 s. Another holder takes the lease 100 ms into the
/// second one, after two idle polls, and keeps it for 3 s. So the pass due at
/// 2 s is refused, and the third call comes with an idle poll after the lease
/// is free.
#[cfg(feature = "sqlite")]
async fn a_refused_lease_during_a_retry_streak(db: TestDb) {
    let held = Duration::from_secs(3);
    let mut calls = Calls::new();
    let tuning = processor_tuning()
        .retry_base(Duration::from_secs(1))
        .retry_max(Duration::from_secs(10))
        .idle_interval(Duration::from_millis(50));
    let handle = start_retry_first(&db, tuning, calls.handler("one", 3)).await;

    publish(&db, &handle, "a").await;
    calls.wait_for(2).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    // The processor frees its lease when it stores the `Retry`.
    wait_for_processor_row(&db, "locked_by IS NULL").await;
    db.exec(&format!(
        "UPDATE {PREFIX}_processor \
         SET locked_by = 'thief', locked_until = datetime('now', '+1 hour')"
    ))
    .await;
    tokio::time::sleep(held).await;
    db.exec(&format!(
        "UPDATE {PREFIX}_processor SET locked_by = NULL, locked_until = NULL"
    ))
    .await;
    calls.wait_for(4).await;
    handle.stop().await;

    assert_eq!(
        calls.all(),
        [("one", "a"), ("one", "a"), ("one", "a"), ("one", "a")]
    );
    assert!(calls.gap(2, 3) >= held, "{:?}", calls.gap(2, 3));
    assert!(
        calls.gap(3, 4) >= Duration::from_secs(4),
        "{:?}",
        calls.gap(3, 4)
    );
}

/// A message waits out the handler `Retry` of the one before it, even when
/// another instance has delivered that one and nothing blocks the partition
/// any more. This is a known cost, not a goal: the instance that waits does
/// not learn of the delivery. `retry_max` bounds the wait.
///
/// `b` is published only after the other instance has acked `a`, so that
/// instance does not see it: its one pass is the start signal's, and its idle
/// poll is an hour away.
#[cfg(feature = "sqlite")]
async fn a_publish_after_a_peer_delivered_the_head(db: TestDb) {
    let wait = Duration::from_secs(5);
    let mut calls = Calls::new();
    let tuning = processor_tuning()
        .retry_base(wait)
        .retry_max(wait)
        .idle_interval(Duration::from_hours(1));
    let one = start_retry_first(&db, tuning.clone(), calls.handler("one", 1)).await;

    publish(&db, &one, "a").await;
    calls.wait_for(1).await;
    // The other instance's only pass must find the lease free.
    wait_for_processor_row(&db, "locked_by IS NULL").await;
    let two = start_retry_first(&db, tuning, calls.handler("two", 0)).await;
    wait_for_processor_row(&db, "processed_seq > 0").await;
    publish(&db, &one, "b").await;
    calls.wait_for(3).await;
    one.stop().await;
    two.stop().await;

    assert_eq!(calls.all(), [("one", "a"), ("two", "a"), ("one", "b")]);
    assert!(calls.gap(1, 3) >= wait, "{:?}", calls.gap(1, 3));
}

/// The lease of the tests that wait for one to end.
const SHORT_LEASE: LeaseConfig = LeaseConfig {
    duration: Duration::from_secs(3),
    headroom: Duration::from_secs(1),
};

/// An outbox over the one partition of queue `r`, leased for [`SHORT_LEASE`],
/// past its first reconcile pass.
async fn start_short_lease(
    db: &TestDb,
    recorder: &Recorder,
    idle_interval: Duration,
    handler: impl LeasedMessageHandler + 'static,
) -> OutboxHandle {
    let handle = Outbox::builder(db.db.clone())
        .meter_provider(recorder.provider())
        .gauge_interval(Duration::ZERO)
        .processor_tuning(WorkerTuning::processor_default().idle_interval(idle_interval))
        .sequencer_tuning(sequencer_tuning())
        .queue("r", Partitions::of(1))
        .leased(handler)
        .lease(SHORT_LEASE)
        .done()
        .start()
        .await
        .unwrap();
    handle.first_reconcile_pass().await;
    handle
}

async fn rename_table(db: &TestDb, from: &str, to: &str) {
    db.exec(&format!(
        "ALTER TABLE {PREFIX}_{from} RENAME TO {PREFIX}_{to}"
    ))
    .await;
}

/// Makes every ack that moves the cursor fail and roll back: its transaction
/// then counts the message for the vacuum, in the table renamed away here.
/// Taking the lease, reading and handling do not need that table.
async fn break_acks(db: &TestDb) {
    rename_table(db, "vacuum_counter", "vacuum_counter_away").await;
}

async fn mend_acks(db: &TestDb) {
    rename_table(db, "vacuum_counter_away", "vacuum_counter").await;
}

/// Makes the database refuse every update that gives a lease back. Taking the
/// lease and reading still work.
#[cfg(feature = "sqlite")]
async fn break_releases(db: &TestDb) {
    db.exec(&format!(
        "CREATE TRIGGER {PREFIX}_release_fails BEFORE UPDATE ON {PREFIX}_processor \
         WHEN OLD.locked_by IS NOT NULL AND NEW.locked_by IS NULL \
         BEGIN SELECT RAISE(ABORT, 'release refused'); END"
    ))
    .await;
}

#[cfg(feature = "sqlite")]
async fn mend_releases(db: &TestDb) {
    db.exec(&format!("DROP TRIGGER {PREFIX}_release_fails"))
        .await;
}

/// A leased pass whose ack fails keeps its lease. The message is handled again
/// once that lease has ended, with no new message and no idle poll.
async fn an_ack_that_fails_once(db: TestDb) {
    let recorder = Recorder::new();
    let mut calls = Calls::new();
    let handle = start_short_lease(
        &db,
        &recorder,
        Duration::from_hours(1),
        calls.handler("one", 0),
    )
    .await;

    break_acks(&db).await;
    publish(&db, &handle, "a").await;
    recorder
        .wait_for(BOUND, |s| worker_errors(s, "processor") >= 1)
        .await;
    assert_eq!(calls.all(), [("one", "a")]);
    wait_for_processor_row(&db, "processed_seq = 0 AND locked_by IS NOT NULL").await;
    mend_acks(&db).await;
    calls.wait_for(2).await;
    wait_for_processor_row(&db, "processed_seq > 0").await;
    handle.stop().await;

    assert_eq!(calls.all(), [("one", "a"), ("one", "a")]);
    assert!(
        calls.gap(1, 2) >= SHORT_LEASE.duration,
        "{:?}",
        calls.gap(1, 2)
    );
}

/// While every ack fails, neither the idle poll nor a new message brings a
/// second handler call within one lease, and each failed ack uses up one
/// attempt.
///
/// The first message heads every batch, because the cursor never moves, so its
/// calls are the passes.
async fn acks_that_keep_failing(db: TestDb) {
    let recorder = Recorder::new();
    let mut calls = Calls::new();
    let handle = start_short_lease(
        &db,
        &recorder,
        Duration::from_millis(100),
        calls.handler("one", 0),
    )
    .await;

    break_acks(&db).await;
    publish(&db, &handle, "first").await;
    let end = Instant::now() + Duration::from_secs(16);
    while Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(500)).await;
        publish(&db, &handle, "later").await;
    }
    handle.stop().await;

    // Moves the calls not read yet into `seen`.
    calls.all();
    let passes: Vec<&Call> = calls
        .seen
        .iter()
        .filter(|call| call.payload == b"first")
        .collect();
    assert!((2..=4).contains(&passes.len()), "{passes:?}");
    for (attempts, pass) in (0..).zip(&passes) {
        assert_eq!(pass.attempts, attempts, "{passes:?}");
    }
    for pair in passes.windows(2) {
        let gap = pair[1].at - pair[0].at;
        assert!(gap >= SHORT_LEASE.duration, "{gap:?}: {passes:?}");
    }
}

/// A handler that panics leaves the lease held, as a failed ack does. The
/// message is handled again once that lease has ended, with no new message and
/// no idle poll.
async fn a_handler_that_panics_once(db: TestDb) {
    let recorder = Recorder::new();
    let mut calls = Calls::new();
    let handler = PanicFirst {
        recording: calls.handler("one", 0),
        panicked: AtomicBool::new(false),
    };
    let handle = start_short_lease(&db, &recorder, Duration::from_hours(1), handler).await;

    publish(&db, &handle, "a").await;
    calls.wait_for(2).await;
    wait_for_processor_row(&db, "processed_seq > 0").await;
    handle.stop().await;

    assert_eq!(calls.all(), [("one", "a"), ("one", "a")]);
    assert!(
        calls.gap(1, 2) >= SHORT_LEASE.duration,
        "{:?}",
        calls.gap(1, 2)
    );
}

/// The processor row of a [`Bench`]'s one partition, without its key.
#[derive(Debug, PartialEq, FromQueryResult)]
struct LeaseRow {
    processed_seq: i64,
    attempts: i16,
    last_error: Option<String>,
    locked_by: Option<String>,
    locked_until: Option<String>,
}

/// The one partition of queue `r`, each of its passes made by the test: no
/// outbox runs.
struct Bench {
    db: TestDb,
    outbox: Arc<Outbox>,
    partition_id: i64,
    cancel: CancellationToken,
}

impl Bench {
    async fn new(db: TestDb) -> Self {
        let outbox = sampled_outbox(&db, &Recorder::new(), &[("r", 1)]).await;
        let [partition_id] = outbox.partition_ids_for_queue("r")[..] else {
            panic!("one partition");
        };
        Self {
            db,
            outbox,
            partition_id,
            cancel: CancellationToken::new(),
        }
    }

    /// Enqueues and sequences a message.
    async fn publish(&self, payload: &str) {
        let conn = self.db.db.conn().unwrap();
        self.outbox
            .enqueue(&conn, record("r", 0, payload))
            .await
            .unwrap()
            .discard();
        let prioritizer = Arc::new(SharedPrioritizer::new());
        prioritizer.push_dirty(self.partition_id);
        let sequenced = Sequencer::new(
            OutboxConfig::default().sequencer,
            Arc::clone(&self.outbox),
            self.db.db.clone(),
            prioritizer,
        )
        .execute(&self.cancel)
        .await
        .unwrap();
        assert_eq!(
            *sequenced.payload(),
            SequencerReport {
                partition_id: self.partition_id,
                rows_claimed: 1,
            }
        );
    }

    async fn pass(&self, strategy: &mut LeasedStrategy) -> Result<PassOutcome, OutboxError> {
        let ctx = ProcessContext {
            db: &self.db.db,
            store: OutboxStore::new(self.outbox.statements()),
            partition_id: self.partition_id,
            trace_mailbox: &self.outbox.trace_mailbox(),
            cancel: &self.cancel,
            stop_grace: Duration::from_secs(1),
            metrics: &self
                .outbox
                .metrics()
                .partition_or_unregistered(self.partition_id),
        };
        strategy.process(&ctx, 1).await
    }

    /// Writes a lease of `holder` that ends in `secs` seconds.
    async fn hold_lease(&self, holder: &str, secs: u32) {
        self.db
            .exec(&format!(
                "UPDATE {PREFIX}_processor SET locked_by = '{holder}', locked_until = {}",
                self.db.ahead(secs)
            ))
            .await;
    }

    async fn free_lease(&self) {
        self.db
            .exec(&format!(
                "UPDATE {PREFIX}_processor SET locked_by = NULL, locked_until = NULL"
            ))
            .await;
    }

    async fn lease_row(&self) -> LeaseRow {
        let text = match self.db.backend() {
            DbBackend::MySql => "CHAR",
            _ => "TEXT",
        };
        LeaseRow::find_by_statement(Statement::from_string(
            self.db.backend(),
            format!(
                "SELECT processed_seq, attempts, last_error, locked_by, \
                 CAST(locked_until AS {text}) AS locked_until FROM {PREFIX}_processor"
            ),
        ))
        .one(&self.db.db.sea_internal())
        .await
        .unwrap()
        .unwrap()
    }
}

fn leased(
    worker_id: &str,
    lease: LeaseConfig,
    handler: impl LeasedHandler + 'static,
) -> LeasedStrategy {
    LeasedStrategy::new(Arc::new(handler), worker_id.to_owned(), lease)
}

/// The outcome of a pass over one message whose result is stored.
fn processed(handler_result: HandlerResult, processed: u32) -> PassOutcome {
    PassOutcome::Processed(ProcessResult {
        count: 1,
        handler_result,
        processed_count: Some(processed),
    })
}

/// A failed ack keeps the partition from other workers no longer than the
/// lease: a peer takes it then, and the worker whose ack failed finds nothing
/// left. Once its own lease has surely ended, that worker does not wait out a
/// refusal any more: the lease in its way is a peer's.
async fn a_peer_after_a_failed_ack(db: TestDb) {
    let bench = Bench::new(db).await;
    let mut calls = Calls::new();
    let mut one = leased("one", SHORT_LEASE, calls.handler("one", 0));
    let mut two = leased("two", SHORT_LEASE, calls.handler("two", 0));
    bench.publish("a").await;

    break_acks(&bench.db).await;
    // Before the pass, so that a slow pass can only lengthen the wait.
    let started = Instant::now();
    let error = bench.pass(&mut one).await.unwrap_err();
    let failed = Instant::now();
    assert!(matches!(error, OutboxError::Database(_)), "{error:?}");
    mend_acks(&bench.db).await;
    let taken = tokio::time::timeout(BOUND, async {
        loop {
            match bench.pass(&mut two).await.unwrap() {
                PassOutcome::NothingToDo => tokio::time::sleep(Duration::from_millis(100)).await,
                outcome => break outcome,
            }
        }
    })
    .await
    .expect("the lease of the failed pass ends");
    let waited = started.elapsed();

    assert_eq!(taken, processed(HandlerResult::Success, 1));
    assert!(waited >= Duration::from_secs(2), "{waited:?}");
    assert_eq!(calls.all(), [("one", "a"), ("two", "a")]);

    bench.hold_lease("peer", 3600).await;
    // The 3 s lease and the 2 s a worker adds to it, counted from before `failed`.
    tokio::time::sleep(Duration::from_secs(5).saturating_sub(failed.elapsed())).await;
    let refused = bench.pass(&mut one).await.unwrap();
    bench.free_lease().await;
    assert_eq!(refused, PassOutcome::NothingToDo);
    assert_eq!(
        bench.pass(&mut one).await.unwrap(),
        PassOutcome::NothingToDo
    );
    assert_eq!(calls.all(), [("one", "a"), ("two", "a")]);
}

/// A worker whose acquire was committed, but answered with an error, waits for
/// that lease to end and then handles the message.
///
/// Nothing here can lose the answer of a commit, so a commit that fails stands
/// in for it: a trigger breaks a deferred foreign key, which `SQLite` checks
/// only at `COMMIT`. The test then writes the row that a commit with a lost
/// answer leaves. That row expires after 3 s, before the 6 s lease the worker
/// counts with, so the row outlives the wait only if the run stalls for more
/// than 4 s in between.
#[cfg(feature = "sqlite")]
async fn an_acquire_with_a_lost_answer(db: TestDb) {
    let lease = LeaseConfig {
        duration: Duration::from_secs(6),
        headroom: Duration::from_secs(1),
    };
    let bench = Bench::new(db).await;
    let mut calls = Calls::new();
    let mut one = leased("one", lease, calls.handler("one", 0));
    bench.publish("a").await;

    for sql in FK_PROBE {
        bench.db.exec(sql).await;
    }
    bench
        .db
        .exec(&format!(
            "CREATE TRIGGER {PREFIX}_commit_fails AFTER UPDATE ON {PREFIX}_processor \
             BEGIN INSERT INTO commit_child (parent_id) VALUES (999); END"
        ))
        .await;
    let error = bench.pass(&mut one).await.unwrap_err();
    assert!(
        format!("{error:?}").contains("FOREIGN KEY constraint failed"),
        "{error:?}"
    );
    bench
        .db
        .exec(&format!("DROP TRIGGER {PREFIX}_commit_fails"))
        .await;
    bench.hold_lease("one", 3).await;

    let refused = bench.pass(&mut one).await.unwrap();
    let PassOutcome::OwnLeaseHeld(left) = refused else {
        panic!("{refused:?}");
    };
    assert!(
        left > Duration::ZERO && left <= Duration::from_secs(8),
        "{left:?}"
    );
    tokio::time::sleep(left).await;
    assert_eq!(
        bench.pass(&mut one).await.unwrap(),
        processed(HandlerResult::Success, 1)
    );
    assert_eq!(calls.all(), [("one", "a")]);
}

/// A pass whose read fails after the acquire holds no lease: the acquire is
/// rolled back. A peer's lease found by the next pass is not taken for this
/// worker's own, also when an earlier failed ack had left one to remember.
async fn a_read_that_fails_after_the_acquire(db: TestDb) {
    let bench = Bench::new(db).await;
    let mut calls = Calls::new();
    let mut one = leased("one", LeaseConfig::default(), calls.handler("one", 0));
    bench.publish("a").await;

    rename_table(&bench.db, "body", "body_away").await;
    let error = bench.pass(&mut one).await.unwrap_err();
    assert!(matches!(error, OutboxError::Database(_)), "{error:?}");
    bench.hold_lease("peer", 3600).await;
    assert_eq!(
        bench.pass(&mut one).await.unwrap(),
        PassOutcome::NothingToDo
    );
    bench.free_lease().await;
    rename_table(&bench.db, "body_away", "body").await;

    // A failed ack leaves a lease to remember. It is freed here, which stands
    // in for its end.
    break_acks(&bench.db).await;
    let error = bench.pass(&mut one).await.unwrap_err();
    assert!(matches!(error, OutboxError::Database(_)), "{error:?}");
    mend_acks(&bench.db).await;
    bench.free_lease().await;
    rename_table(&bench.db, "body", "body_away").await;
    let error = bench.pass(&mut one).await.unwrap_err();
    assert!(matches!(error, OutboxError::Database(_)), "{error:?}");
    bench.hold_lease("peer", 3600).await;
    assert_eq!(
        bench.pass(&mut one).await.unwrap(),
        PassOutcome::NothingToDo
    );
    bench.free_lease().await;
    rename_table(&bench.db, "body_away", "body").await;

    assert_eq!(
        bench.pass(&mut one).await.unwrap(),
        processed(HandlerResult::Success, 1)
    );
    assert_eq!(calls.all(), [("one", "a"), ("one", "a")]);
}

/// An empty pass that cannot give its lease back holds no lease: the acquire is
/// rolled back, and the next message is handled at once.
#[cfg(feature = "sqlite")]
async fn a_failed_release_then_a_message(db: TestDb) {
    let bench = Bench::new(db).await;
    let mut calls = Calls::new();
    let mut one = leased("one", LeaseConfig::default(), calls.handler("one", 0));

    break_releases(&bench.db).await;
    let error = bench.pass(&mut one).await.unwrap_err();
    assert!(
        format!("{error:?}").contains("release refused"),
        "{error:?}"
    );
    mend_releases(&bench.db).await;
    let row = bench.lease_row().await;
    bench.publish("a").await;
    let next = bench.pass(&mut one).await.unwrap();

    assert_eq!(
        (row, next),
        (
            LeaseRow {
                processed_seq: 0,
                attempts: 0,
                last_error: None,
                locked_by: None,
                locked_until: None,
            },
            processed(HandlerResult::Success, 1)
        )
    );
    assert_eq!(calls.all(), [("one", "a")]);
}

/// An empty pass that cannot give its lease back delivered nothing, so the next
/// message reaches its handler as a first delivery.
#[cfg(feature = "sqlite")]
async fn a_failed_release_then_a_first_delivery(db: TestDb) {
    let bench = Bench::new(db).await;
    let mut calls = Calls::new();
    let mut one = leased("one", LeaseConfig::default(), calls.handler("one", 0));

    break_releases(&bench.db).await;
    let error = bench.pass(&mut one).await.unwrap_err();
    assert!(
        format!("{error:?}").contains("release refused"),
        "{error:?}"
    );
    mend_releases(&bench.db).await;
    // Stands in for the end of a lease the failed pass may have left.
    bench.free_lease().await;
    bench.publish("a").await;

    assert_eq!(
        bench.pass(&mut one).await.unwrap(),
        processed(HandlerResult::Success, 1)
    );
    assert_eq!(calls.all(), [("one", "a")]);
    assert_eq!(calls.seen[0].attempts, 0);
}

/// An empty pass whose commit fails holds no lease, so a peer's lease found by
/// the next pass is not taken for this worker's own.
///
/// The trigger breaks a deferred foreign key, which `SQLite` checks only at
/// `COMMIT`.
#[cfg(feature = "sqlite")]
async fn an_empty_pass_with_a_failed_commit(db: TestDb) {
    let bench = Bench::new(db).await;
    let mut calls = Calls::new();
    let mut one = leased("one", LeaseConfig::default(), calls.handler("one", 0));

    for sql in FK_PROBE {
        bench.db.exec(sql).await;
    }
    bench
        .db
        .exec(&format!(
            "CREATE TRIGGER {PREFIX}_commit_fails AFTER UPDATE ON {PREFIX}_processor \
             BEGIN INSERT INTO commit_child (parent_id) VALUES (999); END"
        ))
        .await;
    let error = bench.pass(&mut one).await.unwrap_err();
    assert!(
        format!("{error:?}").contains("FOREIGN KEY constraint failed"),
        "{error:?}"
    );
    bench
        .db
        .exec(&format!("DROP TRIGGER {PREFIX}_commit_fails"))
        .await;
    assert_eq!(
        bench.lease_row().await,
        LeaseRow {
            processed_seq: 0,
            attempts: 0,
            last_error: None,
            locked_by: None,
            locked_until: None,
        }
    );

    bench.hold_lease("peer", 3600).await;
    assert_eq!(
        bench.pass(&mut one).await.unwrap(),
        PassOutcome::NothingToDo
    );
    assert_eq!(calls.all(), []);
}

/// The attempts a crashed worker left belong to a message that is gone once a
/// pass finds the partition empty: the pass resets them.
async fn an_empty_pass_after_a_crash(db: TestDb) {
    let bench = Bench::new(db).await;
    let mut calls = Calls::new();
    let mut one = leased("one", LeaseConfig::default(), calls.handler("one", 0));

    bench
        .db
        .exec(&format!("UPDATE {PREFIX}_processor SET attempts = 2"))
        .await;
    assert_eq!(
        bench.pass(&mut one).await.unwrap(),
        PassOutcome::NothingToDo
    );
    assert_eq!(
        bench.lease_row().await,
        LeaseRow {
            processed_seq: 0,
            attempts: 0,
            last_error: None,
            locked_by: None,
            locked_until: None,
        }
    );
    assert_eq!(calls.all(), []);
}

/// A lease another worker holds is not waited out: the pass has nothing to do,
/// whether this worker never held the partition or gave its own lease back or
/// lost it before.
async fn a_lease_of_a_peer(db: TestDb) {
    let bench = Bench::new(db).await;
    let script = Script::new(&bench.db.db);
    let worker = || leased("one", SHORT_LEASE, Handler(Arc::clone(&script)));

    bench.hold_lease("peer", 3600).await;
    let fresh = bench.pass(&mut worker()).await.unwrap();
    bench.free_lease().await;
    assert_eq!(fresh, PassOutcome::NothingToDo);

    // How the worker's own pass ended, and what the next one came to with the
    // peer's lease in place.
    let mut seen = Vec::new();
    for payload in [
        None,
        Some("ok"),
        Some("reject"),
        Some("steal"),
        Some("retry"),
    ] {
        if let Some(payload) = payload {
            bench.publish(payload).await;
        }
        let mut one = worker();
        let own = bench.pass(&mut one).await.unwrap();
        bench.hold_lease("peer", 3600).await;
        let refused = bench.pass(&mut one).await.unwrap();
        bench.free_lease().await;
        // The stolen message is still the head; it must go before the next one.
        if payload == Some("steal") {
            assert_eq!(
                bench.pass(&mut one).await.unwrap(),
                processed(HandlerResult::Success, 1)
            );
        }
        seen.push((payload, own, refused));
    }
    assert_eq!(
        seen,
        [
            (None, PassOutcome::NothingToDo, PassOutcome::NothingToDo),
            (
                Some("ok"),
                processed(HandlerResult::Success, 1),
                PassOutcome::NothingToDo
            ),
            (
                Some("reject"),
                processed(HandlerResult::Success, 1),
                PassOutcome::NothingToDo
            ),
            (
                Some("steal"),
                PassOutcome::NothingToDo,
                PassOutcome::NothingToDo
            ),
            (
                Some("retry"),
                processed(
                    HandlerResult::Retry {
                        reason: "message handler returned Retry".to_owned(),
                    },
                    0
                ),
                PassOutcome::NothingToDo
            ),
        ]
    );
}

/// Answers `Ok` to the second delivery of a message and `Retry` to the others.
#[cfg(feature = "sqlite")]
struct OkSecond;

#[cfg(feature = "sqlite")]
#[async_trait::async_trait]
impl LeasedMessageHandler for OkSecond {
    async fn handle(&self, msg: &OutboxMessage) -> MessageResult {
        if msg.attempts == 1 {
            MessageResult::Ok
        } else {
            MessageResult::Retry
        }
    }
}

/// The processor answers a pass refused by its own lease with `Backoff`, the
/// one wait no wake ends, and that pass leaves the handler's `Retry` streak
/// alone: the `Retry` before it waits 1 s, the one after it 2 s.
#[cfg(feature = "sqlite")]
async fn a_processor_refused_by_its_own_lease(db: TestDb) {
    let bench = Bench::new(db).await;
    let partition_id = bench.partition_id;
    let mut processor = PartitionProcessor::new(
        leased("one", SHORT_LEASE, OkSecond),
        partition_id,
        WorkerTuning::processor_default().retry_base(Duration::from_secs(1)),
        bench.db.db.clone(),
        &bench.outbox,
    );
    let retried = ProcessorReport {
        partition_id,
        messages_processed: 1,
        handler_result: HandlerResult::Retry {
            reason: "message handler returned Retry".to_owned(),
        },
    };
    bench.publish("a").await;

    assert_eq!(
        processor.execute(&bench.cancel).await.unwrap(),
        Directive::Backoff(Duration::from_secs(1), retried.clone())
    );
    break_acks(&bench.db).await;
    let error = processor.execute(&bench.cancel).await.unwrap_err();
    assert!(matches!(error, OutboxError::Database(_)), "{error:?}");
    mend_acks(&bench.db).await;

    let refused = processor.execute(&bench.cancel).await.unwrap();
    let Directive::Backoff(left, report) = refused else {
        panic!("{refused:?}");
    };
    assert!(
        left > Duration::ZERO && left <= Duration::from_secs(5),
        "{left:?}"
    );
    assert_eq!(
        report,
        ProcessorReport {
            partition_id,
            messages_processed: 0,
            handler_result: HandlerResult::Success,
        }
    );
    tokio::time::sleep(left).await;
    assert_eq!(
        processor.execute(&bench.cancel).await.unwrap(),
        Directive::Backoff(Duration::from_secs(2), retried)
    );
}

/// Lock contention in a sequencer pass is a partition error like any other:
/// it is counted, and the partition cools down before it is tried again.
///
/// Lock contention is recognised by its message text
/// (`contention::is_retryable_contention`), so a trigger that raises `SQLite`'s
/// busy message stands in for a real busy lock, which needs a database file
/// and a second connection holding the write lock. Claiming the partition's
/// new messages deletes them from the incoming table, where the trigger fires.
#[cfg(feature = "sqlite")]
async fn sequencer_lock_contention(db: TestDb) {
    let recorder = Recorder::new();
    let outbox = sampled_outbox(&db, &recorder, &[("c", 1)]).await;
    let [partition] = outbox.partition_ids_for_queue("c")[..] else {
        panic!("one partition");
    };
    let conn = db.db.conn().unwrap();
    outbox
        .enqueue(&conn, record("c", 0, "x"))
        .await
        .unwrap()
        .discard();
    let prioritizer = Arc::new(SharedPrioritizer::new());
    let mut sequencer = Sequencer::new(
        OutboxConfig::default().sequencer,
        Arc::clone(&outbox),
        db.db.clone(),
        Arc::clone(&prioritizer),
    );
    let cancel = CancellationToken::new();

    db.exec(&format!(
        "CREATE TRIGGER {PREFIX}_busy BEFORE DELETE ON {PREFIX}_incoming \
         BEGIN SELECT RAISE(ABORT, 'database is locked (code: 5)'); END"
    ))
    .await;
    prioritizer.push_dirty(partition);
    let failed = sequencer.execute(&cancel).await.unwrap();
    assert_eq!(
        failed,
        Directive::Proceed(SequencerReport {
            partition_id: partition,
            rows_claimed: 0,
        })
    );
    assert_eq!(worker_errors(&recorder.read(), "sequencer"), 1);
    // Cooling: pending, and not eligible yet. A partition put back without a
    // cooldown would be eligible at once.
    let Some((cooling, wait)) = prioritizer.next_deferred() else {
        panic!("the partition is pending");
    };
    assert_eq!(cooling, partition);
    assert!(wait > Duration::ZERO, "the partition is eligible at once");

    db.exec(&format!("DROP TRIGGER {PREFIX}_busy")).await;
    let claimed = tokio::time::timeout(BOUND, async {
        loop {
            match sequencer.execute(&cancel).await.unwrap() {
                Directive::Sleep(wait, _) => tokio::time::sleep(wait).await,
                other => break other,
            }
        }
    })
    .await
    .expect("the partition is tried again once it has cooled down");
    assert_eq!(
        claimed,
        Directive::Proceed(SequencerReport {
            partition_id: partition,
            rows_claimed: 1,
        })
    );
    assert_eq!(worker_errors(&recorder.read(), "sequencer"), 1);
}

/// A drain that fails after its first chunk reports the messages of that chunk:
/// the chunk is committed.
async fn a_failed_drain_counts_its_chunks(db: TestDb) {
    let recorder = Recorder::new();
    let outbox = sampled_outbox(&db, &recorder, &[("v", 1)]).await;
    let [partition] = outbox.partition_ids_for_queue("v")[..] else {
        panic!("one partition");
    };
    for seq in 1..=3 {
        db.outgoing(partition, seq, 0, 0).await;
    }
    // Message 3 is not handled and uses the body of message 2, so the foreign
    // key refuses the second chunk.
    db.exec(&format!(
        "UPDATE {PREFIX}_outgoing SET body_id = body_id - 1 WHERE seq = 3"
    ))
    .await;
    db.exec(&format!(
        "UPDATE {PREFIX}_processor SET processed_seq = 2 WHERE partition_id = {partition}"
    ))
    .await;
    db.exec(&format!(
        "UPDATE {PREFIX}_vacuum_counter SET counter = 1 WHERE partition_id = {partition}"
    ))
    .await;

    let cancel = CancellationToken::new();
    let vacuum = VacuumTask::new(
        db.db.clone(),
        outbox.statements_arc(),
        1,
        CollectableTraces::new(),
    );
    let poke = Arc::new(Notify::new());
    let builder =
        WorkerBuilder::<VacuumReport>::new("vacuum", cancel.clone()).notifier(Arc::clone(&poke));
    let worker = outbox.metrics().listen_vacuum(builder).build(vacuum);
    let vacuuming = tokio::spawn(worker.run());
    poke.notify_one();
    let failed = [("outbox", PREFIX), ("worker", "vacuum")];
    let s = recorder
        .wait_for(Duration::from_secs(10), |s| {
            s.count(WORKER_ERRORS, &failed) >= 1
        })
        .await;
    assert_eq!(s.count(WORKER_ERRORS, &failed), 1);
    assert_eq!(s.count(VACUUMED, &[("outbox", PREFIX)]), 1, "{s:#?}");
    cancel.cancel();
    vacuuming.await.unwrap();
}

/// A parallel pass deletes a message that this pass has selected: this pass
/// counts only the messages it deleted itself, and drains the partition to its
/// end. Not on `SQLite`, where only one of the two passes can write.
async fn a_parallel_pass_counts_its_own_messages(db: TestDb) {
    let recorder = Recorder::new();
    let outbox = sampled_outbox(&db, &recorder, &[("v", 1)]).await;
    let [partition] = outbox.partition_ids_for_queue("v")[..] else {
        panic!("one partition");
    };
    for seq in 1..=3 {
        db.outgoing(partition, seq, 0, 0).await;
    }
    db.exec(&format!(
        "UPDATE {PREFIX}_processor SET processed_seq = 3 WHERE partition_id = {partition}"
    ))
    .await;
    db.exec(&format!(
        "UPDATE {PREFIX}_vacuum_counter SET counter = 1 WHERE partition_id = {partition}"
    ))
    .await;

    let parallel = db.db.begin_tx().await.unwrap();
    parallel
        .execute_raw(Statement::from_string(
            db.backend(),
            format!("DELETE FROM {PREFIX}_outgoing WHERE partition_id = {partition} AND seq = 1"),
        ))
        .await
        .unwrap();

    let (logged, log) = db.logged_connection().await;
    let statements = outbox.statements_arc();
    let select = statements.vacuum().cleanup().select_outgoing_chunk.clone();
    let mut vacuum = VacuumTask::new(logged, statements, 2, CollectableTraces::new());
    let pass = tokio::spawn(async move {
        let done = vacuum.execute(&CancellationToken::new()).await.unwrap();
        done.payload().clone()
    });
    // The pass has message 1 in its chunk and cannot delete it yet.
    let deadline = Instant::now() + Duration::from_secs(10);
    while !log.lock().unwrap().contains(&select) {
        assert!(Instant::now() < deadline, "the pass never selected a chunk");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    parallel.commit().await.unwrap();

    let report: VacuumReport = pass.await.unwrap();
    assert_eq!(report.drain_errors, 0, "{report:?}");
    assert_eq!(report.rows_deleted, 2, "{report:?}");
}

/// Another instance handles the message: it has no commit stamp, so its
/// delivery lag starts from the row, apart from the lags of the commit clock.
async fn another_instance_measures_from_the_row(db: TestDb) {
    let ours = Recorder::new();
    let theirs = Recorder::new();
    // Enqueues and never runs a worker.
    let enqueuer = sampled_outbox(&db, &ours, &[("shared", 1)]).await;
    let conn = db.db.conn().unwrap();
    enqueuer
        .enqueue(&conn, record("shared", 0, "ok"))
        .await
        .unwrap()
        .fire();
    let handle = start(&db, &theirs, PREFIX, "shared", 1, Duration::ZERO).await;
    let shared = q(PREFIX, "shared");
    let s = theirs
        .wait_for(Duration::from_secs(20), |s| s.delivered(&shared).0 >= 1)
        .await;
    let by = |clock| {
        s.histogram(DELIVERY_LAG, &with(PREFIX, "shared", "clock", clock))
            .0
    };
    assert_eq!((by("commit"), by("row")), (0, 1), "{s:#?}");
    assert_eq!(
        s.count(LAG_UNSTAMPED, &with(PREFIX, "shared", "lag", "delivery")),
        1
    );
    assert_eq!(ours.read().count(ENQUEUED, &shared), 1);
    handle.stop().await;
}

/// A handle sequences every dirty partition of its tables, also one of a queue
/// that only another handle registered (a rolling update that adds a queue).
/// The miss is counted, under the fallback queue name.
async fn foreign_partition_counts_its_miss(db: TestDb) {
    let recorder = Recorder::new();
    let ours = sampled_outbox(&db, &recorder, &[("ours", 1)]).await;
    let theirs = sampled_outbox(&db, &recorder, &[("theirs", 1)]).await;
    let conn = db.db.conn().unwrap();
    theirs
        .enqueue(&conn, record("theirs", 0, "x"))
        .await
        .unwrap()
        .fire();

    let prioritizer = Arc::new(SharedPrioritizer::new());
    let mut sequencer = Sequencer::new(
        OutboxConfig::default().sequencer,
        Arc::clone(&ours),
        db.db.clone(),
        Arc::clone(&prioritizer),
    );
    reconcile_dirty(&ours, &db.db, &prioritizer).await;
    sequencer.execute(&CancellationToken::new()).await.unwrap();

    let s = recorder.read();
    let miss = |queue| s.count(LAG_UNSTAMPED, &with(PREFIX, queue, "lag", "sequencing"));
    assert_eq!(miss("_unregistered"), 1, "{s:#?}");
    assert_eq!((miss("ours"), miss("theirs")), (0, 0));
}

/// A collection during a pass may have read the samples that the pass is about
/// to replace, so its request outlives the pass: the next wake samples again.
/// Without a new collection there is no further pass.
async fn a_collection_during_a_pass_is_answered(db: TestDb) {
    let recorder = Recorder::new();
    let outbox = sampled_outbox(&db, &recorder, &[("once", 1)]).await;
    let collect = Arc::new(Mutex::new(Some(recorder.provider.clone())));
    let queries = Arc::new(AtomicI64::new(0));
    let (during, counted) = (Arc::clone(&collect), Arc::clone(&queries));
    let incoming = OutboxStatements::new(db.backend(), &OutboxTables::default())
        .gauges()
        .incoming_count()
        .to_owned();
    let pool = crate::connect_db_with_metric_callback(&db.url, db.opts.clone(), move |info| {
        if info.statement.sql == incoming {
            counted.fetch_add(1, Ordering::SeqCst);
            // Another whole collection, while the pass runs.
            if let Some(provider) = during.lock().unwrap().take() {
                provider.force_flush().unwrap();
            }
        }
    })
    .await
    .unwrap();
    let mut sampler = GaugeSampler::new(Arc::clone(&outbox), pool, Duration::from_secs(30));
    let cancel = CancellationToken::new();

    recorder.read();
    sampler.execute(&cancel).await.unwrap();
    assert!(collect.lock().unwrap().is_none(), "collected mid-pass");
    assert_eq!(queries.load(Ordering::SeqCst), 1);
    sampler.execute(&cancel).await.unwrap();
    assert_eq!(queries.load(Ordering::SeqCst), 2, "the second collection");
    sampler.execute(&cancel).await.unwrap();
    assert_eq!(queries.load(Ordering::SeqCst), 2, "no third collection");
}

/// Interval zero: no sampler runs, so no gauge series exists, while the
/// counters and histograms still record.
async fn sampling_off(db: TestDb) {
    let recorder = Recorder::new();
    let handle = start(&db, &recorder, PREFIX, "quiet", 1, Duration::ZERO).await;
    let conn = db.db.conn().unwrap();
    handle
        .outbox()
        .enqueue(&conn, record("quiet", 0, "ok"))
        .await
        .unwrap()
        .fire();
    let s = recorder
        .wait_for(Duration::from_secs(10), |s| {
            s.count(HANDLED, &with(PREFIX, "quiet", "result", "ok")) == 1
        })
        .await;
    let disabled_tasks = handle.task_count();
    let s2 = recorder.read();
    for gauge in GAUGES {
        assert!(!s.has(gauge) && !s2.has(gauge), "{gauge}: {s2:#?}");
    }
    assert_eq!(s2.count(ENQUEUED, &q(PREFIX, "quiet")), 1);
    assert_eq!(s2.delivered(&q(PREFIX, "quiet")).0, 1);
    handle.stop().await;
    // Positive control: a nonzero interval adds exactly the sampler task.
    // This detects ZERO accidentally becoming the default even before any
    // timer fires; it does not depend on the sampler's startup jitter.
    let enabled = start(&db, &recorder, PREFIX, "quiet", 1, Duration::from_secs(30)).await;
    assert_eq!(enabled.task_count(), disabled_tasks + 1);
    enabled.stop().await;
}

/// The lags start when the enqueuing transaction commits, not when the
/// message is written: a slow transaction does not count as delivery time.
async fn lag_starts_at_commit(db: TestDb) {
    const HELD: Duration = Duration::from_millis(1500);
    let recorder = Recorder::new();
    let handle = start(&db, &recorder, PREFIX, "slow", 1, Duration::ZERO).await;
    let outbox = Arc::clone(handle.outbox());
    let about_to_commit = in_transaction::<_, Instant, anyhow::Error>(&db.db, |tx| {
        Box::pin(async move {
            let wake = outbox.enqueue(tx, record("slow", 0, "ok")).await?;
            // The transaction stays open well after the write.
            tokio::time::sleep(HELD).await;
            Ok((Instant::now(), wake))
        })
    })
    .await
    .unwrap();

    let slow = q(PREFIX, "slow");
    let s = recorder
        .wait_for(Duration::from_secs(10), |s| s.delivered(&slow).0 == 1)
        .await;
    // Everything from the commit to the handler's ack happened since. A lag
    // that counted the open transaction too would be longer by up to `HELD`.
    let since_commit = about_to_commit.elapsed().as_secs_f64();
    let (_, delivery, _) = s.delivered(&slow);
    let (sequencings, sequencing, _) = s.histogram(SEQUENCING_LAG, &slow);
    assert_eq!(sequencings, 1);
    assert!(
        delivery <= since_commit,
        "delivery lag {delivery}s of {since_commit}s since the commit counts the {HELD:?} the \
         transaction stayed open"
    );
    assert!(sequencing <= delivery, "{sequencing}s > {delivery}s");
    handle.stop().await;
}

// ----------------------------------------------------------------------
// What counts as an enqueue's commit
// ----------------------------------------------------------------------

/// The queue of a [`CommitProbe`]: the one the transaction-exit helpers of the
/// `SQLite` tests enqueue to.
const COMMITS: &str = "q";

/// Ids of messages, sent out of a transaction body that does not return them.
type SeenIds = Arc<Mutex<Vec<i64>>>;

/// An outbox that is never started, so no sequencer takes a commit stamp or a
/// wake before the test looks.
struct CommitProbe {
    recorder: Recorder,
    outbox: Arc<Outbox>,
    prioritizer: Arc<SharedPrioritizer>,
}

impl CommitProbe {
    /// Shared, because a transaction body owns what it captures.
    async fn new(db: &TestDb) -> Arc<Self> {
        let recorder = Recorder::new();
        let outbox = sampled_outbox(db, &recorder, &[(COMMITS, 2)]).await;
        let prioritizer = Arc::new(SharedPrioritizer::new());
        outbox.prioritizer.set(Arc::clone(&prioritizer)).ok();
        Arc::new(Self {
            recorder,
            outbox,
            prioritizer,
        })
    }

    async fn enqueue<C: crate::secure::DBRunner>(
        &self,
        runner: &C,
        partition: u32,
    ) -> Result<Wake, anyhow::Error> {
        Ok(self
            .outbox
            .enqueue(runner, record(COMMITS, partition, "x"))
            .await?)
    }

    /// Messages counted as enqueued so far.
    fn enqueued(&self) -> u64 {
        self.recorder.read().count(ENQUEUED, &q(PREFIX, COMMITS))
    }

    /// How many of `ids` hold a commit stamp. Sequences them, as the sequencer
    /// would, so it takes their stamps.
    fn take_stamps(&self, ids: &[i64]) -> u64 {
        let lag = || {
            let s = self.recorder.read();
            (
                s.histogram(SEQUENCING_LAG, &q(PREFIX, COMMITS)).0,
                s.count(LAG_UNSTAMPED, &with(PREFIX, COMMITS, "lag", "sequencing")),
            )
        };
        let (stamped, unstamped) = lag();
        let partition = self.outbox.all_partition_ids()[0];
        self.outbox
            .metrics()
            .partition(partition)
            .unwrap()
            .sequenced(partition, 0, ids.iter().copied());
        let (stamped_now, unstamped_now) = lag();
        assert_eq!(
            (stamped_now - stamped) + (unstamped_now - unstamped),
            u64::try_from(ids.len()).unwrap(),
            "each message has a stamp or a fallback"
        );
        stamped_now - stamped
    }

    /// The partitions woken since the last call, in order.
    fn woken(&self) -> Vec<i64> {
        let mut woken = Vec::new();
        while let Some(guard) = self.prioritizer.take() {
            woken.push(guard.partition_id());
            guard.processed();
        }
        woken.sort_unstable();
        woken
    }

    /// Run `step`, whose messages `ids` must then each be counted and stamped
    /// once, or not at all.
    async fn expect<Fut>(&self, what: &str, counted: bool, step: impl FnOnce() -> Fut)
    where
        Fut: Future<Output = Vec<i64>>,
    {
        let before = self.enqueued();
        let ids = step().await;
        assert!(!ids.is_empty(), "{what}: the step enqueued");
        let expected = if counted {
            u64::try_from(ids.len()).unwrap()
        } else {
            0
        };
        assert_eq!(self.enqueued() - before, expected, "{what}: counted");
        assert_eq!(self.take_stamps(&ids), expected, "{what}: stamped");
        // Its stamps are taken: nothing may put one back.
        assert_eq!(self.take_stamps(&ids), 0, "{what}: stamped again");
    }
}

fn raw_ids(wake: &Wake) -> Vec<i64> {
    wake.ids().iter().map(|id| id.0).collect()
}

/// A toolkit transaction counts and stamps its enqueues once, when it commits,
/// with no call from the caller; a handle fired by hand, before the commit or
/// after it, adds nothing, and neither does merging handles.
async fn toolkit_commit_counts_once(db: TestDb) {
    let probe = CommitProbe::new(&db).await;
    let expected_partitions = probe.outbox.partition_ids_for_queue(COMMITS);

    probe
        .expect("a commit", true, || async {
            let before = probe.enqueued();
            let body = Arc::clone(&probe);
            let (ids, kept) = db
                .db
                .transaction_ref_mapped::<_, _, anyhow::Error>(move |tx| {
                    Box::pin(async move {
                        let early = body.enqueue(tx, 0).await?;
                        let mut ids = raw_ids(&early);
                        // By hand and too early: a deferred handle does nothing.
                        early.fire();
                        let mut kept = body.enqueue(tx, 1).await?;
                        let batch = Records::to(COMMITS)
                            .payload_type("text/plain")
                            .push(0, b"y".to_vec())
                            .push(1, b"z".to_vec())
                            .build()?;
                        kept += body.outbox.enqueue_batch(tx, batch).await?;
                        ids.extend(raw_ids(&kept));
                        assert_eq!(
                            body.enqueued(),
                            before,
                            "nothing is counted before the commit"
                        );
                        Ok((ids, kept))
                    })
                })
                .await
                .unwrap();
            assert_eq!(ids.len(), 4);
            assert_eq!(probe.enqueued() - before, 4, "the commit counted them");
            assert_eq!(probe.woken(), expected_partitions, "the commit fired");
            // As a caller written for the manual contract still does.
            kept.fire();
            assert!(probe.woken().is_empty(), "the handle wakes nothing");
            ids
        })
        .await;

    // `in_transaction` fires whatever handle its closure returns.
    let seen = SeenIds::default();
    probe
        .expect("in_transaction", true, || async {
            let (body, sink) = (Arc::clone(&probe), Arc::clone(&seen));
            in_transaction::<_, (), anyhow::Error>(&db.db, move |tx| {
                Box::pin(async move {
                    let wake = body.enqueue(tx, 0).await?;
                    sink.lock().unwrap().extend(raw_ids(&wake));
                    Ok(((), wake))
                })
            })
            .await
            .unwrap();
            seen.lock().unwrap().clone()
        })
        .await;
}

/// `discard()` on a deferred handle cancels its wake alone: the transaction
/// commits its message all the same, so the message is counted and stamped
/// once, like the one whose handle was kept.
async fn discarded_handle_of_a_commit(db: TestDb) {
    let probe = CommitProbe::new(&db).await;
    let [_, kept_partition] = probe.outbox.partition_ids_for_queue(COMMITS)[..] else {
        panic!("two partitions");
    };
    probe
        .expect("a discarded and a kept handle", true, || async {
            let body = Arc::clone(&probe);
            db.db
                .transaction_ref_mapped::<_, _, anyhow::Error>(move |tx| {
                    Box::pin(async move {
                        let discarded = body.enqueue(tx, 0).await?;
                        let mut ids = raw_ids(&discarded);
                        discarded.discard();
                        ids.extend(raw_ids(&body.enqueue(tx, 1).await?));
                        Ok(ids)
                    })
                })
                .await
                .unwrap()
        })
        .await;
    assert_eq!(
        probe.woken(),
        [kept_partition],
        "the discarded handle's wake is cancelled"
    );
}

/// The statements that make a commit itself fail, where the database has
/// deferred constraints.
const FK_PROBE: [&str; 2] = [
    "CREATE TABLE commit_parent (id BIGINT PRIMARY KEY)",
    "CREATE TABLE commit_child (parent_id BIGINT NOT NULL \
     REFERENCES commit_parent (id) DEFERRABLE INITIALLY DEFERRED)",
];

/// A transaction that does not commit counts and stamps nothing: a failed
/// body, a failed commit, a future dropped half-way, and each attempt that a
/// retry rolled back.
async fn uncommitted_counts_nothing(db: TestDb) {
    let probe = CommitProbe::new(&db).await;

    probe
        .expect("a failed body", false, || async {
            let seen = SeenIds::default();
            let (body, sink) = (Arc::clone(&probe), Arc::clone(&seen));
            db.db
                .transaction_ref_mapped::<_, (), anyhow::Error>(move |tx| {
                    Box::pin(async move {
                        let wake = body.enqueue(tx, 0).await?;
                        sink.lock().unwrap().extend(raw_ids(&wake));
                        // By hand, for rows that are about to go.
                        wake.fire();
                        anyhow::bail!("roll back")
                    })
                })
                .await
                .unwrap_err();
            seen.lock().unwrap().clone()
        })
        .await;

    // MySQL has no deferred constraints, so no commit fails on demand there.
    if db.backend() != DbBackend::MySql {
        for sql in FK_PROBE {
            db.exec(sql).await;
        }
        probe
            .expect("a failed commit", false, || async {
                let seen = SeenIds::default();
                let (body, sink) = (Arc::clone(&probe), Arc::clone(&seen));
                let backend = db.backend();
                let error = db
                    .db
                    .transaction_ref_mapped::<_, (), anyhow::Error>(move |tx| {
                        Box::pin(async move {
                            let wake = body.enqueue(tx, 0).await?;
                            sink.lock().unwrap().extend(raw_ids(&wake));
                            tx.tx
                                .execute_raw(Statement::from_string(
                                    backend,
                                    "INSERT INTO commit_child (parent_id) VALUES (999)",
                                ))
                                .await?;
                            sink.lock().unwrap().push(i64::MAX);
                            Ok(())
                        })
                    })
                    .await;
                assert!(error.is_err(), "the commit is refused");
                let mut ids = seen.lock().unwrap().clone();
                assert_eq!(ids.pop(), Some(i64::MAX), "the body ran to its end");
                ids
            })
            .await;
    }

    probe
        .expect("a dropped future", false, || async {
            let seen = SeenIds::default();
            let (body, sink) = (Arc::clone(&probe), Arc::clone(&seen));
            let enqueued = Arc::new(Notify::new());
            let reached = Arc::clone(&enqueued);
            let transaction = db
                .db
                .transaction_ref_mapped::<_, (), anyhow::Error>(move |tx| {
                    Box::pin(async move {
                        let wake = body.enqueue(tx, 0).await?;
                        sink.lock().unwrap().extend(raw_ids(&wake));
                        reached.notify_one();
                        std::future::pending().await
                    })
                });
            tokio::select! {
                _ = transaction => panic!("the transaction never ends"),
                () = enqueued.notified() => {}
            }
            seen.lock().unwrap().clone()
        })
        .await;
    assert!(probe.woken().is_empty(), "nothing committed, nothing woken");

    retried_attempts(&db, &probe).await;
}

/// Two attempts roll back and the third commits: its message alone counts.
async fn retried_attempts(db: &TestDb, probe: &Arc<CommitProbe>) {
    let contention = match db.backend() {
        DbBackend::Postgres => "could not serialize access due to concurrent update",
        DbBackend::MySql => "Deadlock found when trying to get lock (40001)",
        _ => "(code: 5) database is locked",
    };
    let rolled_back = SeenIds::default();
    probe
        .expect("the attempt that commits", true, || async {
            let attempts = Arc::new(AtomicI64::new(0));
            let shared = (Arc::clone(probe), Arc::clone(&rolled_back), attempts);
            db.db
                .transaction_with_retry(
                    crate::secure::TxConfig::default(),
                    |error: &anyhow::Error| error.downcast_ref::<sea_orm::DbErr>(),
                    move |tx| {
                        let (body, sink, attempts) = shared.clone();
                        Box::pin(async move {
                            let wake = body.enqueue(tx, 0).await?;
                            let ids = raw_ids(&wake);
                            if attempts.fetch_add(1, Ordering::SeqCst) < 2 {
                                sink.lock().unwrap().extend(ids);
                                return Err(sea_orm::DbErr::Custom(contention.to_owned()).into());
                            }
                            Ok(ids)
                        })
                    },
                )
                .await
                .unwrap()
        })
        .await;
    let rolled_back = rolled_back.lock().unwrap().clone();
    assert_eq!(rolled_back.len(), 2, "two attempts rolled back");
    assert_eq!(probe.take_stamps(&rolled_back), 0, "rolled back: stamped");
}

/// A live wake is the caller's to report: each message counts once, when the
/// handle that carries it fires, and a toolkit commit around it adds nothing.
async fn live_wakes_count_at_their_fire(db: TestDb) {
    let probe = CommitProbe::new(&db).await;
    let live = || {
        // An owned connection: a `DbConn` borrows its `Db`, and the toolkit
        // refuses to open one inside a transaction.
        crate::secure::SecureConn {
            conn: db.db.sea_internal(),
        }
    };

    for fired in [true, false] {
        let settle = |wake: Wake| {
            let ids = raw_ids(&wake);
            if fired {
                wake.fire();
            } else {
                wake.discard();
            }
            ids
        };
        let step = |path: &str| format!("{path}, fired: {fired}");

        probe
            .expect(&step("a connection"), fired, || async {
                let before = probe.enqueued();
                let conn = db.db.conn().unwrap();
                let wake = probe.enqueue(&conn, 0).await.unwrap();
                assert_eq!(probe.enqueued(), before, "not before the fire");
                settle(wake)
            })
            .await;

        probe
            .expect(&step("a connection in a transaction"), fired, || async {
                let before = probe.enqueued();
                let (body, conn) = (Arc::clone(&probe), live());
                let wake = db
                    .db
                    .transaction_ref_mapped::<_, _, anyhow::Error>(move |_tx| {
                        Box::pin(async move { body.enqueue(&conn, 0).await })
                    })
                    .await
                    .unwrap();
                assert_eq!(probe.enqueued(), before, "not by the commit around it");
                settle(wake)
            })
            .await;

        probe
            .expect(&step("a legacy SecureTx"), fired, || async {
                let before = probe.enqueued();
                let (body, conn) = (Arc::clone(&probe), live());
                let wake = db
                    .db
                    .transaction_ref_mapped::<_, _, anyhow::Error>(move |_tx| {
                        Box::pin(async move {
                            let (_conn, wake) = conn
                                .transaction_with(|legacy| {
                                    Box::pin(async move { body.enqueue(legacy, 0).await })
                                })
                                .await;
                            wake
                        })
                    })
                    .await
                    .unwrap();
                assert_eq!(probe.enqueued(), before, "not by either commit");
                settle(wake)
            })
            .await;

        probe
            .expect(&step("an outer transaction"), fired, || async {
                let before = probe.enqueued();
                let (body, pool) = (Arc::clone(&probe), db.db.clone());
                let wake = db
                    .db
                    .transaction_ref_mapped::<_, _, anyhow::Error>(move |_inner| {
                        Box::pin(async move {
                            let outer = pool.begin_tx().await?;
                            let wake = body.enqueue(&crate::secure::DbTx { tx: &outer }, 0).await?;
                            outer.commit().await?;
                            Ok(wake)
                        })
                    })
                    .await
                    .unwrap();
                assert_eq!(probe.enqueued(), before, "not by the inner commit");
                settle(wake)
            })
            .await;
    }

    // One handle over both kinds, in both orders: the deferred message counts
    // at the commit, the live one at the fire, each with its own stamp.
    for live_first in [true, false] {
        probe
            .expect("a merged handle", true, || async {
                let before = probe.enqueued();
                let conn = db.db.conn().unwrap();
                let by_hand = probe.enqueue(&conn, 0).await.unwrap();
                let body = Arc::clone(&probe);
                let deferred = db
                    .db
                    .transaction_ref_mapped::<_, _, anyhow::Error>(move |tx| {
                        Box::pin(async move { body.enqueue(tx, 1).await })
                    })
                    .await
                    .unwrap();
                let merged = if live_first {
                    by_hand + deferred
                } else {
                    deferred + by_hand
                };
                assert_eq!(probe.enqueued() - before, 1, "the commit's own message");
                let ids = raw_ids(&merged);
                assert_eq!(ids.len(), 2);
                merged.fire();
                ids
            })
            .await;
    }
}

// ======================================================================
// SQLite
// ======================================================================

#[cfg(feature = "sqlite")]
mod on_sqlite {
    use super::*;

    #[tokio::test]
    async fn every_metric_is_recorded() {
        every_metric(sqlite("every_metric").await).await;
    }

    #[tokio::test]
    async fn a_transactional_handler_is_counted_per_batch() {
        transactional_results(sqlite("transactional").await).await;
    }

    #[tokio::test]
    async fn a_stalled_handler_ages_the_queue_and_counts_nothing() {
        stalled_handler(sqlite("stalled").await).await;
    }

    #[tokio::test]
    async fn two_prefixes_keep_their_series_apart() {
        two_outboxes(sqlite("two_outboxes").await).await;
    }

    #[tokio::test]
    async fn a_backlog_beyond_the_cap_reports_the_cap() {
        backlog_beyond_the_cap(sqlite("backlog").await).await;
    }

    #[tokio::test]
    async fn each_age_is_the_oldest_row_of_its_stage() {
        exact_ages(sqlite("exact_ages").await).await;
    }

    #[tokio::test]
    async fn a_stale_sample_is_not_reported() {
        stale_samples_end(sqlite("stale").await).await;
    }

    #[tokio::test]
    async fn a_failing_queue_does_not_freeze_the_next() {
        one_failing_queue(sqlite("failing_queue").await).await;
    }

    #[tokio::test]
    async fn no_provider_means_no_gauge_queries() {
        no_provider_no_queries(sqlite("no_provider").await).await;
    }

    #[tokio::test]
    async fn absorbed_worker_errors_are_counted_once() {
        absorbed_worker_errors(sqlite("worker_errors").await).await;
    }

    #[tokio::test]
    async fn interval_zero_runs_no_sampler() {
        sampling_off(sqlite("sampling_off").await).await;
    }

    #[tokio::test]
    async fn lags_start_at_the_commit() {
        lag_starts_at_commit(sqlite("lag_at_commit").await).await;
    }

    #[tokio::test]
    async fn an_ack_with_no_progress_after_a_takeover_is_a_lost_lease() {
        no_progress_after_a_takeover(sqlite("no_progress_takeover").await).await;
    }

    #[tokio::test]
    async fn an_expired_sample_stays_expired() {
        expired_samples_stay_expired(sqlite("expired").await).await;
    }

    #[tokio::test]
    async fn the_longest_gauge_interval_starts_and_samples() {
        longest_gauge_interval(sqlite("longest_interval").await).await;
    }

    #[tokio::test]
    async fn a_toolkit_commit_counts_and_stamps_each_message_once() {
        toolkit_commit_counts_once(sqlite("commit_counts").await).await;
    }

    #[tokio::test]
    async fn a_discarded_handle_of_a_commit_is_counted_and_not_woken() {
        discarded_handle_of_a_commit(sqlite("commit_discard").await).await;
    }

    #[tokio::test]
    async fn a_transaction_that_does_not_commit_counts_nothing() {
        uncommitted_counts_nothing(sqlite("commit_failures").await).await;
    }

    #[tokio::test]
    async fn a_live_wake_counts_once_at_its_fire() {
        live_wakes_count_at_their_fire(sqlite_with_conns("commit_live", 2).await).await;
    }

    #[tokio::test]
    async fn a_partition_of_another_handle_counts_its_sequencing_miss() {
        foreign_partition_counts_its_miss(sqlite("foreign_partition").await).await;
    }

    #[tokio::test]
    async fn every_worker_counts_its_own_failures() {
        failing_workers_are_counted(sqlite("failing_workers").await).await;
    }

    #[tokio::test]
    async fn a_failed_drain_counts_the_chunks_it_committed() {
        a_failed_drain_counts_its_chunks(sqlite("failed_drain").await).await;
    }

    #[tokio::test]
    async fn a_failed_batch_transactional_pass_is_retried_without_a_new_message() {
        a_failed_processor_pass_is_retried(
            sqlite("retried_batch_transactional").await,
            HandlerKind::BatchTransactional,
        )
        .await;
    }

    #[tokio::test]
    async fn a_failed_transactional_message_pass_is_retried_without_a_new_message() {
        a_failed_processor_pass_is_retried(
            sqlite("retried_transactional_message").await,
            HandlerKind::TransactionalMessage,
        )
        .await;
    }

    #[tokio::test]
    async fn a_failed_leased_batch_pass_is_retried_without_a_new_message() {
        a_failed_processor_pass_is_retried(
            sqlite("retried_leased_batch").await,
            HandlerKind::LeasedBatch,
        )
        .await;
    }

    #[tokio::test]
    async fn a_failed_leased_message_pass_is_retried_without_a_new_message() {
        a_failed_processor_pass_is_retried(
            sqlite("retried_leased_message").await,
            HandlerKind::LeasedMessage,
        )
        .await;
    }

    #[tokio::test]
    async fn a_failed_notifier_pass_runs_again_without_a_wakeup() {
        a_failed_notifier_pass_is_retried(sqlite("retried_notifier").await).await;
    }

    #[tokio::test]
    async fn a_failed_trace_sweeper_pass_runs_again_without_a_wakeup() {
        a_failed_trace_sweeper_pass_is_retried(sqlite("retried_trace_sweeper").await).await;
    }

    #[tokio::test]
    async fn a_failed_vacuum_pass_runs_again_without_a_wakeup() {
        a_failed_vacuum_pass_is_retried(sqlite("retried_vacuum").await).await;
    }

    #[tokio::test]
    async fn a_publish_during_a_handler_retry_wait_does_not_call_the_handler() {
        a_publish_during_a_retry_wait(sqlite("retry_wait_publish").await).await;
    }

    #[tokio::test]
    async fn the_idle_poll_does_not_shorten_a_handler_retry_wait() {
        an_idle_poll_during_a_retry_wait(sqlite("retry_wait_poll").await).await;
    }

    #[tokio::test]
    async fn a_refused_lease_does_not_restart_the_handler_backoff() {
        a_refused_lease_during_a_retry_streak(sqlite("retry_refused_lease").await).await;
    }

    #[tokio::test]
    async fn a_message_published_after_a_peer_delivered_the_head_is_delivered_when_the_wait_ends() {
        a_publish_after_a_peer_delivered_the_head(sqlite("retry_wait_peer").await).await;
    }

    #[tokio::test]
    async fn a_failed_ack_is_retried_when_the_own_lease_ends() {
        an_ack_that_fails_once(sqlite("own_lease_failed_ack").await).await;
    }

    #[tokio::test]
    async fn the_handler_is_called_at_most_once_per_lease_while_acks_fail() {
        acks_that_keep_failing(sqlite("own_lease_failing_acks").await).await;
    }

    #[tokio::test]
    async fn a_panicking_handler_is_retried_when_the_own_lease_ends() {
        a_handler_that_panics_once(sqlite("own_lease_panic").await).await;
    }

    #[tokio::test]
    async fn a_peer_can_take_the_partition_after_a_failed_ack() {
        a_peer_after_a_failed_ack(sqlite("own_lease_peer").await).await;
    }

    #[tokio::test]
    async fn an_acquire_with_a_lost_commit_answer_does_not_strand_the_partition() {
        an_acquire_with_a_lost_answer(sqlite("own_lease_lost_answer").await).await;
    }

    #[tokio::test]
    async fn a_failed_read_does_not_leave_an_own_lease_behind() {
        a_read_that_fails_after_the_acquire(sqlite("own_lease_failed_read").await).await;
    }

    #[tokio::test]
    async fn a_release_that_fails_does_not_park_the_partition() {
        a_failed_release_then_a_message(sqlite("release_fails_park").await).await;
    }

    #[tokio::test]
    async fn a_release_that_fails_does_not_count_as_a_delivery() {
        a_failed_release_then_a_first_delivery(sqlite("release_fails_attempts").await).await;
    }

    #[tokio::test]
    async fn an_empty_pass_whose_commit_fails_leaves_no_own_lease() {
        an_empty_pass_with_a_failed_commit(sqlite("empty_commit_fails").await).await;
    }

    #[tokio::test]
    async fn an_empty_pass_clears_the_attempts_that_a_crash_left() {
        an_empty_pass_after_a_crash(sqlite("empty_after_crash").await).await;
    }

    #[tokio::test]
    async fn a_lease_held_by_a_peer_still_ends_the_pass_idle() {
        a_lease_of_a_peer(sqlite("peer_lease").await).await;
    }

    #[tokio::test]
    async fn a_pass_refused_by_the_workers_own_lease_waits_without_heeding_wakes() {
        a_processor_refused_by_its_own_lease(sqlite("own_lease_refusal").await).await;
    }

    #[tokio::test]
    async fn a_lock_contention_error_in_the_sequencer_is_counted_and_cools_the_partition() {
        sequencer_lock_contention(sqlite("sequencer_contention").await).await;
    }

    #[tokio::test]
    async fn a_message_another_instance_handles_is_measured_from_the_row() {
        another_instance_measures_from_the_row(sqlite("other_instance").await).await;
    }

    #[tokio::test]
    async fn a_collection_during_a_pass_brings_another() {
        a_collection_during_a_pass_is_answered(sqlite("one_pass").await).await;
    }

    /// Each of the six `Db` transaction entry points reports its own commit,
    /// failed body and failed commit.
    #[tokio::test]
    async fn every_transaction_exit_counts_its_own_commit_alone() {
        use super::super::integration_tests::{
            TX_EXITS, fk_probe_migrations, run_tx_exit, run_tx_exit_commit_fail,
        };
        let db = sqlite("commit_exits").await;
        run_migrations_for_testing(&db.db, fk_probe_migrations())
            .await
            .unwrap();
        let probe = CommitProbe::new(&db).await;
        // More ids than the test writes: the failed runs do not tell theirs.
        let every_id: Vec<i64> = (1..=100).collect();
        for exit in TX_EXITS {
            let what = format!("{exit:?}");
            probe
                .expect(&what, true, || async {
                    let wake = run_tx_exit(&db.db, exit, &probe.outbox, 0, true).await;
                    raw_ids(&wake.unwrap())
                })
                .await;
            probe
                .expect(&format!("{what}, failed body"), false, || async {
                    let wake = run_tx_exit(&db.db, exit, &probe.outbox, 0, false).await;
                    assert!(wake.is_err());
                    every_id.clone()
                })
                .await;
            probe
                .expect(&format!("{what}, failed commit"), false, || async {
                    let wake = run_tx_exit_commit_fail(&db.db, exit, &probe.outbox).await;
                    assert!(wake.is_err());
                    every_id.clone()
                })
                .await;
        }
    }
}

// ======================================================================
// PostgreSQL
// ======================================================================

#[cfg(all(feature = "integration", feature = "pg"))]
mod on_postgres {
    use super::*;

    #[tokio::test]
    async fn every_metric_is_recorded() {
        every_metric(postgres().await).await;
    }

    #[tokio::test]
    async fn a_transactional_handler_is_counted_per_batch() {
        transactional_results(postgres().await).await;
    }

    #[tokio::test]
    async fn a_stalled_handler_ages_the_queue_and_counts_nothing() {
        stalled_handler(postgres().await).await;
    }

    #[tokio::test]
    async fn two_prefixes_keep_their_series_apart() {
        two_outboxes(postgres().await).await;
    }

    #[tokio::test]
    async fn a_backlog_beyond_the_cap_reports_the_cap() {
        backlog_beyond_the_cap(postgres().await).await;
    }

    #[tokio::test]
    async fn each_age_is_the_oldest_row_of_its_stage() {
        exact_ages(postgres().await).await;
    }

    #[tokio::test]
    async fn a_stale_sample_is_not_reported() {
        stale_samples_end(postgres().await).await;
    }

    #[tokio::test]
    async fn a_failing_queue_does_not_freeze_the_next() {
        one_failing_queue(postgres().await).await;
    }

    #[tokio::test]
    async fn no_provider_means_no_gauge_queries() {
        no_provider_no_queries(postgres().await).await;
    }

    #[tokio::test]
    async fn absorbed_worker_errors_are_counted_once() {
        absorbed_worker_errors(postgres().await).await;
    }

    #[tokio::test]
    async fn interval_zero_runs_no_sampler() {
        sampling_off(postgres().await).await;
    }

    #[tokio::test]
    async fn lags_start_at_the_commit() {
        lag_starts_at_commit(postgres().await).await;
    }

    #[tokio::test]
    async fn an_ack_with_no_progress_after_a_takeover_is_a_lost_lease() {
        no_progress_after_a_takeover(postgres().await).await;
    }

    #[tokio::test]
    async fn an_expired_sample_stays_expired() {
        expired_samples_stay_expired(postgres().await).await;
    }

    #[tokio::test]
    async fn the_longest_gauge_interval_starts_and_samples() {
        longest_gauge_interval(postgres().await).await;
    }

    #[tokio::test]
    async fn a_toolkit_commit_counts_and_stamps_each_message_once() {
        toolkit_commit_counts_once(postgres().await).await;
    }

    #[tokio::test]
    async fn a_discarded_handle_of_a_commit_is_counted_and_not_woken() {
        discarded_handle_of_a_commit(postgres().await).await;
    }

    #[tokio::test]
    async fn a_transaction_that_does_not_commit_counts_nothing() {
        uncommitted_counts_nothing(postgres().await).await;
    }

    #[tokio::test]
    async fn a_live_wake_counts_once_at_its_fire() {
        live_wakes_count_at_their_fire(postgres().await).await;
    }

    #[tokio::test]
    async fn a_partition_of_another_handle_counts_its_sequencing_miss() {
        foreign_partition_counts_its_miss(postgres().await).await;
    }

    #[tokio::test]
    async fn every_worker_counts_its_own_failures() {
        failing_workers_are_counted(postgres().await).await;
    }

    #[tokio::test]
    async fn a_failed_drain_counts_the_chunks_it_committed() {
        a_failed_drain_counts_its_chunks(postgres().await).await;
    }

    #[tokio::test]
    async fn a_failed_batch_transactional_pass_is_retried_without_a_new_message() {
        a_failed_processor_pass_is_retried(postgres().await, HandlerKind::BatchTransactional).await;
    }

    #[tokio::test]
    async fn a_failed_transactional_message_pass_is_retried_without_a_new_message() {
        a_failed_processor_pass_is_retried(postgres().await, HandlerKind::TransactionalMessage)
            .await;
    }

    #[tokio::test]
    async fn a_failed_leased_batch_pass_is_retried_without_a_new_message() {
        a_failed_processor_pass_is_retried(postgres().await, HandlerKind::LeasedBatch).await;
    }

    #[tokio::test]
    async fn a_failed_leased_message_pass_is_retried_without_a_new_message() {
        a_failed_processor_pass_is_retried(postgres().await, HandlerKind::LeasedMessage).await;
    }

    #[tokio::test]
    async fn a_failed_notifier_pass_runs_again_without_a_wakeup() {
        a_failed_notifier_pass_is_retried(postgres().await).await;
    }

    #[tokio::test]
    async fn a_failed_trace_sweeper_pass_runs_again_without_a_wakeup() {
        a_failed_trace_sweeper_pass_is_retried(postgres().await).await;
    }

    #[tokio::test]
    async fn a_failed_vacuum_pass_runs_again_without_a_wakeup() {
        a_failed_vacuum_pass_is_retried(postgres().await).await;
    }

    #[tokio::test]
    async fn a_publish_during_a_handler_retry_wait_does_not_call_the_handler() {
        a_publish_during_a_retry_wait(postgres().await).await;
    }

    #[tokio::test]
    async fn a_failed_ack_is_retried_when_the_own_lease_ends() {
        an_ack_that_fails_once(postgres().await).await;
    }

    #[tokio::test]
    async fn the_handler_is_called_at_most_once_per_lease_while_acks_fail() {
        acks_that_keep_failing(postgres().await).await;
    }

    #[tokio::test]
    async fn a_panicking_handler_is_retried_when_the_own_lease_ends() {
        a_handler_that_panics_once(postgres().await).await;
    }

    #[tokio::test]
    async fn a_peer_can_take_the_partition_after_a_failed_ack() {
        a_peer_after_a_failed_ack(postgres().await).await;
    }

    #[tokio::test]
    async fn a_failed_read_does_not_leave_an_own_lease_behind() {
        a_read_that_fails_after_the_acquire(postgres().await).await;
    }

    #[tokio::test]
    async fn an_empty_pass_clears_the_attempts_that_a_crash_left() {
        an_empty_pass_after_a_crash(postgres().await).await;
    }

    #[tokio::test]
    async fn a_lease_held_by_a_peer_still_ends_the_pass_idle() {
        a_lease_of_a_peer(postgres().await).await;
    }

    #[tokio::test]
    async fn a_parallel_vacuum_counts_a_message_once() {
        a_parallel_pass_counts_its_own_messages(postgres().await).await;
    }

    #[tokio::test]
    async fn a_message_another_instance_handles_is_measured_from_the_row() {
        another_instance_measures_from_the_row(postgres().await).await;
    }

    #[tokio::test]
    async fn a_collection_during_a_pass_brings_another() {
        a_collection_during_a_pass_is_answered(postgres().await).await;
    }
}

// ======================================================================
// MySQL
// ======================================================================

#[cfg(all(feature = "integration", feature = "mysql"))]
mod on_mysql {
    use super::*;

    #[tokio::test]
    async fn a_case_alias_cannot_register_a_second_metric_series() {
        let db = mysql().await;
        let recorder = Recorder::new();
        let outbox = sampled_outbox(&db, &recorder, &[("Orders", 2)]).await;
        let original = outbox.partition_ids_for_queue("Orders");
        outbox.register_queue(&db.db, "Orders", 2).await.unwrap();
        let error = outbox
            .register_queue(&db.db, "orders", 2)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            super::super::types::OutboxError::InvalidQueueName { .. }
        ));
        assert_eq!(outbox.partition_ids_for_queue("Orders"), original);
        assert!(outbox.partition_ids_for_queue("orders").is_empty());
        let another =
            Outbox::new_with_provider(OutboxConfig::default(), db.backend(), &recorder.provider());
        assert!(another.register_queue(&db.db, "orders", 2).await.is_err());
        drop(another);
        let mut sampler = GaugeSampler::new(outbox, db.db.clone(), Duration::from_secs(30));
        assert_eq!(sampler.sample().await.sampled, 1);
        let s = recorder.read();
        assert!(
            s.point(PENDING, &with(PREFIX, "Orders", "stage", "incoming"))
                .is_some()
        );
        assert!(
            s.point(PENDING, &with(PREFIX, "orders", "stage", "incoming"))
                .is_none()
        );
    }

    /// An older version could store the partitions of one queue under two
    /// spellings. No spelling registers such a queue, so the upgrade note in the
    /// README gives the query that finds it and the update that repairs it.
    #[tokio::test]
    async fn a_queue_stored_under_two_spellings_is_found_and_repaired() {
        let db = mysql().await;
        let recorder = Recorder::new();
        let outbox = sampled_outbox(&db, &recorder, &[("Orders", 2), ("other", 1)]).await;
        let original = outbox.partition_ids_for_queue("Orders");
        db.exec(&format!(
            "UPDATE {PREFIX}_partitions SET queue = 'orders' WHERE id = {}",
            original[1]
        ))
        .await;
        for queue in ["Orders", "orders"] {
            assert!(outbox.register_queue(&db.db, queue, 2).await.is_err());
        }

        let find = format!(
            "SELECT MIN(queue) AS queue, COUNT(DISTINCT BINARY queue) AS spellings \
             FROM {PREFIX}_partitions GROUP BY queue HAVING COUNT(DISTINCT BINARY queue) > 1"
        );
        let conn = db.db.sea_internal();
        let found = async || {
            conn.query_all_raw(Statement::from_string(DbBackend::MySql, find.clone()))
                .await
                .unwrap()
        };
        let mixed = found().await;
        assert_eq!(mixed.len(), 1);
        assert_eq!(mixed[0].try_get::<i64>("", "spellings").unwrap(), 2);

        db.exec(&format!(
            "UPDATE {PREFIX}_partitions SET queue = 'Orders' WHERE queue = 'Orders'"
        ))
        .await;
        assert!(found().await.is_empty());
        let repaired = sampled_outbox(&db, &recorder, &[("Orders", 2), ("other", 1)]).await;
        assert_eq!(repaired.partition_ids_for_queue("Orders"), original);
        assert!(repaired.register_queue(&db.db, "orders", 2).await.is_err());
    }

    #[tokio::test]
    async fn every_metric_is_recorded() {
        every_metric(mysql().await).await;
    }

    #[tokio::test]
    async fn a_transactional_handler_is_counted_per_batch() {
        transactional_results(mysql().await).await;
    }

    #[tokio::test]
    async fn a_stalled_handler_ages_the_queue_and_counts_nothing() {
        stalled_handler(mysql().await).await;
    }

    #[tokio::test]
    async fn two_prefixes_keep_their_series_apart() {
        two_outboxes(mysql().await).await;
    }

    #[tokio::test]
    async fn a_backlog_beyond_the_cap_reports_the_cap() {
        backlog_beyond_the_cap(mysql().await).await;
    }

    #[tokio::test]
    async fn each_age_is_the_oldest_row_of_its_stage() {
        exact_ages(mysql().await).await;
    }

    #[tokio::test]
    async fn a_stale_sample_is_not_reported() {
        stale_samples_end(mysql().await).await;
    }

    #[tokio::test]
    async fn a_failing_queue_does_not_freeze_the_next() {
        one_failing_queue(mysql().await).await;
    }

    #[tokio::test]
    async fn no_provider_means_no_gauge_queries() {
        no_provider_no_queries(mysql().await).await;
    }

    #[tokio::test]
    async fn absorbed_worker_errors_are_counted_once() {
        absorbed_worker_errors(mysql().await).await;
    }

    #[tokio::test]
    async fn interval_zero_runs_no_sampler() {
        sampling_off(mysql().await).await;
    }

    #[tokio::test]
    async fn lags_start_at_the_commit() {
        lag_starts_at_commit(mysql().await).await;
    }

    #[tokio::test]
    async fn an_ack_with_no_progress_after_a_takeover_is_a_lost_lease() {
        no_progress_after_a_takeover(mysql().await).await;
    }

    #[tokio::test]
    async fn an_expired_sample_stays_expired() {
        expired_samples_stay_expired(mysql().await).await;
    }

    #[tokio::test]
    async fn the_longest_gauge_interval_starts_and_samples() {
        longest_gauge_interval(mysql().await).await;
    }

    #[tokio::test]
    async fn a_toolkit_commit_counts_and_stamps_each_message_once() {
        toolkit_commit_counts_once(mysql().await).await;
    }

    #[tokio::test]
    async fn a_discarded_handle_of_a_commit_is_counted_and_not_woken() {
        discarded_handle_of_a_commit(mysql().await).await;
    }

    #[tokio::test]
    async fn a_transaction_that_does_not_commit_counts_nothing() {
        uncommitted_counts_nothing(mysql().await).await;
    }

    #[tokio::test]
    async fn a_live_wake_counts_once_at_its_fire() {
        live_wakes_count_at_their_fire(mysql().await).await;
    }

    #[tokio::test]
    async fn a_partition_of_another_handle_counts_its_sequencing_miss() {
        foreign_partition_counts_its_miss(mysql().await).await;
    }

    #[tokio::test]
    async fn every_worker_counts_its_own_failures() {
        failing_workers_are_counted(mysql().await).await;
    }

    #[tokio::test]
    async fn a_failed_drain_counts_the_chunks_it_committed() {
        a_failed_drain_counts_its_chunks(mysql().await).await;
    }

    #[tokio::test]
    async fn a_failed_batch_transactional_pass_is_retried_without_a_new_message() {
        a_failed_processor_pass_is_retried(mysql().await, HandlerKind::BatchTransactional).await;
    }

    #[tokio::test]
    async fn a_failed_transactional_message_pass_is_retried_without_a_new_message() {
        a_failed_processor_pass_is_retried(mysql().await, HandlerKind::TransactionalMessage).await;
    }

    #[tokio::test]
    async fn a_failed_leased_batch_pass_is_retried_without_a_new_message() {
        a_failed_processor_pass_is_retried(mysql().await, HandlerKind::LeasedBatch).await;
    }

    #[tokio::test]
    async fn a_failed_leased_message_pass_is_retried_without_a_new_message() {
        a_failed_processor_pass_is_retried(mysql().await, HandlerKind::LeasedMessage).await;
    }

    #[tokio::test]
    async fn a_failed_notifier_pass_runs_again_without_a_wakeup() {
        a_failed_notifier_pass_is_retried(mysql().await).await;
    }

    #[tokio::test]
    async fn a_failed_trace_sweeper_pass_runs_again_without_a_wakeup() {
        a_failed_trace_sweeper_pass_is_retried(mysql().await).await;
    }

    #[tokio::test]
    async fn a_failed_vacuum_pass_runs_again_without_a_wakeup() {
        a_failed_vacuum_pass_is_retried(mysql().await).await;
    }

    #[tokio::test]
    async fn a_publish_during_a_handler_retry_wait_does_not_call_the_handler() {
        a_publish_during_a_retry_wait(mysql().await).await;
    }

    #[tokio::test]
    async fn a_failed_ack_is_retried_when_the_own_lease_ends() {
        an_ack_that_fails_once(mysql().await).await;
    }

    #[tokio::test]
    async fn the_handler_is_called_at_most_once_per_lease_while_acks_fail() {
        acks_that_keep_failing(mysql().await).await;
    }

    #[tokio::test]
    async fn a_panicking_handler_is_retried_when_the_own_lease_ends() {
        a_handler_that_panics_once(mysql().await).await;
    }

    #[tokio::test]
    async fn a_peer_can_take_the_partition_after_a_failed_ack() {
        a_peer_after_a_failed_ack(mysql().await).await;
    }

    #[tokio::test]
    async fn a_failed_read_does_not_leave_an_own_lease_behind() {
        a_read_that_fails_after_the_acquire(mysql().await).await;
    }

    #[tokio::test]
    async fn an_empty_pass_clears_the_attempts_that_a_crash_left() {
        an_empty_pass_after_a_crash(mysql().await).await;
    }

    #[tokio::test]
    async fn a_lease_held_by_a_peer_still_ends_the_pass_idle() {
        a_lease_of_a_peer(mysql().await).await;
    }

    #[tokio::test]
    async fn a_parallel_vacuum_counts_a_message_once() {
        a_parallel_pass_counts_its_own_messages(mysql().await).await;
    }

    #[tokio::test]
    async fn a_message_another_instance_handles_is_measured_from_the_row() {
        another_instance_measures_from_the_row(mysql().await).await;
    }

    #[tokio::test]
    async fn a_collection_during_a_pass_brings_another() {
        a_collection_during_a_pass_is_answered(mysql().await).await;
    }
}
