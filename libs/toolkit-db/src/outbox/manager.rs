use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use tokio::sync::{Notify, Semaphore, watch};
use tokio_util::sync::CancellationToken;

use super::builder::QueueBuilder;
use super::core::Outbox;
#[cfg(feature = "otel")]
use super::metrics::GaugeSampler;
use super::metrics::Worker;
use super::prioritizer::SharedPrioritizer;
use super::start_latch::StartLatch;
use super::stats::{StatsListener, StatsRegistry, StatsReporter};
use super::tables::OutboxTables;
use super::types::{
    OutboxConfig, OutboxError, OutboxProfile, Partitions, SequencerConfig, WorkerTuning,
};
use super::workers::sequencer::{Sequencer, SequencerReport};
use super::workers::vacuum::{CollectableTraces, VacuumReport, VacuumTask};
use crate::Db;
use toolkit_taskward::{
    BackoffConfig, Bulkhead, BulkheadConfig, ConcurrencyLimit, ErrorPolicy, PanicPolicy, TaskSet,
    TracingListener, WorkerBuilder, poker,
};

/// How often the gauges are sampled unless the builder says otherwise.
const DEFAULT_GAUGE_INTERVAL: Duration = Duration::from_secs(30);

/// The shortest gauge interval: a shorter one is raised to it.
const MIN_GAUGE_INTERVAL: Duration = Duration::from_secs(1);

/// Deferred queue declaration — factory, resolved at `start()`.
pub struct QueueDeclaration {
    pub(crate) name: String,
    pub(crate) partitions: Partitions,
    pub(crate) factory: Box<dyn super::builder::ProcessorFactory>,
}

// ---------------------------------------------------------------------------
// Internal helpers for start() decomposition
// ---------------------------------------------------------------------------

/// Resolved per-worker tuning values (per-worker > profile > hardcoded default).
struct ResolvedTuning {
    processor: WorkerTuning,
    sequencer: WorkerTuning,
    vacuum: WorkerTuning,
    reconciler: WorkerTuning,
    notifier: WorkerTuning,
    trace_sweeper: WorkerTuning,
}

/// Short-lived context bag passed to spawn helpers during `start()`.
struct StartContext<'a> {
    db: &'a Db,
    cancel: &'a CancellationToken,
    task_set: &'a mut toolkit_taskward::TaskSet,
    /// Each worker takes its own subscription, so none can miss its startup
    /// wake.
    start: &'a mut StartLatch,
    stats_registry: &'a Option<Arc<std::sync::Mutex<super::stats::StatsRegistry>>>,
}

/// Wire a [`StatsListener`] into a [`WorkerBuilder`] if stats collection is enabled.
///
/// Eliminates the duplicated stats-wiring pattern used by sequencer, vacuum, and
/// processor worker factories.
type StatsExtractor = Box<dyn Fn(&dyn std::any::Any) -> u64 + Send + Sync>;

/// A stats extractor for workers whose `Directive` payload is a plain `u64`
/// count (notifier, retry reporter, trace sweeper).
fn count_payload() -> StatsExtractor {
    Box::new(|any| any.downcast_ref::<u64>().copied().unwrap_or(0))
}

pub(super) fn register_stats<P: Send + Sync + 'static>(
    builder: WorkerBuilder<P>,
    registry: Option<&Arc<std::sync::Mutex<StatsRegistry>>>,
    category: &str,
    extractor: StatsExtractor,
) -> WorkerBuilder<P> {
    if let Some(reg) = registry {
        let stats = StatsListener::new(extractor);
        if let Ok(mut guard) = reg.lock() {
            guard.register(category.to_owned(), stats.clone());
        }
        builder.listener(stats)
    } else {
        builder
    }
}

