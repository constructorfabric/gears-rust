//! The metrics with the `otel` feature.
//!
//! Counters and histograms are updated where the pipeline already is: when an
//! enqueue's commit is reported ([`Tally::fire`], by its toolkit transaction or
//! by its live wake), after the sequencer's commit, and after the processor's
//! ack commits. An update is one series lookup and an instrument call; the lags
//! add a commit stamp (below).
//! Gauges are observable: a collection reads the last sample that
//! [`GaugeSampler`] took, and the sampler queries the database only when a
//! collection has asked since its last sample, so a no-op meter provider (which
//! never collects) causes no query at all.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use opentelemetry::metrics::{AsyncInstrument, Counter, Histogram, Meter, MeterProvider};
use opentelemetry::{InstrumentationScope, KeyValue, global};
use sea_orm::{ConnectionTrait, Statement, TryGetable, Value};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use toolkit_taskward::{Directive, WorkerAction, WorkerBuilder, WorkerListener};

use super::super::batch::Rejection;
use super::super::core::Outbox;
use super::super::handler::{HandlerResult, OutboxMessage};
use super::super::types::{OutboxError, OutboxMessageId};
use super::super::workers::vacuum::VacuumReport;
use super::{SCOPE, Worker, attr, names};
use crate::Db;

/// Bucket boundaries, in seconds, of the lag and duration histograms: from 5 ms
/// to an hour in 13 buckets, so a queue that is minutes behind still has a
/// meaningful percentile at a bounded series count. 30 s is the default lease:
/// calls that run up to it must not share a bucket with calls of a minute.
const SECONDS_BOUNDARIES: &[f64] = &[
    0.005, 0.025, 0.1, 0.25, 0.5, 1.0, 2.5, 10.0, 30.0, 60.0, 300.0, 3600.0,
];

/// Bucket boundaries of the batch-size histogram: 11 buckets.
const BATCH_BOUNDARIES: &[f64] = &[1.0, 2.0, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0];

/// Shards of a queue's commit clock, each behind its own lock, so enqueuers,
/// sequencers and processors of one queue rarely wait for each other.
const CLOCK_SHARDS: usize = 8;

/// Stamps one generation of a shard holds before it rotates: seven eighths of
/// 1024, so its map never grows past 1024 slots (about 33 KB). Two
/// generations are kept, so a queue's clock never holds more than
/// `2 * CLOCK_SHARDS * SHARD_GENERATION` (14,336) stamps, in about 0.5 MB.
const SHARD_GENERATION: usize = 896;

/// A sample older than this many sampling periods is not reported.
const STALE_AFTER_PERIODS: u32 = 3;

impl Worker {
    const fn label(self) -> &'static str {
        match self {
            Self::Sequencer => attr::worker::SEQUENCER,
            Self::Processor => attr::worker::PROCESSOR,
            Self::Vacuum => attr::worker::VACUUM,
            Self::Reconciler => attr::worker::RECONCILER,
            Self::Notifier => attr::worker::NOTIFIER,
            Self::RetryReporter => attr::worker::RETRY_REPORTER,
            Self::TraceSweeper => attr::worker::TRACE_SWEEPER,
            Self::Sampler => attr::worker::SAMPLER,
        }
    }
}

/// What the handler made of a message, as [`attr::RESULT`] reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    Ok,
    Retry,
    Reject,
}

impl Fate {
    const ALL: [Self; 3] = [Self::Ok, Self::Retry, Self::Reject];

    const fn of(result: &HandlerResult) -> Self {
        match result {
            HandlerResult::Success => Self::Ok,
            HandlerResult::Retry { .. } => Self::Retry,
            HandlerResult::Reject { .. } => Self::Reject,
        }
    }

    const fn index(self) -> usize {
        match self {
            Self::Ok => 0,
            Self::Retry => 1,
            Self::Reject => 2,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Ok => attr::result::OK,
            Self::Retry => attr::result::RETRY,
            Self::Reject => attr::result::REJECT,
        }
    }
}

/// Which lag a sample without a stamp belongs to, by index into
/// [`QueueAttributes::unstamped`].
const SEQUENCING: usize = 0;
const DELIVERY: usize = 1;

/// The clock a delivery lag starts from, by index into
/// [`QueueAttributes::clocks`].
const COMMIT_CLOCK: usize = 0;
const ROW_CLOCK: usize = 1;

/// The counters and histograms, shared by every queue of one outbox.
struct Instruments {
    enqueued: Counter<u64>,
    handled: Counter<u64>,
    dead_lettered: Counter<u64>,
    lease_lost: Counter<u64>,
    worker_errors: Counter<u64>,
    lag_unstamped: Counter<u64>,
    vacuumed: Counter<u64>,
    delivery_lag: Histogram<f64>,
    sequencing_lag: Histogram<f64>,
    handler_duration: Histogram<f64>,
    batch_size: Histogram<u64>,
}

