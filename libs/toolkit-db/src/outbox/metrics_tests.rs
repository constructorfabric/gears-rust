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
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use opentelemetry::metrics::{Meter, MeterProvider as _};
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, SdkMeterProvider};
use sea_orm::{ConnectionTrait, DatabaseExecutor, DbBackend, Statement};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use toolkit_taskward::{WorkerAction as _, WorkerBuilder};

use super::metrics::names::{
    BATCH_SIZE, DEAD_LETTERED, DEAD_LETTERS, DELIVERY_LAG, ENQUEUED, HANDLED, HANDLER_DURATION,
    LAG_UNSTAMPED, LEASE_LOST, OLDEST_DEAD_LETTER_AGE, OLDEST_PENDING_AGE, OLDEST_RETRY_AGE,
    PENDING, RETRYING_PARTITIONS, SEQUENCING_LAG, WORKER_ERRORS,
};
use super::metrics::{GaugeSampler, Worker};
use super::prioritizer::SharedPrioritizer;
use super::statements::{GAUGE_COUNT_CAP, OutboxStatements};
use super::tables::OutboxTables;
use super::types::OutboxConfig;
use super::workers::reconciler::reconcile_dirty;
use super::workers::sequencer::{Sequencer, SequencerReport};
use super::workers::vacuum::{CollectableTraces, VacuumReport, VacuumTask};
use super::{
    HandlerResult, LeasedMessageHandler, MessageResult, Outbox, OutboxHandle, OutboxMessage,
    Partitions, Record, TransactionalMessageHandler, Wake, WorkerTuning, in_transaction,
    outbox_migrations, outbox_migrations_with_prefix,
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

// ======================================================================
// Reading the metrics back
// ======================================================================

/// A meter provider whose exports land in memory.
struct Recorder {
    provider: SdkMeterProvider,
    exporter: InMemoryMetricExporter,
}

impl Recorder {
    fn new() -> Self {
        let exporter = InMemoryMetricExporter::default();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();
        Self { provider, exporter }
    }

    fn meter(&self) -> Meter {
        self.provider.meter("outbox-metrics-test")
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
    let opts = crate::ConnectOpts {
        max_conns: Some(1),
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
        .meter(recorder.meter())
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
    // A first collection: from here on the lags have their commit stamps.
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
    // A retry's soft sleep ends at any wakeup its processor gets, so the
    // retried call may run more than once; each run counts both messages.
    let retried_calls = s.histogram(HANDLER_DURATION, &retry).0;
    assert!(retried_calls >= 1);
    assert_eq!(
        s.count(HANDLED, &retry),
        2 * retried_calls,
        "each retried call held two messages"
    );
    assert_eq!(s.count(HANDLED, &reject), 1);
    assert_eq!(s.count(DEAD_LETTERED, &orders), 1);
    assert_eq!(s.count(LEASE_LOST, &orders), 1);

    // Histograms.
    let (delivered, _, slowest) = s.histogram(DELIVERY_LAG, &orders);
    assert_eq!(delivered, 5, "one delivery lag per message handled ok");
    assert!(slowest < 30.0, "delivery lag {slowest}s");
    let (sequenced, _, _) = s.histogram(SEQUENCING_LAG, &orders);
    assert_eq!(sequenced, 8, "every signalled message was sequenced here");
    for lag in ["sequencing", "delivery"] {
        assert_eq!(
            s.count(LAG_UNSTAMPED, &with(PREFIX, "orders", "lag", lag)),
            0,
            "one process enqueued, sequenced and handled every message: {lag}"
        );
    }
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
            ["outbox", "queue", "result", "stage", "worker", "lag"].contains(&key.as_str()),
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
        .meter(recorder.meter())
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
    assert_eq!(s.count(DEAD_LETTERED, &ledger), 1);
    assert_eq!(s.histogram(DELIVERY_LAG, &ledger).0, 2);
    assert_eq!(
        s.histogram(HANDLER_DURATION, &reject).0,
        1,
        "a transactional call answers for its batch"
    );
    assert_eq!(s.count(DEAD_LETTERS, &ledger), 1);
    assert_eq!(s.count(RETRYING_PARTITIONS, &ledger), 1);
    assert_eq!(s.count(LEASE_LOST, &ledger), 0);
    // One call of two messages (partition 0) and one per call of one.
    let calls = [&ok, &retry, &reject]
        .iter()
        .map(|result| s.histogram(HANDLER_DURATION, *result).0)
        .sum::<u64>();
    let (batches, messages, largest) = s.histogram(BATCH_SIZE, &ledger);
    assert_eq!(batches, calls, "one batch size per handler call");
    assert!(
        (largest - 2.0).abs() < f64::EPSILON,
        "largest batch {largest}"
    );
    #[allow(clippy::cast_precision_loss, reason = "small test counts")]
    let expected = (calls + 1) as f64;
    assert!(
        (messages - expected).abs() < f64::EPSILON,
        "{messages} messages in {calls} calls"
    );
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
        assert_eq!(s.histogram(DELIVERY_LAG, &stuck).0, 0);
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
    assert_eq!(s.histogram(DELIVERY_LAG, &q(PREFIX, "events")).0, 1);
    assert_eq!(s.histogram(DELIVERY_LAG, &q(OTHER, "events")).0, 2);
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
    let outbox = Arc::new(Outbox::new_with_meter(
        OutboxConfig::default(),
        db.backend(),
        &recorder.meter(),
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
/// queries probe an index, and one sample stays fast.
async fn backlog_beyond_the_cap(db: TestDb) {
    let recorder = Recorder::new();
    // `idle` has no rows: its gauges must not read the backlog of `bulk`.
    let outbox = sampled_outbox(&db, &recorder, &[("bulk", 2), ("idle", 1)]).await;
    let [first, second] = outbox.partition_ids_for_queue("bulk")[..] else {
        panic!("two partitions");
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
            let bound = if queue == "bulk" && gauge.ends_with("count") {
                cap_rows
            } else {
                100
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
    assert!(
        took < Duration::from_millis(500),
        "one sample over {rows} rows per table took {took:?}"
    );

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

/// Whether a plan reads more than `bound` rows in one node (the rows it
/// returns per loop, and on `PostgreSQL` the rows it filtered out). `SQLite`
/// reports no rows: there, a plan reads the backlog when it scans a message
/// table or searches one through an index other than its partition index.
fn reads_the_backlog(backend: DbBackend, plan: &[String], bound: u64) -> bool {
    let number = |text: &str| -> u64 {
        let digits: String = text
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        // Rows per loop: PostgreSQL prints a fraction, as in `rows=0.50`.
        digits
            .split('.')
            .next()
            .and_then(|whole| whole.parse().ok())
            .unwrap_or(0)
    };
    plan.iter().any(|line| {
        let line = line.trim().trim_start_matches("->").trim_start();
        if backend == DbBackend::Sqlite {
            let uses = |alias: &str, index: &str| {
                line.starts_with(&format!("SEARCH {alias} ")) && !line.contains(index)
            };
            return ["i", "d", "o", "b"].iter().any(|alias| {
                line == format!("SCAN {alias}") || line.starts_with(&format!("SCAN {alias} "))
            }) || uses("i", &format!("idx_{PREFIX}_incoming_partition"))
                || uses("d", &format!("idx_{PREFIX}_dl_open"));
        }
        let returned = line
            .split_once("(actual")
            .and_then(|(_, actual)| actual.split_once("rows=").map(|(_, rows)| number(rows)));
        let removed = line
            .strip_prefix("Rows Removed by Filter: ")
            .or_else(|| line.strip_prefix("Rows Removed by Join Filter: "))
            .map(number);
        returned.max(removed).is_some_and(|rows| rows > bound)
    })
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

/// A sample older than three intervals is not reported, and the series ends.
async fn stale_samples_end(db: TestDb) {
    let recorder = Recorder::new();
    let outbox = sampled_outbox(&db, &recorder, &[("stale", 1)]).await;
    let mut sampler = GaugeSampler::new(
        Arc::clone(&outbox),
        db.db.clone(),
        Duration::from_millis(100),
    );
    assert_eq!(sampler.sample().await.sampled, 1);
    let outgoing = with(PREFIX, "stale", "stage", "outgoing");
    assert!(recorder.read().point(PENDING, &outgoing).is_some());
    tokio::time::sleep(Duration::from_millis(400)).await;
    let s = recorder.read();
    for gauge in GAUGES {
        assert!(!s.has(gauge), "{gauge} reported a stale sample: {s:#?}");
    }
}

/// A queue whose sample fails is counted against the sampler and keeps no
/// series; the next queue is sampled all the same.
async fn one_failing_queue(db: TestDb) {
    let recorder = Recorder::new();
    let outbox = sampled_outbox(&db, &recorder, &[("a-broken", 1), ("b-healthy", 1)]).await;
    let [broken] = outbox.partition_ids_for_queue("a-broken")[..] else {
        panic!("one partition");
    };
    // The outgoing count overflows a 64-bit integer.
    db.exec(&format!(
        "UPDATE {PREFIX}_partitions SET sequence = {} WHERE id = {broken}",
        i64::MAX
    ))
    .await;
    db.exec(&format!(
        "UPDATE {PREFIX}_processor SET processed_seq = -1 WHERE partition_id = {broken}"
    ))
    .await;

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
        .meter(recorder.meter())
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

/// The failures a worker absorbs itself are counted once each: the
/// sequencer's partition errors, the reconciler's failed discovery, and the
/// partitions a vacuum pass fails to drain.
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
    let errors = |s: &Snapshot, worker: &str| {
        s.count(WORKER_ERRORS, &[("outbox", PREFIX), ("worker", worker)])
    };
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
    let builder = WorkerBuilder::<SequencerReport>::new("sequencer", cancel.clone())
        .notifier(prioritizer.notifier());
    let worker = outbox
        .metrics()
        .listen(builder, Worker::Sequencer)
        .build(sequencer);
    db.exec(&rename("outgoing", "", "_away")).await;
    let sequencing = tokio::spawn(worker.run());
    prioritizer.push_dirty(a);
    prioritizer.wake_sequencers();
    recorder
        .wait_for(Duration::from_secs(10), |s| errors(s, "sequencer") >= 1)
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(errors(&recorder.read(), "sequencer"), 1);
    db.exec(&rename("outgoing", "_away", "")).await;

    // The reconciler counts a failed discovery itself.
    db.exec(&rename("incoming", "", "_away")).await;
    reconcile_dirty(&outbox, &db.db, &prioritizer).await;
    assert_eq!(errors(&recorder.read(), "reconciler"), 1);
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
        .wait_for(Duration::from_secs(10), |s| errors(s, "vacuum") >= 2)
        .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let s = recorder.read();
    assert_eq!(errors(&s, "vacuum"), 2, "one pass, two partitions");
    db.exec(&rename("processor", "_away", "")).await;

    for worker in ["processor", "sampler", "notifier"] {
        assert_eq!(errors(&s, worker), 0, "{worker}");
    }
    cancel.cancel();
    sequencing.await.unwrap();
    vacuuming.await.unwrap();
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
    // Longer than a sampler started with the outbox would take to report.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let s2 = recorder.read();
    for gauge in GAUGES {
        assert!(!s.has(gauge) && !s2.has(gauge), "{gauge}: {s2:#?}");
    }
    assert_eq!(s2.count(ENQUEUED, &q(PREFIX, "quiet")), 1);
    assert_eq!(s2.histogram(DELIVERY_LAG, &q(PREFIX, "quiet")).0, 1);
    handle.stop().await;
}

/// The lags start when the enqueuing transaction commits, not when the
/// message is written: a slow transaction does not count as delivery time.
async fn lag_starts_at_commit(db: TestDb) {
    const HELD: Duration = Duration::from_millis(1500);
    let recorder = Recorder::new();
    let handle = start(&db, &recorder, PREFIX, "slow", 1, Duration::ZERO).await;
    let outbox = Arc::clone(handle.outbox());
    in_transaction::<_, (), anyhow::Error>(&db.db, |tx| {
        Box::pin(async move {
            let wake = outbox.enqueue(tx, record("slow", 0, "ok")).await?;
            // The transaction stays open well after the write.
            tokio::time::sleep(HELD).await;
            Ok(((), wake))
        })
    })
    .await
    .unwrap();

    let slow = q(PREFIX, "slow");
    let s = recorder
        .wait_for(Duration::from_secs(10), |s| {
            s.histogram(DELIVERY_LAG, &slow).0 == 1
        })
        .await;
    let (_, delivery, _) = s.histogram(DELIVERY_LAG, &slow);
    let (sequencings, sequencing, _) = s.histogram(SEQUENCING_LAG, &slow);
    assert_eq!(sequencings, 1);
    assert!(
        delivery < HELD.as_secs_f64() / 2.0,
        "delivery lag {delivery}s counts the {HELD:?} the transaction stayed open"
    );
    assert!(sequencing <= delivery, "{sequencing}s > {delivery}s");
    handle.stop().await;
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
    async fn a_backlog_beyond_the_cap_reports_the_cap_quickly() {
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
    async fn a_backlog_beyond_the_cap_reports_the_cap_quickly() {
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
}

// ======================================================================
// MySQL
// ======================================================================

#[cfg(all(feature = "integration", feature = "mysql"))]
mod on_mysql {
    use super::*;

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
    async fn a_backlog_beyond_the_cap_reports_the_cap_quickly() {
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
}