/// Fluent builder for the outbox pipeline.
///
/// Entry point: [`Outbox::builder(db)`](Outbox::builder). Configure global
/// settings and register queues with handlers, then call
/// [`start()`](Self::start) to spawn background tasks.
///
/// # Tuning API
///
/// Use [`profile()`](Self::profile) to set a baseline tuning profile for all
/// workers, then optionally override individual workers with
/// [`processor_tuning()`](Self::processor_tuning),
/// [`sequencer_tuning()`](Self::sequencer_tuning),
/// [`vacuum_tuning()`](Self::vacuum_tuning), or
/// [`reconciler_tuning()`](Self::reconciler_tuning).
///
/// Resolution order: per-worker tuning > profile > hardcoded default.
///
/// ```ignore
/// let handle = Outbox::builder(db)
///     .profile(OutboxProfile::high_throughput())
///     .processor_tuning(WorkerTuning::processor_high_throughput().batch_size(50))
///     .queue("orders", Partitions::of(4))
///         .leased(my_handler)
///     .start().await?;
/// // enqueue via handle.outbox()
/// handle.stop().await;
/// ```
pub struct OutboxBuilder {
    db: Db,
    partition_batch_limit: u32,
    max_inner_iterations: u32,
    processors: Option<usize>,
    maintenance_guaranteed: Option<usize>,
    maintenance_shared: Option<usize>,
    stats_interval: Option<Duration>,
    profile: Option<OutboxProfile>,
    processor_tuning: Option<WorkerTuning>,
    sequencer_tuning: Option<WorkerTuning>,
    vacuum_tuning: Option<WorkerTuning>,
    reconciler_tuning: Option<WorkerTuning>,
    tables: OutboxTables,
    /// Where the metrics go; the global meter provider when unset.
    #[cfg(feature = "otel")]
    meter_provider: Option<Arc<dyn opentelemetry::metrics::MeterProvider + Send + Sync>>,
    /// How often the gauges are sampled; `None` turns the sampler off.
    #[cfg_attr(
        not(feature = "otel"),
        allow(dead_code, reason = "without metrics there are no gauges to sample")
    )]
    gauge_interval: Option<Duration>,
    /// Queues declared on this builder, registered when the outbox starts.
    pub(crate) queue_declarations: Vec<QueueDeclaration>,
}

impl OutboxBuilder {
    /// Creates an outbox builder bound to the given database handle.
    pub(crate) fn new(db: Db) -> Self {
        Self {
            db,
            partition_batch_limit: super::types::DEFAULT_PARTITION_BATCH_LIMIT,
            max_inner_iterations: super::types::DEFAULT_MAX_INNER_ITERATIONS,
            processors: None,
            maintenance_guaranteed: None,
            maintenance_shared: None,
            stats_interval: Some(Duration::from_mins(1)),
            profile: None,
            processor_tuning: None,
            sequencer_tuning: None,
            vacuum_tuning: None,
            reconciler_tuning: None,
            tables: OutboxTables::default(),
            #[cfg(feature = "otel")]
            meter_provider: None,
            gauge_interval: Some(DEFAULT_GAUGE_INTERVAL),
            queue_declarations: Vec::new(),
        }
    }

    /// Select a custom table prefix for this outbox instance.
    ///
    /// The same prefix must be used when registering outbox migrations with
    /// [`super::outbox_migrations_with_prefix`].
    ///
    /// # Errors
    ///
    /// Returns [`OutboxError::InvalidTablePrefix`] if the prefix cannot be used
    /// as a portable SQL identifier.
    pub fn table_prefix(mut self, prefix: impl Into<String>) -> Result<Self, OutboxError> {
        self.tables = OutboxTables::new(prefix)?;
        Ok(self)
    }

    /// Maximum number of concurrent partition processors across all queues.
    ///
    /// Controls the global processor semaphore. Each partition processor
    /// acquires one permit before executing. Default: 4.
    ///
    /// # Panics
    ///
    /// Panics if `n` is 0.
    ///
    /// # Connection budget
    ///
    /// `max_connections >= processors + guaranteed + shared + producer_headroom`
    #[must_use]
    pub fn processors(mut self, n: usize) -> Self {
        assert!(n > 0, "processors must be > 0");
        self.processors = Some(n);
        self
    }

    /// Two-tier maintenance connection budget.
    ///
    /// - `guaranteed`: permits reserved exclusively for sequencer workers.
    /// - `shared`: permits available to both sequencer and maintenance tasks
    ///   (vacuum). Sequencers steal shared permits when maintenance is idle.
    ///
    /// Total sequencer workers = `guaranteed + shared`.
    /// Vacuum workers = `shared`.
    ///
    /// # Panics
    ///
    /// Panics if either `guaranteed` or `shared` is 0.
    ///
    /// # Connection budget
    ///
    /// `max_connections >= processors + guaranteed + shared + producer_headroom`
    ///
    /// Default: `guaranteed = 2, shared = 1`.
    #[must_use]
    pub fn maintenance(mut self, guaranteed: usize, shared: usize) -> Self {
        assert!(guaranteed > 0, "maintenance guaranteed must be > 0");
        assert!(shared > 0, "maintenance shared must be > 0");
        self.maintenance_guaranteed = Some(guaranteed);
        self.maintenance_shared = Some(shared);
        self
    }