impl Instruments {
    fn new(meter: &Meter) -> Self {
        let seconds = |name: &'static str, description: &'static str| {
            meter
                .f64_histogram(name)
                .with_unit("s")
                .with_description(description)
                .with_boundaries(SECONDS_BOUNDARIES.to_vec())
                .build()
        };
        let counter = |name: &'static str, unit: &'static str, description: &'static str| {
            meter
                .u64_counter(name)
                .with_unit(unit)
                .with_description(description)
                .build()
        };
        Self {
            enqueued: counter(
                names::ENQUEUED,
                "{message}",
                "Messages enqueued, counted at their commit.",
            ),
            handled: counter(
                names::HANDLED,
                "{message}",
                "Messages whose handler outcome was committed, by result.",
            ),
            dead_lettered: counter(
                names::DEAD_LETTERED,
                "{message}",
                "Messages moved to the dead-letter table.",
            ),
            lease_lost: counter(
                names::LEASE_LOST,
                "{lease}",
                "Leases that expired before the ack and that another processor took; their messages are delivered again.",
            ),
            worker_errors: counter(
                names::WORKER_ERRORS,
                "{error}",
                "Failed passes of the outbox's background workers.",
            ),
            lag_unstamped: counter(
                names::LAG_UNSTAMPED,
                "{sample}",
                "Lag samples without a commit stamp: no sequencing lag, a delivery lag from the row's timestamp.",
            ),
            vacuumed: counter(
                names::VACUUMED,
                "{message}",
                "Handled messages that the vacuum deleted.",
            ),
            delivery_lag: seconds(
                names::DELIVERY_LAG,
                "Time from an enqueue to the commit of the handler's ok, by the clock it starts from.",
            ),
            sequencing_lag: seconds(
                names::SEQUENCING_LAG,
                "Time from the commit of an enqueue to the commit of its sequence number.",
            ),
            handler_duration: seconds(
                names::HANDLER_DURATION,
                "One handler call, by what the call answered.",
            ),
            batch_size: meter
                .u64_histogram(names::BATCH_SIZE)
                .with_unit("{message}")
                .with_description("Messages handed to one handler call.")
                .with_boundaries(BATCH_BOUNDARIES.to_vec())
                .build(),
        }
    }
}

// ======================================================================
// The commit clock
// ======================================================================

/// A message's place in the commit clock: before the sequencer, by its
/// incoming id; after, by its partition and sequence number, which is how the
/// processor knows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Stamp {
    Incoming(i64),
    Outgoing { partition_id: i64, seq: i64 },
}

impl Stamp {
    /// The shard the stamp lives in: the top bits of a multiplicative hash.
    fn shard(self) -> usize {
        let key = match self {
            Self::Incoming(id) => id.cast_unsigned(),
            Self::Outgoing { partition_id, seq } => {
                seq.cast_unsigned() ^ partition_id.cast_unsigned().rotate_left(32)
            }
        };
        let top = key.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (u64::BITS - CLOCK_SHARDS.ilog2());
        usize::try_from(top).unwrap_or_default()
    }
}

/// Nanoseconds since [`Shared::epoch`]: a stamp's time, in 8 bytes.
type ClockTime = u64;

type StampMap = HashMap<Stamp, ClockTime, foldhash::fast::RandomState>;

/// When this process saw each enqueue of one queue commit.
///
/// Neither a portable nor a cheap commit timestamp exists in the database (a
/// row's default timestamp is taken when the row is written, or when its
/// transaction began), so the lags start from the instant the enqueue's commit
/// is reported: by its toolkit transaction right after the commit, or by its
/// live wake's fire. A stamp follows its message from the sequencer to the
/// processor and is dropped once the message is handled or dead-lettered.
///
/// Bounded and lossy: each shard keeps two generations of
/// [`SHARD_GENERATION`] stamps and drops the older one when the newer fills.
/// A message without a stamp (another instance enqueued or sequenced it, the
/// process restarted, its stamp rotated out, or its commit was reported after
/// the sequencer had taken it, or never) has no sequencing lag, and its
/// delivery lag starts at the row's `created_at`; both are counted in
/// [`names::LAG_UNSTAMPED`].
struct CommitClock {
    shards: [Mutex<Generations>; CLOCK_SHARDS],
}

#[derive(Default)]
struct Generations {
    current: StampMap,
    previous: StampMap,
}

impl Default for CommitClock {
    fn default() -> Self {
        Self {
            shards: std::array::from_fn(|_| Mutex::default()),
        }
    }
}

impl CommitClock {
    fn lock(&self, shard: usize) -> MutexGuard<'_, Generations> {
        // The clock is a lossy cache: no invariant holds between its entries
        // or its two maps, so whatever a panic left in a shard is a valid
        // state to go on from.
        self.shards[shard]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn insert(&self, stamp: Stamp, at: ClockTime) {
        self.lock(stamp.shard()).insert(stamp, at);
    }

    fn take(&self, stamp: Stamp) -> Option<ClockTime> {
        self.lock(stamp.shard()).take(stamp)
    }

    /// Stamp every id with `at`, each shard locked once.
    fn insert_all(&self, ids: &[OutboxMessageId], at: ClockTime) {
        if let [id] = ids {
            self.insert(Stamp::Incoming(id.0), at);
            return;
        }
        for shard in 0..CLOCK_SHARDS {
            let mut guard = None;
            for id in ids {
                let stamp = Stamp::Incoming(id.0);
                if stamp.shard() == shard {
                    guard
                        .get_or_insert_with(|| self.lock(shard))
                        .insert(stamp, at);
                }
            }
        }
    }
}

impl Generations {
    fn insert(&mut self, stamp: Stamp, at: ClockTime) {
        if self.current.len() >= SHARD_GENERATION {
            // Keep the allocation: the dropped generation becomes the new one.
            std::mem::swap(&mut self.current, &mut self.previous);
            self.current.clear();
        }
        self.current.insert(stamp, at);
    }

    fn take(&mut self, stamp: Stamp) -> Option<ClockTime> {
        self.current
            .remove(&stamp)
            .or_else(|| self.previous.remove(&stamp))
    }
}

// ======================================================================
// One outbox, one queue
// ======================================================================

/// A provider's identity is its shared allocation, not an opaque `Meter`.
type Provider = dyn MeterProvider + Send + Sync;
type Registries = Vec<(Weak<Provider>, Weak<GaugeRegistry>)>;
static REGISTRIES: Mutex<Registries> = Mutex::new(Vec::new());

/// One set of callbacks per provider and outbox instrumentation scope. The SDK
/// owns the callbacks; they own this registry, which only weakly holds the
/// boards of outboxes. Neither a stopped outbox nor a failed start is retained
/// by the SDK. A callback holds a board while it reports, and a board does not
/// own the provider: the last owner's drop shuts the provider down and waits for
/// the reader thread, which runs the callback.
#[derive(Default)]
struct GaugeRegistry {
    boards: Mutex<Vec<Weak<Board>>>,
}

impl GaugeRegistry {
    fn for_provider(provider: &Arc<Provider>) -> Arc<Self> {
        // Each update is a retain or push; a panic cannot leave a partial entry.
        let mut registries = REGISTRIES.lock().unwrap_or_else(PoisonError::into_inner);
        registries.retain(|(p, r)| p.strong_count() > 0 && r.strong_count() > 0);
        let key = Arc::downgrade(provider);
        if let Some(registry) = registries
            .iter()
            .find_map(|(p, r)| p.ptr_eq(&key).then(|| r.upgrade()).flatten())
        {
            return registry;
        }
        let registry = Arc::new(Self::default());
        let meter = provider.meter_with_scope(InstrumentationScope::builder(SCOPE).build());
        Board::observe(&registry, &meter);
        registries.push((key, Arc::downgrade(&registry)));
        registry
    }

    fn boards(&self) -> MutexGuard<'_, Vec<Weak<Board>>> {
        self.boards.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn register(&self, board: &Arc<Board>) {
        let mut boards = self.boards();
        boards.retain(|board| board.strong_count() > 0);
        boards.push(Arc::downgrade(board));
    }

    fn live(&self) -> Vec<Arc<Board>> {
        let mut boards = self.boards();
        let live = boards.iter().filter_map(Weak::upgrade).collect();
        boards.retain(|board| board.strong_count() > 0);
        live
    }
}

/// What every queue of one outbox shares. Gauge callbacks see its board alone.
struct Shared {
    instruments: Instruments,
    outbox: KeyValue,
    /// The origin of every [`ClockTime`].
    epoch: Instant,
    /// Keeps the registry reusable even when a no-op provider drops callbacks.
    registry: Arc<GaugeRegistry>,
    /// Keep a custom provider alive for the lifetime of its instruments.
    _provider: Arc<Provider>,
    board: Arc<Board>,
}

impl Shared {
    fn now(&self) -> ClockTime {
        u64::try_from(self.epoch.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let own = Arc::downgrade(&self.board);
        self.registry.boards().retain(|board| !board.ptr_eq(&own));
    }
}

fn seconds_between(earlier: ClockTime, later: ClockTime) -> f64 {
    Duration::from_nanos(later.saturating_sub(earlier)).as_secs_f64()
}

/// The metrics of one outbox: its instruments and its queues' series. Created
/// with the outbox; queues join as they are registered.
pub struct OutboxMetrics {
    shared: Arc<Shared>,
    queues: DashMap<String, QueueMetrics>,
    partitions: DashMap<i64, QueueMetrics>,
    /// Where a partition that no queue of this outbox registered counts: never
    /// sampled, and named so no queue can take the name.
    unregistered: QueueMetrics,
}

/// The `queue` of [`OutboxMetrics::unregistered`]: queue names start with an
/// alphanumeric, so no registered queue shares it.
const UNREGISTERED: &str = "_unregistered";

impl OutboxMetrics {
    /// Instruments from the global meter provider's meter, scope [`SCOPE`].
    /// Takes the provider installed at the time of the call.
    #[must_use]
    pub fn new(prefix: &str) -> Self {
        Self::with_provider(&global::meter_provider(), prefix)
    }

    /// Instruments from `provider`, labelled with the outbox's table prefix.
    /// Reuse the same provider `Arc` across starts to reuse gauge callbacks.
    #[must_use]
    pub fn with_provider(provider: &Arc<Provider>, prefix: &str) -> Self {
        let registry = GaugeRegistry::for_provider(provider);
        let meter = provider.meter_with_scope(InstrumentationScope::builder(SCOPE).build());
        let shared = Arc::new(Shared {
            instruments: Instruments::new(&meter),
            outbox: KeyValue::new(attr::OUTBOX, prefix.to_owned()),
            epoch: Instant::now(),
            registry: registry.clone(),
            _provider: provider.clone(),
            board: Arc::default(),
        });
        registry.register(&shared.board);
        let unregistered = QueueMetrics::new(Arc::clone(&shared), UNREGISTERED);
        Self {
            shared,
            queues: DashMap::new(),
            partitions: DashMap::new(),
            unregistered,
        }
    }

    /// Add a registered queue and its partitions, and return its series.
    /// Idempotent.
    pub fn register(&self, queue: &str, partition_ids: &[i64]) -> QueueMetrics {
        let series = self
            .queues
            .entry(queue.to_owned())
            .or_insert_with(|| QueueMetrics::new(Arc::clone(&self.shared), queue))
            .value()
            .clone();
        for &id in partition_ids {
            self.partitions.insert(id, series.clone());
        }
        series
    }

    /// The series of the queue a registered partition belongs to.
    #[must_use]
    pub fn partition(&self, partition_id: i64) -> Option<QueueMetrics> {
        self.partitions
            .get(&partition_id)
            .map(|series| series.value().clone())
    }

    /// Like [`Self::partition`], for the workers: a partition that this outbox
    /// did not register counts under the queue `_unregistered` rather than not
    /// at all. The sequencer meets one when another instance on the same tables
    /// registered a queue that this one does not know; a processor is only ever
    /// built for a registered partition.
    #[must_use]
    pub fn partition_or_unregistered(&self, partition_id: i64) -> QueueMetrics {
        self.partition(partition_id)
            .unwrap_or_else(|| self.unregistered.clone())
    }

    /// Every registered queue, by name.
    fn queues(&self) -> Vec<QueueMetrics> {
        let mut queues: Vec<_> = self
            .queues
            .iter()
            .map(|series| series.value().clone())
            .collect();
        queues.sort_unstable_by(|a, b| a.0.attributes.name.cmp(&b.0.attributes.name));
        queues
    }