    /// Max partitions the sequencer processes per cycle. Default: 128.
    ///
    /// # Panics
    ///
    /// Panics if `n` is 0.
    #[must_use]
    pub fn partition_batch_limit(mut self, n: u32) -> Self {
        assert!(n > 0, "partition_batch_limit must be > 0");
        self.partition_batch_limit = n;
        self
    }

    /// Max inner drain iterations per partition before yielding. Default: 8.
    ///
    /// # Panics
    ///
    /// Panics if `n` is 0.
    #[must_use]
    pub fn max_inner_iterations(mut self, n: u32) -> Self {
        assert!(n > 0, "max_inner_iterations must be > 0");
        self.max_inner_iterations = n;
        self
    }

    /// Periodic stats reporting interval. Default: 60s.
    /// `Duration::ZERO` disables stats collection entirely.
    #[must_use]
    pub fn stats_interval(mut self, d: Duration) -> Self {
        self.stats_interval = if d.is_zero() { None } else { Some(d) };
        self
    }

    /// Set a baseline tuning profile for all worker types.
    ///
    /// Individual worker tunings (e.g. [`processor_tuning()`](Self::processor_tuning))
    /// override the corresponding profile entry.
    ///
    /// Resolution order: per-worker tuning > profile > hardcoded default.
    #[must_use]
    pub fn profile(mut self, profile: OutboxProfile) -> Self {
        self.profile = Some(profile);
        self
    }

    /// Override processor worker tuning. Takes precedence over the profile.
    #[must_use]
    pub fn processor_tuning(mut self, tuning: WorkerTuning) -> Self {
        self.processor_tuning = Some(tuning);
        self
    }

    /// Override sequencer worker tuning. Takes precedence over the profile.
    #[must_use]
    pub fn sequencer_tuning(mut self, tuning: WorkerTuning) -> Self {
        self.sequencer_tuning = Some(tuning);
        self
    }

    /// Override vacuum worker tuning. Takes precedence over the profile.
    #[must_use]
    pub fn vacuum_tuning(mut self, tuning: WorkerTuning) -> Self {
        self.vacuum_tuning = Some(tuning);
        self
    }

    /// Override reconciler worker tuning. Takes precedence over the profile.
    #[must_use]
    pub fn reconciler_tuning(mut self, tuning: WorkerTuning) -> Self {
        self.reconciler_tuning = Some(tuning);
        self
    }

    /// Record the outbox's metrics with `provider` (feature `otel`).
    ///
    /// By default they go to the global meter provider installed when
    /// [`start()`](Self::start) runs, under the instrumentation scope
    /// [`SCOPE`](super::metrics::SCOPE); a gear's telemetry setup installs
    /// one before its gears start, so a gear needs no call here. A provider
    /// installed after `start()` is not seen. See the outbox README for the
    /// metrics. Reuse the same provider `Arc` for all outboxes and restarts:
    /// its identity owns one shared set of gauge callbacks.
    #[cfg(feature = "otel")]
    #[must_use]
    pub fn meter_provider(
        mut self,
        provider: Arc<dyn opentelemetry::metrics::MeterProvider + Send + Sync>,
    ) -> Self {
        self.meter_provider = Some(provider);
        self
    }

    /// How often the gauges (pending messages, dead letters, retrying
    /// partitions and their ages) are sampled. Default: 30s; an interval
    /// under 1s is raised to 1s.
    ///
    /// A sample runs eight bounded, indexed queries per queue, and only when
    /// a metrics collection has read the gauges since the last sample: with no
    /// meter provider, or a no-op one, the sampler queries nothing. A sample
    /// expires after three times the longer of this interval and the observed
    /// time between sampling passes. The first sample expires after the longer
    /// of three configured intervals and ten minutes, even if never collected.
    /// `Duration::ZERO` turns sampling off: no gauge
    /// queries and no gauge series. Counters and
    /// histograms are always recorded. Without the `otel` feature there is no
    /// sampler and this does nothing.
    #[must_use]
    pub fn gauge_interval(mut self, d: Duration) -> Self {
        self.gauge_interval = (!d.is_zero()).then(|| d.max(MIN_GAUGE_INTERVAL));
        self
    }

    /// Begin building a queue registration.
    pub fn queue(self, name: &str, partitions: Partitions) -> QueueBuilder {
        QueueBuilder::new(self, name.to_owned(), partitions)
    }

    // ------------------------------------------------------------------
    // Private helpers for start()
    // ------------------------------------------------------------------