    /// Count one failed pass of `worker` that the worker itself absorbed.
    pub fn worker_error(&self, worker: Worker) {
        self.worker_errors(worker).count(1);
    }

    fn worker_errors(&self, worker: Worker) -> WorkerErrors {
        WorkerErrors {
            counter: self.shared.instruments.worker_errors.clone(),
            attributes: [
                self.shared.outbox.clone(),
                KeyValue::new(attr::WORKER, worker.label()),
            ],
        }
    }

    /// `builder` with a listener that counts the failed passes of `worker`.
    #[must_use]
    pub fn listen<P: Send + Sync + 'static>(
        &self,
        builder: WorkerBuilder<P>,
        worker: Worker,
    ) -> WorkerBuilder<P> {
        builder.listener(self.worker_errors(worker))
    }

    /// The vacuum's builder with a listener that also counts the messages a
    /// pass deleted and the partitions it failed to drain.
    #[must_use]
    pub fn listen_vacuum(
        &self,
        builder: WorkerBuilder<VacuumReport>,
    ) -> WorkerBuilder<VacuumReport> {
        builder.listener(VacuumPasses {
            errors: self.worker_errors(Worker::Vacuum),
            vacuumed: self.shared.instruments.vacuumed.clone(),
            attributes: [self.shared.outbox.clone()],
        })
    }
}

/// The attribute sets of one queue, built once.
struct QueueAttributes {
    name: String,
    /// `outbox`, `queue`.
    queue: [KeyValue; 2],
    /// `outbox`, `queue`, `result`, by [`Fate::index`].
    results: [[KeyValue; 3]; 3],
    /// `outbox`, `queue`, `stage`: incoming, then outgoing.
    stages: [[KeyValue; 3]; 2],
    /// `outbox`, `queue`, `lag`: [`SEQUENCING`], then [`DELIVERY`].
    unstamped: [[KeyValue; 3]; 2],
    /// `outbox`, `queue`, `clock`: [`COMMIT_CLOCK`], then [`ROW_CLOCK`].
    clocks: [[KeyValue; 3]; 2],
}

impl QueueAttributes {
    fn new(outbox: &KeyValue, name: &str) -> Self {
        let queue = [outbox.clone(), KeyValue::new(attr::QUEUE, name.to_owned())];
        let with = |key: &'static str, value: &'static str| {
            [
                queue[0].clone(),
                queue[1].clone(),
                KeyValue::new(key, value),
            ]
        };
        Self {
            name: name.to_owned(),
            results: Fate::ALL.map(|fate| with(attr::RESULT, fate.label())),
            stages: [
                with(attr::STAGE, attr::stage::INCOMING),
                with(attr::STAGE, attr::stage::OUTGOING),
            ],
            unstamped: [
                with(attr::LAG, attr::lag::SEQUENCING),
                with(attr::LAG, attr::lag::DELIVERY),
            ],
            clocks: [
                with(attr::CLOCK, attr::clock::COMMIT),
                with(attr::CLOCK, attr::clock::ROW),
            ],
            queue,
        }
    }
}

struct QueueInner {
    shared: Arc<Shared>,
    attributes: Arc<QueueAttributes>,
    clock: CommitClock,
}

/// The series of one queue, and its commit clock. A handle: clones share it.
#[derive(Clone)]
pub struct QueueMetrics(Arc<QueueInner>);

impl std::fmt::Debug for QueueMetrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("QueueMetrics")
            .field(&self.0.attributes.name)
            .finish()
    }
}

/// When a handler call started.
#[derive(Clone, Copy)]
pub struct CallStart(Instant);

impl QueueMetrics {
    fn new(shared: Arc<Shared>, name: &str) -> Self {
        let attributes = Arc::new(QueueAttributes::new(&shared.outbox, name));
        Self(Arc::new(QueueInner {
            shared,
            attributes,
            clock: CommitClock::default(),
        }))
    }

    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    fn instruments(&self) -> &Instruments {
        &self.0.shared.instruments
    }

    /// An enqueue of `ids` committed.
    fn committed(&self, ids: &[OutboxMessageId]) {
        let inner = &*self.0;
        inner.shared.instruments.enqueued.add(
            u64::try_from(ids.len()).unwrap_or(u64::MAX),
            &inner.attributes.queue,
        );
        inner.clock.insert_all(ids, inner.shared.now());
    }

    /// The sequencer committed `incoming` (in order) as `first_seq + 1`,
    /// `first_seq + 2`, ... of `partition_id`.
    pub fn sequenced(
        &self,
        partition_id: i64,
        first_seq: i64,
        incoming: impl ExactSizeIterator<Item = i64>,
    ) {
        let inner = &*self.0;
        let instruments = &inner.shared.instruments;
        let mut unstamped = 0_u64;
        let now = inner.shared.now();
        for (seq, id) in (first_seq.saturating_add(1)..).zip(incoming) {
            // Each stamp is taken and put back under its own shard's lock,
            // and recorded with no lock held.
            if let Some(at) = inner.clock.take(Stamp::Incoming(id)) {
                inner
                    .clock
                    .insert(Stamp::Outgoing { partition_id, seq }, at);
                instruments
                    .sequencing_lag
                    .record(seconds_between(at, now), &inner.attributes.queue);
            } else {
                unstamped += 1;
            }
        }
        if unstamped > 0 {
            instruments
                .lag_unstamped
                .add(unstamped, &inner.attributes.unstamped[SEQUENCING]);
        }
    }

    /// A handler call is about to start. A method, so the call site is the
    /// same with the metrics off, where it reads no clock.
    #[must_use]
    #[allow(clippy::unused_self, reason = "the same call as without the feature")]
    pub fn call_started(&self) -> CallStart {
        CallStart(Instant::now())
    }

    /// One handler call over `batch` messages ended with `result`, or was
    /// abandoned (`None`: dropped at the lease deadline or at shutdown, so the
    /// batch is delivered again, which reads as `retry`). The result is what
    /// the call answered, whether or not its ack then commits.
    pub fn handler_call(&self, started: CallStart, batch: usize, result: Option<&HandlerResult>) {
        let fate = result.map_or(Fate::Retry, Fate::of);
        let attributes = &self.0.attributes;
        let instruments = self.instruments();
        instruments.handler_duration.record(
            started.0.elapsed().as_secs_f64(),
            &attributes.results[fate.index()],
        );
        instruments
            .batch_size
            .record(u64::try_from(batch).unwrap_or(u64::MAX), &attributes.queue);
    }

    /// A transactional ack committed: every message of the batch shares the
    /// handler's result.
    pub fn acked_batch(&self, msgs: &[OutboxMessage], result: &HandlerResult) {
        let fate = Fate::of(result);
        self.acked(msgs, |_| Some(fate));
    }

    /// A leased ack committed. Counts each message as the ack wrote it: a
    /// message the handler rejected is dead-lettered whatever the result; the
    /// rest of the `processed` prefix is done, and the messages after it take
    /// the result (left for a later pass after `Success`). The prefix is the
    /// ack's: on `Success` and `Retry` a `processed` beyond the batch advances
    /// nothing (like `processed_advance_seq`), on `Reject` it covers the batch.
    pub fn acked_leased(
        &self,
        msgs: &[OutboxMessage],
        result: &HandlerResult,
        processed: u32,
        rejections: &[Rejection],
    ) {
        let len = msgs.len();
        let processed = usize::try_from(processed).unwrap_or(usize::MAX);
        let within = if processed <= len { processed } else { 0 };
        let (prefix, tail) = match result {
            HandlerResult::Success => (within, None),
            HandlerResult::Retry { .. } => (within, Some(Fate::Retry)),
            HandlerResult::Reject { .. } => (processed.min(len), Some(Fate::Reject)),
        };
        // The rejected positions, indexed once: a lookup per message, not a
        // scan of the rejections. No allocation when nothing was rejected.
        let mut rejected = Vec::new();
        if !rejections.is_empty() {
            rejected.resize(len, false);
            for rejection in rejections {
                if let Some(slot) = rejected.get_mut(rejection.index) {
                    *slot = true;
                }
            }
        }
        self.acked(msgs, |index| {
            if rejected.get(index) == Some(&true) {
                Some(Fate::Reject)
            } else if index < prefix {
                Some(Fate::Ok)
            } else {
                tail
            }
        });
    }

    /// Count what an ack committed for each message, and the delivery lag of
    /// each one handled `ok`.
    fn acked(&self, msgs: &[OutboxMessage], fate: impl Fn(usize) -> Option<Fate>) {
        let inner = &*self.0;
        let instruments = &inner.shared.instruments;
        let now = inner.shared.now();
        let mut counts = [0_u64; 3];
        let mut unstamped = 0_u64;
        let mut wall = None;
        for (index, msg) in msgs.iter().enumerate() {
            let Some(fate) = fate(index) else { continue };
            counts[fate.index()] += 1;
            if fate == Fate::Retry {
                // Still on its way: the stamp waits for the next attempt.
                continue;
            }
            let stamp = inner.clock.take(Stamp::Outgoing {
                partition_id: msg.partition_id,
                seq: msg.seq,
            });
            if fate == Fate::Ok {
                let (lag, clock) = stamp.map_or_else(
                    || {
                        // No stamp: the row's own timestamp, taken by the
                        // database when it was written (PostgreSQL: when its
                        // transaction began), against this process's clock.
                        // Clamped at zero, and in a series of its own: it does
                        // not measure the same time as a stamp does.
                        unstamped += 1;
                        let wall = *wall.get_or_insert_with(chrono::Utc::now);
                        let lag = wall
                            .signed_duration_since(msg.created_at)
                            .to_std()
                            .map_or(0.0, |lag| lag.as_secs_f64());
                        (lag, ROW_CLOCK)
                    },
                    |at| (seconds_between(at, now), COMMIT_CLOCK),
                );
                instruments
                    .delivery_lag
                    .record(lag, &inner.attributes.clocks[clock]);
            }
        }
        for fate in Fate::ALL {
            let count = counts[fate.index()];
            if count > 0 {
                instruments
                    .handled
                    .add(count, &inner.attributes.results[fate.index()]);
            }
        }
        let rejected = counts[Fate::Reject.index()];
        if rejected > 0 {
            instruments
                .dead_lettered
                .add(rejected, &inner.attributes.queue);
        }
        if unstamped > 0 {
            instruments
                .lag_unstamped
                .add(unstamped, &inner.attributes.unstamped[DELIVERY]);
        }
    }

    /// Another processor took the lease after it ran out: the batch is delivered again.
    pub fn lease_lost(&self) {
        self.instruments()
            .lease_lost
            .add(1, &self.0.attributes.queue);
    }
}

// ======================================================================
// A wake's messages, by queue
// ======================================================================

/// Which queue each run of a wake's ids was enqueued to. One queue, the usual
/// case even when several enqueues are merged into one wake, needs no
/// allocation.
#[derive(Default)]
pub enum Tally {
    /// No ids.
    #[default]
    None,
    /// All the ids in the range, of one queue.
    One(QueueMetrics, Range<usize>),
    /// Runs of ids of more than one queue, in id order.
    Many(Vec<(QueueMetrics, Range<usize>)>),
}

impl Tally {
    /// No ids.
    #[must_use]
    pub const fn none() -> Self {
        Self::None
    }

    /// `messages` ids, all enqueued to `queue`.
    #[must_use]
    pub fn of(queue: &QueueMetrics, messages: usize) -> Self {
        if messages == 0 {
            Self::None
        } else {
            Self::One(queue.clone(), 0..messages)
        }
    }