    /// Resolve per-worker tuning: per-worker > profile > hardcoded default.
    fn resolve_tuning(&self) -> ResolvedTuning {
        let default_profile = OutboxProfile::default();
        let profile = self.profile.as_ref().unwrap_or(&default_profile);
        let resolved = ResolvedTuning {
            processor: self
                .processor_tuning
                .clone()
                .unwrap_or_else(|| profile.processor.clone()),
            sequencer: self
                .sequencer_tuning
                .clone()
                .unwrap_or_else(|| profile.sequencer.clone()),
            vacuum: self
                .vacuum_tuning
                .clone()
                .unwrap_or_else(|| profile.vacuum.clone()),
            reconciler: self
                .reconciler_tuning
                .clone()
                .unwrap_or_else(|| profile.reconciler.clone()),
            notifier: profile.notifier.clone(),
            trace_sweeper: profile.trace_sweeper.clone(),
        };
        resolved.processor.validate();
        resolved.sequencer.validate();
        resolved.vacuum.validate();
        resolved.reconciler.validate();
        resolved.notifier.validate();
        resolved.trace_sweeper.validate();
        resolved
    }

    /// Spawn parallel sequencer workers (`guaranteed + shared`).
    fn spawn_sequencers(
        ctx: &mut StartContext<'_>,
        outbox: &Arc<Outbox>,
        prioritizer: &Arc<SharedPrioritizer>,
        tuning: &WorkerTuning,
        guaranteed_sem: &Arc<Semaphore>,
        shared_sem: &Arc<Semaphore>,
        count: usize,
    ) {
        for i in 0..count {
            #[allow(unused_mut)]
            let mut sequencer = Sequencer::new(
                outbox.config().sequencer.clone(),
                Arc::clone(outbox),
                ctx.db.clone(),
                Arc::clone(prioritizer),
            );
            let name = format!("sequencer-{i}");
            let mut builder = WorkerBuilder::<SequencerReport>::new(&name, ctx.cancel.clone())
                .stop_grace(tuning.stop_grace)
                .pacing(tuning)
                .notifier(prioritizer.notifier())
                .notifier(ctx.start.subscribe())
                .bulkhead(Bulkhead::new(
                    &name,
                    BulkheadConfig {
                        semaphore: ConcurrencyLimit::Tiered {
                            guaranteed: Arc::clone(guaranteed_sem),
                            shared: Arc::clone(shared_sem),
                        },
                        backoff: BackoffConfig::default(),
                    },
                ))
                .listener(TracingListener)
                .on_panic(PanicPolicy::CatchAndRetry);
            builder = outbox.metrics().listen(builder, Worker::Sequencer);

            builder = register_stats(
                builder,
                ctx.stats_registry.as_ref(),
                "sequencer",
                Box::new(|any| {
                    any.downcast_ref::<SequencerReport>()
                        .map_or(0, |r| u64::from(r.rows_claimed))
                }),
            );

            let worker = builder.build(sequencer);
            ctx.task_set.spawn(&name, worker.run());
        }
    }

    /// Spawn parallel vacuum workers (one per shared permit).
    ///
    /// Vacuum workers use Fixed(shared) — not Tiered — so they can only run
    /// when no sequencer holds the shared permit. This is intentional: garbage
    /// collection is deferrable, sequencing is not. Under sustained load,
    /// sequencers preempt vacuum via the biased select in `Tiered::acquire()`.
    /// See the `maintenance()` doc comment for the full two-tier model.
    fn spawn_vacuum_workers(
        ctx: &mut StartContext<'_>,
        outbox: &Arc<Outbox>,
        collectable_traces: &CollectableTraces,
        tuning: &WorkerTuning,
        shared_sem: &Arc<Semaphore>,
        count: usize,
    ) {
        for i in 0..count {
            #[allow(unused_mut)]
            let vacuum = VacuumTask::new(
                ctx.db.clone(),
                outbox.statements_arc(),
                tuning.batch_size as usize,
                collectable_traces.clone(),
            );
            let name = format!("vacuum-{i}");
            let (poker_notify, _poker_handle) = poker(tuning.idle_interval, ctx.cancel.clone());
            let mut builder = WorkerBuilder::<VacuumReport>::new(&name, ctx.cancel.clone())
                .stop_grace(tuning.stop_grace)
                .pacing(tuning)
                .notifier(poker_notify)
                .notifier(ctx.start.subscribe())
                .bulkhead(Bulkhead::new(
                    &name,
                    BulkheadConfig {
                        semaphore: ConcurrencyLimit::Fixed(Arc::clone(shared_sem)),
                        backoff: BackoffConfig {
                            initial: Duration::from_millis(500),
                            max: Duration::from_mins(1),
                            ..Default::default()
                        },
                    },
                ))
                .listener(TracingListener)
                .on_panic(PanicPolicy::CatchAndRetry)
                .on_error(ErrorPolicy::Retry);
            builder = outbox.metrics().listen_vacuum(builder);

            builder = register_stats(
                builder,
                ctx.stats_registry.as_ref(),
                "vacuum",
                Box::new(|any| {
                    any.downcast_ref::<VacuumReport>()
                        .map_or(0, |r| r.rows_deleted)
                }),
            );

            let worker = builder.build(vacuum);
            ctx.task_set.spawn(&name, worker.run());
        }
    }