    /// How many runs of ids this tally attributes.
    #[must_use]
    pub fn runs(&self) -> usize {
        match self {
            Self::None => 0,
            Self::One(..) => 1,
            Self::Many(runs) => runs.len(),
        }
    }

    fn into_runs(self) -> Vec<(QueueMetrics, Range<usize>)> {
        match self {
            Self::None => Vec::new(),
            Self::One(queue, ids) => vec![(queue, ids)],
            Self::Many(runs) => runs,
        }
    }

    /// Append `rhs`, whose ids follow this tally's from `offset`.
    pub fn append(&mut self, rhs: Self, offset: usize) {
        let shift = |ids: Range<usize>| ids.start + offset..ids.end + offset;
        *self = match (std::mem::take(self), rhs) {
            (lhs, Self::None) => lhs,
            (Self::None, Self::One(queue, ids)) => Self::One(queue, shift(ids)),
            (Self::One(lhs, ids), Self::One(rhs, more))
                if lhs.same(&rhs) && ids.end == offset && more.start == 0 =>
            {
                Self::One(lhs, ids.start..more.end + offset)
            }
            (lhs, rhs) => {
                let mut runs = lhs.into_runs();
                runs.extend(
                    rhs.into_runs()
                        .into_iter()
                        .map(|(queue, ids)| (queue, shift(ids))),
                );
                Self::Many(runs)
            }
        };
    }

    /// The messages committed: count and stamp each run for its queue.
    pub fn fire(self, ids: &[OutboxMessageId]) {
        match self {
            Self::None => {}
            Self::One(queue, run) => {
                if let Some(ids) = ids.get(run) {
                    queue.committed(ids);
                }
            }
            Self::Many(runs) => {
                for (queue, run) in runs {
                    if let Some(ids) = ids.get(run) {
                        queue.committed(ids);
                    }
                }
            }
        }
    }
}

// ======================================================================
// Worker errors
// ======================================================================

/// A [`WorkerListener`] that counts a worker's failed passes.
#[derive(Clone)]
struct WorkerErrors {
    counter: Counter<u64>,
    attributes: [KeyValue; 2],
}

impl WorkerErrors {
    fn count(&self, failures: u64) {
        self.counter.add(failures, &self.attributes);
    }
}

impl<P: Send + Sync + 'static> WorkerListener<P> for WorkerErrors {
    fn on_error(&self, _duration: Duration, _error: &str, _failures: u32, _backoff: Duration) {
        self.count(1);
    }
}

/// Counts what the vacuum's passes deleted, and their failures. The vacuum
/// logs a partition it fails to drain and goes on with the rest, so such a
/// failure never reaches `on_error`; its report counts them.
struct VacuumPasses {
    errors: WorkerErrors,
    vacuumed: Counter<u64>,
    /// `outbox`.
    attributes: [KeyValue; 1],
}

impl WorkerListener<VacuumReport> for VacuumPasses {
    fn on_complete(&self, _duration: Duration, directive: &Directive<VacuumReport>) {
        let report = directive.payload();
        if report.rows_deleted > 0 {
            self.vacuumed.add(report.rows_deleted, &self.attributes);
        }
        if report.drain_errors > 0 {
            self.errors.count(u64::from(report.drain_errors));
        }
    }

    fn on_error(&self, _duration: Duration, _error: &str, _failures: u32, _backoff: Duration) {
        self.errors.count(1);
    }
}

// ======================================================================
// Gauges
// ======================================================================

/// One sample of a queue's gauges.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Sample {
    incoming: u64,
    incoming_age: f64,
    outgoing: u64,
    outgoing_age: f64,
    dead_letters: u64,
    dead_letter_age: f64,
    retrying: u64,
    retry_age: f64,
}

/// A queue's last successful sample.
struct Posted {
    attributes: Arc<QueueAttributes>,
    latest: Latest,
}

/// One successful sample, when it was taken, and how long it is reported.
#[derive(Debug, Clone, Copy)]
struct Latest {
    sample: Sample,
    at: Instant,
    /// Fixed when the sample is taken, from the sampling period of that time:
    /// a later, longer period applies to later samples and does not bring an
    /// expired one back.
    stale_after: Duration,
}

impl Latest {
    fn fresh(&self) -> bool {
        self.at.elapsed() <= self.stale_after
    }
}

/// The last samples, which the gauges' callbacks report.
#[derive(Default)]
struct Board {
    /// A collection began to read the gauges since the sampler last started.
    asked: AtomicBool,
    /// The gauges, one bit each, that the current collection has read.
    collected: AtomicU8,
    posted: Mutex<Vec<Posted>>,
}

impl Board {
    fn posted(&self) -> MutexGuard<'_, Vec<Posted>> {
        // Each critical section is one push, one assignment, one clear or a
        // read: none can leave the list inconsistent.
        self.posted.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The callback of `gauge` reads this board. A collection calls each
    /// callback once, so a gauge that reads again belongs to a new collection,
    /// and only a new collection asks for a sample: a pass that starts in the
    /// middle of one is not followed by a second pass for the rest of it, whose
    /// short distance from the first would be taken for the export cadence.
    fn read_by(&self, gauge: u8) {
        let next = |read: u8| {
            Some(if read & gauge == 0 {
                read | gauge
            } else {
                gauge
            })
        };
        let (Ok(read) | Err(read)) =
            self.collected
                .try_update(Ordering::Relaxed, Ordering::Relaxed, next);
        if read == 0 || read & gauge != 0 {
            self.asked.store(true, Ordering::Relaxed);
        }
    }

    /// Register six gauges once per provider. Callbacks report live outboxes'
    /// fresh samples. A no-op provider never calls them.
    fn observe(shared: &Arc<GaugeRegistry>, meter: &Meter) {
        type Read<T> = fn(&Sample) -> T;
        type Reading<T> = (Read<T>, fn(&QueueAttributes) -> &[KeyValue]);
        fn report<T>(
            registry: &GaugeRegistry,
            gauge: u8,
            observer: &dyn AsyncInstrument<T>,
            readings: &[Reading<T>],
        ) {
            for board in registry.live() {
                board.read_by(gauge);
                for posted in board.posted().iter() {
                    if posted.latest.fresh() {
                        // One lock and freshness check for all stages of this
                        // instrument: a concurrent sample cannot split the pair.
                        for (read, attributes) in readings {
                            observer.observe(
                                read(&posted.latest.sample),
                                attributes(&posted.attributes),
                            );
                        }
                    }
                }
            }
        }
        fn count(
            meter: &Meter,
            shared: &Arc<GaugeRegistry>,
            gauge: u8,
            name: &'static str,
            unit: &'static str,
            description: &'static str,
            reading: Reading<u64>,
        ) {
            let shared = Arc::clone(shared);
            let _gauge = meter
                .u64_observable_gauge(name)
                .with_unit(unit)
                .with_description(description)
                .with_callback(move |observer| report(&shared, gauge, observer, &[reading]))
                .build();
        }
        fn age(
            meter: &Meter,
            shared: &Arc<GaugeRegistry>,
            gauge: u8,
            name: &'static str,
            description: &'static str,
            reading: Reading<f64>,
        ) {
            let shared = Arc::clone(shared);
            let _gauge = meter
                .f64_observable_gauge(name)
                .with_unit("s")
                .with_description(description)
                .with_callback(move |observer| report(&shared, gauge, observer, &[reading]))
                .build();
        }

        // Both stages of a queue report through one callback each.
        let shared_pending = Arc::clone(shared);
        let _pending = meter
            .u64_observable_gauge(names::PENDING)
            .with_unit("{message}")
            .with_description(
                "Messages waiting in a stage, incoming capped. The same on every instance: aggregate with max.",
            )
            .with_callback(move |observer| {
                report(&shared_pending, 1, observer, &[
                    (|s| s.incoming, |a| &a.stages[0]),
                    (|s| s.outgoing, |a| &a.stages[1]),
                ]);
            })
            .build();
        let shared_age = Arc::clone(shared);
        let _pending_age = meter
            .f64_observable_gauge(names::OLDEST_PENDING_AGE)
            .with_unit("s")
            .with_description(
                "How long the oldest partition head (the next message to move) of a stage has waited in it.",
            )
            .with_callback(move |observer| {
                report(&shared_age, 1 << 1, observer, &[
                    (|s| s.incoming_age, |a| &a.stages[0]),
                    (|s| s.outgoing_age, |a| &a.stages[1]),
                ]);
            })
            .build();
        count(
            meter,
            shared,
            1 << 2,
            names::DEAD_LETTERS,
            "{message}",
            "Open (pending or reprocessing) dead letters, capped.",
            (|s| s.dead_letters, |a| &a.queue),
        );
        age(
            meter,
            shared,
            1 << 3,
            names::OLDEST_DEAD_LETTER_AGE,
            "How long ago the oldest open dead letter failed.",
            (|s| s.dead_letter_age, |a| &a.queue),
        );
        count(
            meter,
            shared,
            1 << 4,
            names::RETRYING_PARTITIONS,
            "{partition}",
            "Partitions whose next message failed and waits for a retry.",
            (|s| s.retrying, |a| &a.queue),
        );
        age(
            meter,
            shared,
            1 << 5,
            names::OLDEST_RETRY_AGE,
            "How long the oldest message that waits for a retry has been sequenced.",
            (|s| s.retry_age, |a| &a.queue),
        );
    }

    fn post(&self, attributes: &Arc<QueueAttributes>, latest: Latest) {
        let mut posted = self.posted();
        if let Some(entry) = posted
            .iter_mut()
            .find(|p| Arc::ptr_eq(&p.attributes, attributes))
        {
            entry.latest = latest;
        } else {
            posted.push(Posted {
                attributes: Arc::clone(attributes),
                latest,
            });
        }
    }
}

/// What one pass of the sampler did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SampleReport {
    /// Queues whose sample was posted.
    pub sampled: usize,
    /// Queues whose sample failed; their last sample stays until it is stale.
    pub failed: usize,
}

/// The worker that samples the gauges of every queue of one outbox.
///
/// Every instance samples the same tables and reports the same values, so a
/// query over the gauges aggregates instances with `max`, never `sum`.
pub struct GaugeSampler {
    outbox: Arc<Outbox>,
    db: Db,
    interval: Duration,
    /// When the previous pass that queried the database started.
    last_pass: Option<Instant>,
    /// How long the samples of this pass are reported.
    stale_after: Duration,
}

impl GaugeSampler {
    /// A sampler of `outbox`'s queues that reads `db` every `interval`. Any
    /// interval works: the durations derived from it saturate.
    pub fn new(outbox: Arc<Outbox>, db: Db, interval: Duration) -> Self {
        Self {
            outbox,
            db,
            interval,
            last_pass: None,
            stale_after: first_sample_stale_after(interval),
        }
    }

    /// Spawn-ready: the timer that wakes the sampler every `interval`, after a
    /// first delay of up to a tenth of it, so instances that start together do
    /// not sample together.
    pub fn poker(interval: Duration, cancel: CancellationToken) -> Arc<Notify> {
        // A tenth of the interval, in thousandths: divided first, so no
        // interval overflows it.
        let jitter = (interval / 10_000).saturating_mul(jitter_per_mille());
        let notify = Arc::new(Notify::new());
        let poke = Arc::clone(&notify);
        tokio::spawn(async move {
            let mut wait = jitter;
            loop {
                tokio::select! {
                    () = cancel.cancelled() => break,
                    () = tokio::time::sleep(wait) => poke.notify_one(),
                }
                wait = interval;
            }
        });
        notify
    }