    /// A failed pass holds the worker back about 100 ms, doubling up to 30 s,
    /// until a pass succeeds; `ErrorPolicy::Retry` then runs it again.
    fn retrying_bulkhead(name: &str) -> Bulkhead {
        Bulkhead::new(
            name,
            BulkheadConfig {
                semaphore: ConcurrencyLimit::Unlimited,
                backoff: BackoffConfig::default(),
            },
        )
    }

    /// Spawn the trace sweeper, on its own clock and nudged by the vacuum.
    fn spawn_trace_sweeper(
        ctx: &mut StartContext<'_>,
        outbox: &Arc<Outbox>,
        collectable_traces: &CollectableTraces,
        tuning: &WorkerTuning,
    ) {
        let sweeper = super::workers::trace_sweeper::TraceSweeper {
            db: ctx.db.clone(),
            statements: outbox.statements_arc(),
            batch_size: tuning.batch_size as usize,
            periods: super::workers::trace_sweeper::TraceSweep::default(),
        };
        let name = "trace-sweeper";
        let (poker_notify, _poker_handle) = poker(tuning.idle_interval, ctx.cancel.clone());
        let builder = WorkerBuilder::new(name, ctx.cancel.clone())
            .stop_grace(tuning.stop_grace)
            .pacing(tuning)
            .notifier(collectable_traces.wakeup())
            .notifier(poker_notify)
            .notifier(ctx.start.subscribe())
            .listener(TracingListener)
            .bulkhead(Self::retrying_bulkhead(name))
            .on_panic(PanicPolicy::CatchAndRetry)
            .on_error(ErrorPolicy::Retry);
        let builder = outbox.metrics().listen(builder, Worker::TraceSweeper);
        let builder = register_stats(builder, ctx.stats_registry.as_ref(), name, count_payload());
        ctx.task_set.spawn(name, builder.build(sweeper).run());
    }

    /// Spawn the notifier: collects completions this instance owns but did not
    /// finish itself.
    ///
    /// Always spawned, and self-gating: it issues no query while nothing is
    /// outstanding, so a deployment that never subscribes pays a lock check
    /// per tick and nothing else.
    fn spawn_notifier(ctx: &mut StartContext<'_>, outbox: &Arc<Outbox>, tuning: &WorkerTuning) {
        let notifier = super::workers::notifier::Notifier {
            outbox: Arc::clone(outbox),
            db: ctx.db.clone(),
            batch_size: tuning.batch_size,
            next_look: Duration::from_millis(100),
        };
        let name = "notifier";
        let builder = WorkerBuilder::new(name, ctx.cancel.clone())
            .stop_grace(tuning.stop_grace)
            .pacing(tuning)
            // No timer. It schedules itself while somebody is waiting, and
            // sleeps on this wakeup when nobody is - a subscription being
            // taken is the only event that gives it a reason to look.
            .notifier(outbox.trace_mailbox().registry().arrivals())
            .notifier(ctx.start.subscribe())
            .listener(TracingListener)
            .bulkhead(Self::retrying_bulkhead(name))
            .on_panic(PanicPolicy::CatchAndRetry)
            .on_error(ErrorPolicy::Retry);
        let builder = outbox.metrics().listen(builder, Worker::Notifier);
        let builder = register_stats(builder, ctx.stats_registry.as_ref(), name, count_payload());
        ctx.task_set.spawn(name, builder.build(notifier).run());
    }

    /// Spawn the retry reporter: tells subscribers which of their batches are
    /// stuck.
    ///
    /// Always spawned and self-gating, like the notifier, but on a stricter
    /// gate: it runs only while some caller is watching retries, so a
    /// deployment that never watches retries issues no query here ever.
    fn spawn_retry_reporter(
        ctx: &mut StartContext<'_>,
        outbox: &Arc<Outbox>,
        tuning: &WorkerTuning,
    ) {
        let reporter = super::workers::retry_reporter::RetryReporter {
            outbox: Arc::clone(outbox),
            db: ctx.db.clone(),
            batch_size: tuning.batch_size,
        };
        let name = "retry-reporter";
        let (poker_notify, _poker_handle) = poker(tuning.idle_interval, ctx.cancel.clone());
        let builder = WorkerBuilder::new(name, ctx.cancel.clone())
            .stop_grace(tuning.stop_grace)
            .pacing(tuning)
            .notifier(poker_notify)
            .notifier(ctx.start.subscribe())
            .listener(TracingListener)
            .on_panic(PanicPolicy::CatchAndRetry);
        let builder = outbox.metrics().listen(builder, Worker::RetryReporter);
        let builder = register_stats(builder, ctx.stats_registry.as_ref(), name, count_payload());
        ctx.task_set.spawn(name, builder.build(reporter).run());
    }

    /// Spawn cold reconciler as a `WorkerAction` (ungated, poker-driven).
    fn spawn_cold_reconciler(
        ctx: &mut StartContext<'_>,
        outbox: &Arc<Outbox>,
        prioritizer: &Arc<SharedPrioritizer>,
        tuning: &WorkerTuning,
    ) -> watch::Receiver<u64> {
        let (passes, pass_count) = watch::channel(0);
        let reconciler = super::workers::reconciler::ColdReconciler {
            outbox: Arc::clone(outbox),
            db: ctx.db.clone(),
            prioritizer: Arc::clone(prioritizer),
            passes,
        };
        let name = "cold-reconciler";
        let (poker_notify, _poker_handle) = poker(tuning.idle_interval, ctx.cancel.clone());
        let builder = WorkerBuilder::new(name, ctx.cancel.clone())
            .stop_grace(tuning.stop_grace)
            .pacing(tuning)
            .notifier(poker_notify)
            .notifier(ctx.start.subscribe())
            .listener(TracingListener)
            .on_panic(PanicPolicy::CatchAndRetry);
        let worker = outbox
            .metrics()
            .listen(builder, Worker::Reconciler)
            .build(reconciler);
        ctx.task_set.spawn(name, worker.run());
        pass_count
    }

    /// Spawn the gauge sampler: it wakes when the outbox starts, then every
    /// `interval` after a first delay of up to a tenth of it, and samples when
    /// a collection has read the gauges since its last sample.
    ///
    /// Not behind a maintenance permit: a backlog that keeps the sequencers
    /// busy is when the gauges matter, so they must not wait for one. A sample
    /// holds one pooled connection for its few queries.
    #[cfg(feature = "otel")]
    fn spawn_gauge_sampler(ctx: &mut StartContext<'_>, outbox: &Arc<Outbox>, interval: Duration) {
        let sampler = GaugeSampler::new(Arc::clone(outbox), ctx.db.clone(), interval);
        let name = "gauge-sampler";
        let builder = WorkerBuilder::new(name, ctx.cancel.clone())
            .notifier(GaugeSampler::poker(interval, ctx.cancel.clone()))
            .notifier(ctx.start.subscribe())
            .listener(TracingListener)
            .on_panic(PanicPolicy::CatchAndRetry);
        let worker = outbox
            .metrics()
            .listen(builder, Worker::Sampler)
            .build(sampler);
        ctx.task_set.spawn(name, worker.run());
    }

    /// Spawn stats reporter (if enabled).
    fn spawn_stats_reporter(
        ctx: &mut StartContext<'_>,
        stats_registry_shared: Option<Arc<std::sync::Mutex<StatsRegistry>>>,
        interval: Duration,
    ) {
        // Extract the registry — all workers have registered by now.
        #[allow(clippy::expect_used)]
        let registry = stats_registry_shared
            .expect("stats_registry_shared is Some when stats_interval is Some")
            .lock()
            .ok()
            .map(|mut guard| std::mem::replace(&mut *guard, StatsRegistry::new()))
            .expect("stats registry mutex not poisoned");
        let reporter = StatsReporter::new(Arc::new(registry));
        let name = "stats-reporter";
        let (poker_notify, _poker_handle) = poker(interval, ctx.cancel.clone());
        let worker = WorkerBuilder::new(name, ctx.cancel.clone())
            .notifier(poker_notify)
            .on_panic(PanicPolicy::CatchAndRetry)
            .build(reporter);
        ctx.task_set.spawn(name, worker.run());
    }