    /// Sample and post every registered queue once. A queue whose sample
    /// fails is logged and counted against the sampler, and the next queue is
    /// sampled all the same.
    pub async fn sample(&mut self) -> SampleReport {
        let started = Instant::now();
        if let Some(last) = self.last_pass.replace(started) {
            // A collection paces the sampler too, so the period a sample must
            // outlast is the longer of the two. It applies to this pass's
            // samples: one already posted keeps the period it was taken with.
            let period = started.duration_since(last).max(self.interval);
            self.stale_after = stale_after(period);
        }
        let metrics = self.outbox.metrics();
        let mut report = SampleReport::default();
        for queue in metrics.queues() {
            let attributes = &queue.0.attributes;
            match self.sample_queue(&attributes.name).await {
                Ok(sample) => {
                    metrics.shared.board.post(
                        attributes,
                        Latest {
                            sample,
                            at: Instant::now(),
                            stale_after: self.stale_after,
                        },
                    );
                    report.sampled += 1;
                }
                Err((gauge, error)) => {
                    tracing::warn!(
                        outbox = %metrics.shared.outbox.value,
                        queue = %attributes.name,
                        gauge,
                        error = %error,
                        "outbox gauge sample failed; the queue's last sample stays until it is stale"
                    );
                    metrics.worker_error(Worker::Sampler);
                    report.failed += 1;
                }
            }
        }
        report
    }

    async fn sample_queue(&self, queue: &str) -> Result<Sample, (&'static str, OutboxError)> {
        let conn = self.db.sea_internal();
        let sql = self.outbox.statements().gauges();
        let once = || vec![Value::from(queue)];
        Ok(Sample {
            incoming: count(
                &conn,
                "pending{stage=incoming}",
                sql.incoming_count(),
                once(),
            )
            .await?,
            incoming_age: age(
                &conn,
                "oldest_pending_age{stage=incoming}",
                sql.incoming_oldest(),
                once(),
            )
            .await?,
            outgoing: count(
                &conn,
                "pending{stage=outgoing}",
                sql.outgoing_count(),
                once(),
            )
            .await?,
            outgoing_age: age(
                &conn,
                "oldest_pending_age{stage=outgoing}",
                sql.outgoing_oldest(),
                once(),
            )
            .await?,
            dead_letters: count(&conn, "dead_letters", sql.dead_letter_count(), once()).await?,
            dead_letter_age: age(
                &conn,
                "oldest_dead_letter_age",
                sql.dead_letter_oldest(),
                vec![Value::from(queue), Value::from(queue)],
            )
            .await?,
            retrying: count(&conn, "retrying_partitions", sql.retrying_count(), once()).await?,
            retry_age: age(&conn, "oldest_retry_age", sql.retrying_oldest(), once()).await?,
        })
    }
}

/// A count gauge's query; a NULL reads as zero.
async fn count(
    conn: &impl ConnectionTrait,
    gauge: &'static str,
    sql: &str,
    values: Vec<Value>,
) -> Result<u64, (&'static str, OutboxError)> {
    scalar::<i64>(conn, sql, values)
        .await
        .map(|n| n.map_or(0, |n| u64::try_from(n).unwrap_or(0)))
        .map_err(|e| (gauge, e))
}

/// An age gauge's query, in seconds: zero when the stage is empty, and never
/// negative (the database's clock can trail a timestamp written in the same
/// second).
async fn age(
    conn: &impl ConnectionTrait,
    gauge: &'static str,
    sql: &str,
    values: Vec<Value>,
) -> Result<f64, (&'static str, OutboxError)> {
    scalar::<f64>(conn, sql, values)
        .await
        .map(|age| age.map_or(0.0, |age| age.max(0.0)))
        .map_err(|e| (gauge, e))
}

impl Drop for GaugeSampler {
    /// A stopped sampler's samples are reported no more.
    fn drop(&mut self) {
        self.outbox.metrics().shared.board.posted().clear();
    }
}

/// [`STALE_AFTER_PERIODS`] times `period`, saturating.
fn stale_after(period: Duration) -> Duration {
    period.saturating_mul(STALE_AFTER_PERIODS)
}

/// Allow a slow reader to collect the initial sample before its cadence is
/// known. This cutoff stays fixed even if no reader ever collects the sample.
fn first_sample_stale_after(interval: Duration) -> Duration {
    stale_after(interval).max(Duration::from_secs(600))
}

/// A random number below 1000, for the sampler's first delay.
fn jitter_per_mille() -> u32 {
    u32::try_from(uuid::Uuid::new_v4().as_u128() % 1000).unwrap_or_default()
}

/// The single value of a one-row query, `None` when it is NULL.
async fn scalar<T: TryGetable>(
    conn: &impl ConnectionTrait,
    sql: &str,
    values: Vec<Value>,
) -> Result<Option<T>, OutboxError> {
    let row = conn
        .query_one_raw(Statement::from_sql_and_values(
            conn.get_database_backend(),
            sql,
            values,
        ))
        .await?;
    match row {
        Some(row) => row
            .try_get_by_index::<Option<T>>(0)
            .map_err(|e| OutboxError::Database(sea_orm::DbErr::Custom(format!("decode: {e}")))),
        None => Ok(None),
    }
}

impl WorkerAction for GaugeSampler {
    type Payload = ();
    type Error = OutboxError;

    async fn execute(&mut self, _cancel: &CancellationToken) -> Result<Directive, OutboxError> {
        // Query only for a collection that will read the result: a provider
        // that never collects causes no query, and an export interval longer
        // than the sampler's spaces the samples out to it.
        if self
            .outbox
            .metrics()
            .shared
            .board
            .asked
            .swap(false, Ordering::Relaxed)
        {
            self.sample().await;
        }
        Ok(Directive::idle())
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "otel_tests.rs"]
mod tests;