    /// Spawn background tasks and return a handle to the running pipeline.
    ///
    /// Registers all queues in the database, creates the sequencer and
    /// per-partition processors, then starts them as background tasks.
    ///
    /// # Errors
    ///
    /// Returns an error if queue registration fails (DB operation).
    ///
    /// # Panics
    ///
    /// Panics if the internal stats registry mutex is poisoned.
    pub async fn start(mut self) -> Result<OutboxHandle, OutboxError> {
        // 1. Resolve tuning
        let tuning = self.resolve_tuning();

        // 2. Build shared prioritizer — Outbox and sequencer workers both
        //    subscribe to its internal Notify for wakeups.
        let shared_prioritizer = Arc::new(SharedPrioritizer::new());

        let config = OutboxConfig {
            tables: self.tables.clone(),
            instance_id: super::types::InstanceId::default(),
            sequencer: SequencerConfig {
                batch_size: tuning.sequencer.batch_size,
                poll_interval: tuning.sequencer.idle_interval,
                partition_batch_limit: self.partition_batch_limit,
                max_inner_iterations: self.max_inner_iterations,
            },
        };
        let backend = self.db.sea_internal().get_database_backend();
        #[cfg(feature = "otel")]
        let outbox = Arc::new(match self.meter_provider.take() {
            Some(provider) => Outbox::new_with_provider(config, backend, &provider),
            None => Outbox::new_with_backend(config, backend),
        });
        #[cfg(not(feature = "otel"))]
        let outbox = Arc::new(Outbox::new_with_backend(config, backend));
        let cancel = CancellationToken::new();
        let mut task_set = TaskSet::new(cancel.clone());
        let mut start_latch = StartLatch::default();
        let partition_notify: DashMap<i64, Arc<Notify>> = DashMap::new();

        // Global processor semaphore — caps total concurrent partition processors
        let processor_sem = Arc::new(Semaphore::new(
            self.processors.unwrap_or(4).min(Semaphore::MAX_PERMITS),
        ));

        // Shared stats registry (wrapped in Mutex for processor factory access)
        let stats_registry_shared = if self.stats_interval.is_some() {
            Some(Arc::new(std::sync::Mutex::new(StatsRegistry::new())))
        } else {
            None
        };

        // 3. Register queues and spawn processor workers via factories
        for decl in &mut self.queue_declarations {
            outbox
                .register_queue(&self.db, &decl.name, decl.partitions.count())
                .await?;

            let partition_ids = outbox.partition_ids_for_queue(&decl.name);

            for &pid in &partition_ids {
                let notify = Arc::new(Notify::new());
                partition_notify.insert(pid, Arc::clone(&notify));
                let spawn_ctx = super::builder::SpawnContext {
                    pid,
                    db: self.db.clone(),
                    cancel: cancel.clone(),
                    partition_notify: notify,
                    processor_sem: Arc::clone(&processor_sem),
                    start_notify: start_latch.subscribe(),
                    outbox: Arc::clone(&outbox),
                    stats_registry: stats_registry_shared.clone(),
                    tuning: tuning.processor.clone(),
                };
                let (name, future) = decl.factory.spawn(spawn_ctx);
                task_set.spawn(name, future);
            }
        }

        // 4. Two-tier maintenance semaphores
        let guaranteed = self
            .maintenance_guaranteed
            .unwrap_or(2)
            .min(Semaphore::MAX_PERMITS);
        let shared = self
            .maintenance_shared
            .unwrap_or(1)
            .min(Semaphore::MAX_PERMITS);
        let guaranteed_sem = Arc::new(Semaphore::new(guaranteed));
        let shared_sem = Arc::new(Semaphore::new(shared));

        // 5. Wire partition notifiers for the sequencer
        let mut notify_map: HashMap<i64, Arc<Notify>> = HashMap::new();
        for entry in &partition_notify {
            notify_map.insert(*entry.key(), Arc::clone(entry.value()));
        }
        let notify_map = Arc::new(notify_map);
        outbox.set_partition_notify(notify_map).await;

        outbox.set_prioritizer(Arc::clone(&shared_prioritizer));

        // 6. Eager reconciliation at startup
        super::workers::reconciler::reconcile_dirty(&outbox, &self.db, &shared_prioritizer).await;

        let mut ctx = StartContext {
            db: &self.db,
            cancel: &cancel,
            task_set: &mut task_set,
            start: &mut start_latch,
            stats_registry: &stats_registry_shared,
        };

        // 7. Spawn sequencers
        let sequencer_count = guaranteed.saturating_add(shared);
        Self::spawn_sequencers(
            &mut ctx,
            &outbox,
            &shared_prioritizer,
            &tuning.sequencer,
            &guaranteed_sem,
            &shared_sem,
            sequencer_count,
        );

        // 8. Spawn cold reconciler
        let reconciled =
            Self::spawn_cold_reconciler(&mut ctx, &outbox, &shared_prioritizer, &tuning.reconciler);

        // 8b. Collect completion mail this instance owns
        Self::spawn_notifier(&mut ctx, &outbox, &tuning.notifier);

        // 8c. Report retries to callers watching their batches. Paced with the
        // notifier on purpose: both are subscription-gated polls of the trace
        // table, and a caller learning its batch is stuck is worth the same
        // latency as learning it finished.
        Self::spawn_retry_reporter(&mut ctx, &outbox, &tuning.notifier);

        // 9. Spawn vacuum workers, and the sweeper they tell about their work
        let collectable_traces = CollectableTraces::new();
        Self::spawn_vacuum_workers(
            &mut ctx,
            &outbox,
            &collectable_traces,
            &tuning.vacuum,
            &shared_sem,
            shared,
        );
        Self::spawn_trace_sweeper(
            &mut ctx,
            &outbox,
            &collectable_traces,
            &tuning.trace_sweeper,
        );

        // 10. Spawn stats reporter (if enabled)
        if let Some(interval) = self.stats_interval {
            Self::spawn_stats_reporter(&mut ctx, stats_registry_shared.clone(), interval);
        }

        // 10b. Spawn the gauge sampler (if enabled)
        #[cfg(feature = "otel")]
        if let Some(interval) = self.gauge_interval {
            Self::spawn_gauge_sampler(&mut ctx, &outbox, interval);
        }

        // 11. Give every worker its startup wake. A worker that the runtime
        //     has not polled yet keeps its permit and starts when it is polled.
        start_latch.open();

        Ok(OutboxHandle {
            outbox,
            tasks: Some(task_set),
            reconciled,
        })
    }
}

/// A running outbox pipeline. Obtained by calling [`OutboxBuilder::start()`].
///
/// Provides access to the [`Outbox`] for enqueue operations and a
/// [`stop()`](Self::stop) method for graceful shutdown.
///
/// Drop safety: if `stop()` is never called, `TaskSet::Drop` cancels the
/// cancellation token and aborts owned tasks, and this handle's own
/// `Drop` closes the subscription registry.
///
/// `tasks` is an `Option` only so `stop()` can take the `TaskSet` out and
/// consume it (`TaskSet::shutdown` takes `self`) while this handle also
/// implements `Drop`; it is always `Some` until `stop()` runs.
pub struct OutboxHandle {
    outbox: Arc<Outbox>,
    tasks: Option<TaskSet>,
    /// How many passes the cold reconciler has finished.
    reconciled: watch::Receiver<u64>,
}

impl OutboxHandle {
    #[cfg(all(
        test,
        feature = "otel",
        any(
            feature = "sqlite",
            all(feature = "integration", any(feature = "pg", feature = "mysql"))
        )
    ))]
    pub(super) fn task_count(&self) -> usize {
        self.tasks.as_ref().map_or(0, TaskSet::len)
    }

    /// Returns the outbox for enqueue operations.
    #[must_use]
    pub fn outbox(&self) -> &Arc<Outbox> {
        &self.outbox
    }

    /// Waits until the cold reconciler has finished the pass the start gives it.
    ///
    /// After that pass a row that no wake was sent for moves only when the
    /// reconciler's idle period (a minute by default) runs out. A test that
    /// asserts such a row stays put waits for this first, instead of sleeping
    /// for a time it hopes is long enough. Returns at once if the workers have
    /// stopped.
    pub async fn first_reconcile_pass(&self) {
        let mut reconciled = self.reconciled.clone();
        // Either outcome ends the wait: `Ok` is the pass, an error means the
        // reconciler is gone and no pass will come.
        drop(reconciled.wait_for(|passes| *passes > 0).await);
    }

    /// Cancel background tasks and join all handles. Consumes self.
    ///
    /// The subscription registry is closed when `self` is dropped at the end of
    /// this scope (see the `Drop` impl below), after the workers have stopped.
    pub async fn stop(mut self) {
        if let Some(tasks) = self.tasks.take() {
            tasks.shutdown().await;
        }
    }
}

impl Drop for OutboxHandle {
    fn drop(&mut self) {
        // Dropping the handle is a supported shutdown path - `TaskSet`'s own
        // drop cancels every worker token and aborts tasks - so it must give the same guarantee
        // `stop` does. Closing the registry drops its senders, which makes an
        // awaiting subscription yield `None`: the documented signal that this
        // process can no longer answer. Without it the caller waits for ever,
        // since it necessarily holds the `Arc` that owns the registry and
        // nothing else would drop the senders. `close` is idempotent, so the
        // `stop` path closing here a second time is harmless.
        self.outbox.trace_mailbox().registry().close();
    }
}
