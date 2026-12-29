#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed assertion is a test failure"
)]
//! What the counting functions record, read back through an in-memory
//! exporter, without a database.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
use opentelemetry_sdk::metrics::{
    InMemoryMetricExporter, PeriodicReader, SdkMeterProvider, Temporality,
};

use super::{
    CLOCK_SHARDS, CommitClock, Latest, OutboxMetrics, QueueMetrics, SECONDS_BOUNDARIES,
    SHARD_GENERATION, Sample, Stamp, Tally,
};
use crate::outbox::batch::Rejection;
use crate::outbox::handler::{HandlerResult, OutboxMessage};
use crate::outbox::metrics::names;
use crate::outbox::prioritizer::SharedPrioritizer;
use crate::outbox::types::OutboxMessageId;
use crate::outbox::{OnCommit, Wake, WorkerTuning};

/// A meter provider whose exports land in memory, each one holding only what
/// was recorded since the previous. It collects only when [`Recorder::read`]
/// asks: its reader's timer never fires within a test, whatever
/// `OTEL_METRIC_EXPORT_INTERVAL` says.
struct Recorder {
    provider: std::sync::Arc<SdkMeterProvider>,
    exporter: InMemoryMetricExporter,
}

/// The export interval of a test's reader: longer than any test runs.
const NEVER: Duration = Duration::from_hours(365 * 24);

/// One export: `(metric, sorted attributes) -> value`, histograms as their
/// count.
type Points = BTreeMap<(String, Vec<(String, String)>), f64>;

impl Recorder {
    fn new() -> Self {
        Self::with_gauges(true)
    }

    fn with_gauges(gauges: bool) -> Self {
        let exporter = opentelemetry_sdk::metrics::InMemoryMetricExporterBuilder::new()
            .with_temporality(Temporality::Delta)
            .build();
        let reader = PeriodicReader::builder(exporter.clone())
            .with_interval(NEVER)
            .build();
        let provider = SdkMeterProvider::builder()
            .with_reader(reader)
            .with_view(move |i: &opentelemetry_sdk::metrics::Instrument| {
                (!gauges && i.kind() == opentelemetry_sdk::metrics::InstrumentKind::ObservableGauge)
                    .then(|| {
                        opentelemetry_sdk::metrics::Stream::builder()
                            .with_aggregation(opentelemetry_sdk::metrics::Aggregation::Drop)
                            .build()
                            .unwrap()
                    })
            })
            .build();
        Self {
            provider: std::sync::Arc::new(provider),
            exporter,
        }
    }

    fn metrics(&self) -> OutboxMetrics {
        OutboxMetrics::with_provider(&(self.provider.clone() as std::sync::Arc<_>), "t")
    }

    /// What was recorded since the last read. Each read is a collection.
    fn read(&self) -> Points {
        self.exporter.reset();
        self.provider.force_flush().unwrap();
        let mut points = Points::new();
        for metric in self
            .exporter
            .get_finished_metrics()
            .unwrap()
            .iter()
            .flat_map(ResourceMetrics::scope_metrics)
            .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
        {
            let mut put = |attrs: &mut dyn Iterator<Item = &opentelemetry::KeyValue>, v: f64| {
                let mut attrs: Vec<_> = attrs
                    .map(|kv| (kv.key.as_str().to_owned(), kv.value.to_string()))
                    .collect();
                attrs.sort();
                *points.entry((metric.name().to_owned(), attrs)).or_default() += v;
            };
            #[allow(clippy::cast_precision_loss, reason = "small test values")]
            match metric.data() {
                AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                    for dp in sum.data_points() {
                        put(&mut dp.attributes(), dp.value() as f64);
                    }
                }
                AggregatedMetrics::U64(MetricData::Gauge(g)) => {
                    for dp in g.data_points() {
                        put(&mut dp.attributes(), dp.value() as f64);
                    }
                }
                AggregatedMetrics::F64(MetricData::Gauge(g)) => {
                    for dp in g.data_points() {
                        put(&mut dp.attributes(), dp.value());
                    }
                }
                AggregatedMetrics::F64(MetricData::Histogram(h)) => {
                    for dp in h.data_points() {
                        put(&mut dp.attributes(), dp.count() as f64);
                    }
                }
                AggregatedMetrics::U64(MetricData::Histogram(h)) => {
                    for dp in h.data_points() {
                        put(&mut dp.attributes(), dp.count() as f64);
                    }
                }
                other => panic!("unexpected aggregation: {other:?}"),
            }
        }
        points
    }
}

fn get(points: &Points, name: &str, extra: Option<(&str, &str)>) -> f64 {
    let mut attrs = vec![
        ("outbox".to_owned(), "t".to_owned()),
        ("queue".to_owned(), "q".to_owned()),
    ];
    if let Some((k, v)) = extra {
        attrs.push((k.to_owned(), v.to_owned()));
    }
    attrs.sort();
    points
        .get(&(name.to_owned(), attrs))
        .copied()
        .unwrap_or_default()
}

/// The delivery lags that start from `clock`.
fn delivered(points: &Points, clock: &str) -> f64 {
    get(points, names::DELIVERY_LAG, Some(("clock", clock)))
}

/// Per-message outcomes one ack recorded.
#[derive(Debug, Default, PartialEq)]
struct Counted {
    ok: u64,
    retry: u64,
    reject: u64,
    dead_lettered: u64,
    delivery_lags: u64,
}

impl Counted {
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "small whole test counts"
    )]
    fn from(points: &Points) -> Self {
        let n = |name, extra| get(points, name, extra) as u64;
        Self {
            ok: n(names::HANDLED, Some(("result", "ok"))),
            retry: n(names::HANDLED, Some(("result", "retry"))),
            reject: n(names::HANDLED, Some(("result", "reject"))),
            dead_lettered: n(names::DEAD_LETTERED, None),
            // These messages have no commit stamp.
            delivery_lags: n(names::DELIVERY_LAG, Some(("clock", "row"))),
        }
    }
}

const LEN: usize = 3;

fn batch() -> Vec<OutboxMessage> {
    (1..=3)
        .map(|seq| OutboxMessage {
            partition_id: 1,
            seq,
            payload: Vec::new(),
            payload_type: "t".to_owned(),
            created_at: chrono::Utc::now() - chrono::Duration::seconds(10),
            attempts: 0,
        })
        .collect()
}

fn results() -> [HandlerResult; 3] {
    [
        HandlerResult::Success,
        HandlerResult::Retry {
            reason: "r".to_owned(),
        },
        HandlerResult::Reject {
            reason: "x".to_owned(),
        },
    ]
}

/// What a leased ack writes for each message, as `lease_guarded_ack` does
/// it: the rejections go to the dead-letter table first. Then `Success`
/// moves the cursor to the last processed message, if `processed` names one
/// in the batch; `Retry` does the same and leaves the rest for a retry (all of
/// it when the cursor stays); `Reject` dead-letters the messages from
/// `processed` on and moves the cursor past the batch.
fn expected_leased(result: &HandlerResult, processed: usize, rejected: Option<usize>) -> Counted {
    let cursor = if (1..=LEN).contains(&processed) {
        processed
    } else {
        0
    };
    let mut counted = Counted::default();
    for index in 0..LEN {
        if rejected == Some(index) {
            counted.reject += 1;
            counted.dead_lettered += 1;
            continue;
        }
        match result {
            HandlerResult::Success | HandlerResult::Retry { .. } if index < cursor => {
                counted.ok += 1;
            }
            // Not passed by the cursor: delivered again, not yet counted.
            HandlerResult::Success => {}
            HandlerResult::Retry { .. } => counted.retry += 1,
            HandlerResult::Reject { .. } if index < processed.min(LEN) => counted.ok += 1,
            HandlerResult::Reject { .. } => {
                counted.reject += 1;
                counted.dead_lettered += 1;
            }
        }
    }
    counted.delivery_lags = counted.ok;
    counted
}

#[test]
fn a_leased_ack_counts_each_message_as_the_ack_wrote_it() {
    let recorder = Recorder::new();
    let metrics = recorder.metrics();
    let queue = metrics.register("q", &[1]);
    let msgs = batch();
    let mut cases = 0;
    for result in results() {
        for processed in 0..=LEN + 1 {
            // A rejection is a message the handler went past, so it lies below
            // `processed` (a `processed` beyond the batch is a handler bug
            // the ack ignores, rejections included as they come).
            for rejected in [None, Some(0), Some(1), Some(2)] {
                if rejected.is_some_and(|r| r >= processed) {
                    continue;
                }
                recorder.read();
                let rejections: Vec<_> = rejected
                    .map(|index| Rejection {
                        index,
                        reason: "bad".to_owned(),
                    })
                    .into_iter()
                    .collect();
                queue.acked_leased(
                    &msgs,
                    &result,
                    u32::try_from(processed).unwrap(),
                    &rejections,
                );
                assert_eq!(
                    Counted::from(&recorder.read()),
                    expected_leased(&result, processed, rejected),
                    "{result:?}, processed {processed}, rejected {rejected:?}"
                );
                cases += 1;
            }
        }
    }
    assert_eq!(cases, 3 * (1 + 2 + 3 + 4 + 4));
}

/// What a case shows, the handler's result, `processed`, the rejections, and
/// what the ack counts.
type Case<'a> = (&'a str, &'a HandlerResult, u32, Vec<Rejection>, Counted);

#[test]
fn a_leased_ack_matches_the_literal_cases() {
    let recorder = Recorder::new();
    let queue = recorder.metrics().register("q", &[1]);
    let msgs = batch();
    let [success, retry, reject] = results();
    let reject_at = |index| {
        vec![Rejection {
            index,
            reason: "bad".to_owned(),
        }]
    };
    let cases: [Case<'_>; 7] = [
        (
            "the tail after a Success is not handled yet",
            &success,
            2,
            vec![],
            Counted {
                ok: 2,
                delivery_lags: 2,
                ..Counted::default()
            },
        ),
        (
            "the whole batch, Success",
            &success,
            3,
            vec![],
            Counted {
                ok: 3,
                delivery_lags: 3,
                ..Counted::default()
            },
        ),
        (
            "the processed prefix of a Retry is ok",
            &retry,
            2,
            vec![],
            Counted {
                ok: 2,
                retry: 1,
                delivery_lags: 2,
                ..Counted::default()
            },
        ),
        (
            "a Retry with no progress retries the batch",
            &retry,
            0,
            vec![],
            Counted {
                retry: 3,
                ..Counted::default()
            },
        ),
        (
            "the prefix before a Reject tail is ok",
            &reject,
            1,
            vec![],
            Counted {
                ok: 1,
                retry: 0,
                reject: 2,
                dead_lettered: 2,
                delivery_lags: 1,
            },
        ),
        (
            "a rejection inside the prefix is dead-lettered",
            &reject,
            2,
            reject_at(0),
            Counted {
                ok: 1,
                retry: 0,
                reject: 2,
                dead_lettered: 2,
                delivery_lags: 1,
            },
        ),
        (
            "processed beyond the batch advances nothing",
            &success,
            4,
            vec![],
            Counted::default(),
        ),
    ];
    for (what, result, processed, rejections, expected) in cases {
        recorder.read();
        queue.acked_leased(&msgs, result, processed, &rejections);
        assert_eq!(Counted::from(&recorder.read()), expected, "{what}");
    }
}

#[test]
fn a_transactional_ack_counts_the_whole_batch_with_its_result() {
    let recorder = Recorder::new();
    let queue = recorder.metrics().register("q", &[1]);
    let msgs = batch();
    let [success, retry, reject] = results();
    for (result, expected) in [
        (
            &success,
            Counted {
                ok: 3,
                delivery_lags: 3,
                ..Counted::default()
            },
        ),
        (
            &retry,
            Counted {
                retry: 3,
                ..Counted::default()
            },
        ),
        (
            &reject,
            Counted {
                reject: 3,
                dead_lettered: 3,
                ..Counted::default()
            },
        ),
    ] {
        recorder.read();
        queue.acked_batch(&msgs, result);
        assert_eq!(Counted::from(&recorder.read()), expected, "{result:?}");
    }
}

fn ids(range: std::ops::Range<i64>) -> Vec<OutboxMessageId> {
    range.map(OutboxMessageId).collect()
}

#[test]
fn the_commit_clock_does_not_wait_for_collection() {
    let recorder = Recorder::new();
    let metrics = recorder.metrics();
    let queue = metrics.register("q", &[1]);
    let unstamped = |points: &Points, lag| get(points, names::LAG_UNSTAMPED, Some(("lag", lag)));

    // Histograms must have commit stamps even before the first collection.
    Tally::of(&queue, 2).fire(&ids(10..12));
    queue.sequenced(1, 0, [10, 11].into_iter());
    queue.acked_batch(&batch()[..2], &HandlerResult::Success);
    let before = recorder.read();
    assert!((get(&before, names::ENQUEUED, None) - 2.0).abs() < f64::EPSILON);
    assert!(unstamped(&before, "sequencing").abs() < f64::EPSILON);
    assert!((get(&before, names::SEQUENCING_LAG, None) - 2.0).abs() < f64::EPSILON);
    assert!(unstamped(&before, "delivery").abs() < f64::EPSILON);
    assert!((delivered(&before, "commit") - 2.0).abs() < f64::EPSILON);

    // A collection does not change the clock behavior.
    Tally::of(&queue, 2).fire(&ids(20..22));
    queue.sequenced(1, 0, [20, 21].into_iter());
    queue.acked_batch(&batch()[..2], &HandlerResult::Success);
    let after = recorder.read();
    assert!(unstamped(&after, "sequencing").abs() < f64::EPSILON);
    assert!((get(&after, names::SEQUENCING_LAG, None) - 2.0).abs() < f64::EPSILON);
    assert!(unstamped(&after, "delivery").abs() < f64::EPSILON);
    assert!((delivered(&after, "commit") - 2.0).abs() < f64::EPSILON);
}

/// The sequencer that a commit's first wake starts takes every row of the
/// transaction, so the stamp of the last one must be there by then.
#[test]
fn a_commit_stamps_every_enqueue_before_its_first_wake() {
    const ENQUEUES: i64 = 300;
    const BATCH: i64 = 1000;
    let recorder = Recorder::new();
    let metrics = recorder.metrics();
    let queue = metrics.register("q", &[1]);
    let prioritizer = Arc::new(SharedPrioritizer::new());
    let mut on_commit = OnCommit::default();
    for n in 0..ENQUEUES {
        let ids = ids(n * BATCH..(n + 1) * BATCH);
        let tally = Tally::of(&queue, ids.len());
        let wake = Wake::new(ids, vec![1], Some(Arc::clone(&prioritizer))).counted(tally);
        let (entry, _handle) = wake.into_deferred(Arc::default());
        on_commit.push(entry);
    }
    let last = Stamp::Incoming(ENQUEUES * BATCH - 1);

    let last_stamp = std::thread::scope(|scope| {
        let woken = prioritizer.notifier();
        let clock = &queue.0.clock;
        let sequencer = scope.spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            // Bounded, so a fire that panics fails the test and does not hang.
            let wait = Duration::from_secs(60);
            runtime
                .block_on(async { tokio::time::timeout(wait, woken.notified()).await })
                .expect("the commit wakes");
            clock.take(last)
        });
        on_commit.fire();
        sequencer.join().unwrap()
    });
    assert!(last_stamp.is_some(), "woken before the last stamp");
}

/// A handler call that runs up to the default lease does not share a bucket
/// with calls that run longer.
#[test]
fn the_default_lease_is_a_bucket_boundary() {
    let lease = WorkerTuning::processor_default()
        .lease_duration
        .as_secs_f64();
    assert!(
        SECONDS_BOUNDARIES
            .iter()
            .any(|boundary| (boundary - lease).abs() < f64::EPSILON),
        "{lease}s is not in {SECONDS_BOUNDARIES:?}"
    );
}

/// A processor can ack a message before the sequencer's local stamp remap: the
/// delivery stamp alone is missed, and the sequencing lag is still recorded.
/// The delivery lag then starts from the row, in that clock's own series.
#[test]
fn an_ack_before_the_stamp_remap_misses_only_the_delivery_stamp() {
    let recorder = Recorder::new();
    let metrics = recorder.metrics();
    let queue = metrics.register("q", &[1]);
    Tally::of(&queue, 1).fire(&ids(10..11));
    queue.acked_batch(&batch()[..1], &HandlerResult::Success);
    queue.sequenced(1, 0, [10].into_iter());
    let points = recorder.read();
    let unstamped = |lag| get(&points, names::LAG_UNSTAMPED, Some(("lag", lag)));
    assert!((unstamped("delivery") - 1.0).abs() < f64::EPSILON);
    assert!(unstamped("sequencing").abs() < f64::EPSILON);
    assert!((get(&points, names::SEQUENCING_LAG, None) - 1.0).abs() < f64::EPSILON);
    assert!((delivered(&points, "row") - 1.0).abs() < f64::EPSILON);
    assert!(delivered(&points, "commit").abs() < f64::EPSILON);
}

/// What a gauge callback holds does not own the meter provider: the SDK shuts
/// a provider down when its last owner drops it, and that waits for the reader
/// thread, which is the thread the callback runs on.
#[test]
fn a_gauge_callback_never_owns_the_meter_provider() {
    let provider = Arc::new(SdkMeterProvider::builder().build());
    let alive = Arc::downgrade(&provider);
    let metrics = OutboxMetrics::with_provider(&(provider as Arc<_>), "t");
    let registry = metrics.shared.registry.clone();
    // The callback's view of the outbox, while the outbox stops.
    let held = registry.live();
    assert_eq!(held.len(), 1);
    drop(metrics);
    assert!(alive.upgrade().is_none(), "the callback owns the provider");
    drop(held);
    assert!(registry.live().is_empty(), "the stopped outbox is released");
}

#[test]
fn a_stamp_is_kept_per_queue() {
    let recorder = Recorder::new();
    let metrics = recorder.metrics();
    let quiet = metrics.register("q", &[1]);
    let busy = metrics.register("busy", &[2]);
    recorder.read();
    Tally::of(&quiet, 1).fire(&ids(1..2));
    // A busy queue fills its own clock many times over.
    let flood = ids(100..100 + 4 * 16_384);
    for chunk in flood.chunks(1000) {
        Tally::of(&busy, chunk.len()).fire(chunk);
    }
    quiet.sequenced(1, 0, [1].into_iter());
    let points = recorder.read();
    assert!((get(&points, names::SEQUENCING_LAG, None) - 1.0).abs() < f64::EPSILON);
    assert!(get(&points, names::LAG_UNSTAMPED, Some(("lag", "sequencing"))).abs() < f64::EPSILON);
}

#[test]
fn the_commit_clock_is_bounded() {
    let clock = CommitClock::default();
    for id in 0..100_000 {
        clock.insert(Stamp::Incoming(id), 1);
    }
    let held: usize = (0..CLOCK_SHARDS)
        .map(|shard| {
            let g = clock.lock(shard);
            g.current.len() + g.previous.len()
        })
        .sum();
    assert!(held <= 2 * CLOCK_SHARDS * SHARD_GENERATION, "{held}");
    assert!(held >= CLOCK_SHARDS * SHARD_GENERATION, "{held}");
    // The newest stamps survive.
    assert_eq!(clock.take(Stamp::Incoming(99_999)), Some(1));
    assert_eq!(clock.take(Stamp::Incoming(99_999)), None);
}

#[test]
fn a_tally_merges_runs_of_one_queue_without_allocating() {
    let recorder = Recorder::new();
    let metrics = recorder.metrics();
    let a = metrics.register("q", &[1]);
    let b = metrics.register("b", &[2]);

    let mut tally = Tally::of(&a, 2);
    tally.append(Tally::of(&a, 3), 2);
    assert!(matches!(&tally, Tally::One(q, run) if q.same(&a) && *run == (0..5)));

    tally.append(Tally::of(&b, 1), 5);
    assert_eq!(tally.runs(), 2);
    tally.append(Tally::None, 6);
    assert_eq!(tally.runs(), 2);

    let mut empty = Tally::default();
    empty.append(Tally::of(&b, 2), 4);
    assert!(matches!(&empty, Tally::One(q, run) if q.same(&b) && *run == (4..6)));

    recorder.read();
    tally.fire(&ids(1..7));
    let points = recorder.read();
    assert!((get(&points, names::ENQUEUED, None) - 5.0).abs() < f64::EPSILON);
}

#[test]
fn a_tally_past_its_ids_counts_nothing_and_does_not_panic() {
    let recorder = Recorder::new();
    let queue: QueueMetrics = recorder.metrics().register("q", &[1]);
    recorder.read();
    Tally::of(&queue, 5).fire(&ids(1..3));
    assert!(get(&recorder.read(), names::ENQUEUED, None).abs() < f64::EPSILON);
}

#[test]
fn a_stale_sample_is_not_reported() {
    let recorder = Recorder::new();
    let metrics = recorder.metrics();
    let queue = metrics.register("q", &[1]);
    let board = &metrics.shared.board;
    let sample = Sample {
        dead_letters: 7,
        ..Sample::default()
    };
    let posted = |at: Instant, stale_after: Duration| {
        board.post(
            &queue.0.attributes,
            Latest {
                sample,
                at,
                stale_after,
            },
        );
    };
    let second = Duration::from_secs(1);
    posted(Instant::now(), second);
    let fresh = recorder.read();
    assert!((get(&fresh, names::DEAD_LETTERS, None) - 7.0).abs() < f64::EPSILON);

    let old = Instant::now().checked_sub(Duration::from_secs(2)).unwrap();
    posted(old, second);
    let stale = recorder.read();
    assert!(
        !stale.keys().any(|(name, _)| name == names::DEAD_LETTERS),
        "{stale:?}"
    );

    // Each sample keeps the staleness it was taken with.
    posted(old, Duration::from_secs(3));
    let kept = recorder.read();
    assert!((get(&kept, names::DEAD_LETTERS, None) - 7.0).abs() < f64::EPSILON);
}

#[test]
fn a_collection_asks_for_a_sample() {
    let recorder = Recorder::new();
    let metrics = recorder.metrics();
    let board = &metrics.shared.board;
    assert!(!board.asked.load(std::sync::atomic::Ordering::Relaxed));
    recorder.read();
    assert!(
        board
            .asked
            .swap(false, std::sync::atomic::Ordering::Relaxed)
    );
}

/// A pass that takes the request in the middle of a collection answers the
/// whole of it: the gauges that the collection still has to read do not ask
/// again. The next collection does.
#[test]
fn the_rest_of_a_collection_does_not_ask_again() {
    let recorder = Recorder::new();
    let first = recorder.metrics();
    let second = recorder.metrics();
    let asked = |metrics: &OutboxMetrics| {
        metrics
            .shared
            .board
            .asked
            .swap(false, std::sync::atomic::Ordering::Relaxed)
    };
    // Each gauge reads the boards in turn, so a collection waits at the second
    // board when its first gauge has read the first one.
    let held = second.shared.board.posted();
    std::thread::scope(|scope| {
        let collection = scope.spawn(|| recorder.read());
        let deadline = Instant::now() + Duration::from_secs(10);
        while !asked(&first) {
            assert!(Instant::now() < deadline, "the collection did not start");
            std::thread::yield_now();
        }
        drop(held);
        collection.join().unwrap();
    });
    assert!(!asked(&first), "one collection asked twice");
    recorder.read();
    assert!(asked(&first), "the next collection asks");
}

#[test]
fn dropping_all_gauges_does_not_disable_lag_histograms() {
    let recorder = Recorder::with_gauges(false);
    let metrics = recorder.metrics();
    let queue = metrics.register("q", &[1]);
    recorder.read();
    Tally::of(&queue, 2).fire(&ids(10..12));
    queue.sequenced(1, 0, [10, 11].into_iter());
    queue.acked_batch(&batch()[..2], &HandlerResult::Success);
    let points = recorder.read();
    assert!((get(&points, names::SEQUENCING_LAG, None) - 2.0).abs() < f64::EPSILON);
    assert!((delivered(&points, "commit") - 2.0).abs() < f64::EPSILON);
    for lag in ["sequencing", "delivery"] {
        assert!(get(&points, names::LAG_UNSTAMPED, Some(("lag", lag))).abs() < f64::EPSILON);
    }
    assert!(
        !metrics
            .shared
            .board
            .asked
            .load(std::sync::atomic::Ordering::Relaxed)
    );
}

#[test]
fn restarts_reuse_callbacks_and_release_the_outbox() {
    let recorder = Recorder::new();
    let initial = recorder.metrics();
    let registry = initial.shared.registry.clone();
    let retained = std::sync::Arc::strong_count(&registry);
    let old = std::sync::Arc::downgrade(&initial.shared);
    drop(initial);
    assert!(old.upgrade().is_none(), "callbacks must not own an outbox");
    for _ in 0..100 {
        let metrics = recorder.metrics();
        assert!(std::sync::Arc::ptr_eq(&registry, &metrics.shared.registry));
        assert_eq!(std::sync::Arc::strong_count(&registry), retained);
        assert_eq!(
            registry.live().len(),
            1,
            "old entries are pruned on restart"
        );
        let shared = std::sync::Arc::downgrade(&metrics.shared);
        drop(metrics);
        assert!(shared.upgrade().is_none());
    }
    recorder.read();
    assert!(
        registry.boards().is_empty(),
        "collection prunes the final entry"
    );
}

#[test]
fn independent_providers_keep_their_registries_and_series_apart() {
    let a = Recorder::new();
    let b = Recorder::new();
    let ma = a.metrics();
    let mb = b.metrics();
    assert!(!std::sync::Arc::ptr_eq(
        &ma.shared.registry,
        &mb.shared.registry
    ));
    Tally::of(&ma.register("q", &[1]), 1).fire(&ids(1..2));
    Tally::of(&mb.register("q", &[1]), 2).fire(&ids(1..3));
    assert!((get(&a.read(), names::ENQUEUED, None) - 1.0).abs() < f64::EPSILON);
    assert!((get(&b.read(), names::ENQUEUED, None) - 2.0).abs() < f64::EPSILON);
}

#[test]
fn a_five_minute_export_reports_the_first_sample_on_its_second_collection() {
    let recorder = Recorder::new();
    let metrics = recorder.metrics();
    let queue = metrics.register("q", &[1]);
    let five_minutes_ago = Instant::now()
        .checked_sub(Duration::from_secs(300))
        .unwrap();
    let sample = Sample {
        dead_letters: 7,
        ..Sample::default()
    };
    // The first collection requests the initial sample.
    assert!(
        !recorder
            .read()
            .keys()
            .any(|(name, _)| name == names::DEAD_LETTERS)
    );
    metrics.shared.board.post(
        &queue.0.attributes,
        Latest {
            sample,
            at: five_minutes_ago,
            stale_after: super::first_sample_stale_after(Duration::from_secs(30)),
        },
    );
    // The second collection sees all six gauges, including both stages.
    let points = recorder.read();
    assert!((get(&points, names::DEAD_LETTERS, None) - 7.0).abs() < f64::EPSILON);
    for (name, stage) in [
        (names::PENDING, Some(("stage", "incoming"))),
        (names::PENDING, Some(("stage", "outgoing"))),
        (names::OLDEST_PENDING_AGE, Some(("stage", "incoming"))),
        (names::OLDEST_PENDING_AGE, Some(("stage", "outgoing"))),
        (names::OLDEST_DEAD_LETTER_AGE, None),
        (names::RETRYING_PARTITIONS, None),
        (names::OLDEST_RETRY_AGE, None),
    ] {
        assert!(
            points.keys().any(|(n, attrs)| {
                n == name
                    && stage.is_none_or(|(key, value)| {
                        attrs.iter().any(|(k, v)| k == key && v == value)
                    })
            }),
            "missing {name} {stage:?}"
        );
    }
    // The following sample uses the observed five-minute cadence.
    metrics.shared.board.post(
        &queue.0.attributes,
        Latest {
            sample,
            at: five_minutes_ago,
            stale_after: super::stale_after(Duration::from_secs(300)),
        },
    );
    assert!((get(&recorder.read(), names::DEAD_LETTERS, None) - 7.0).abs() < f64::EPSILON);
}

#[test]
fn the_initial_sample_expires_even_if_never_collected() {
    for (interval, cutoff) in [(30, 600), (300, 900)] {
        for collected in [false, true] {
            let recorder = Recorder::new();
            let metrics = recorder.metrics();
            let queue = metrics.register("q", &[1]);
            metrics.shared.board.post(
                &queue.0.attributes,
                Latest {
                    sample: Sample {
                        dead_letters: 7,
                        ..Sample::default()
                    },
                    at: Instant::now()
                        .checked_sub(Duration::from_secs(cutoff - 1))
                        .unwrap(),
                    stale_after: super::first_sample_stale_after(Duration::from_secs(interval)),
                },
            );
            if collected {
                assert!(
                    (get(&recorder.read(), names::DEAD_LETTERS, None) - 7.0).abs() < f64::EPSILON
                );
            }
            // Age the stored sample without replacing it or changing its cutoff.
            metrics.shared.board.posted()[0].latest.at = Instant::now()
                .checked_sub(Duration::from_secs(cutoff + 1))
                .unwrap();
            assert!(
                !recorder
                    .read()
                    .keys()
                    .any(|(name, _)| name == names::DEAD_LETTERS)
            );
        }
    }
}

#[test]
fn a_collection_keeps_both_stages_of_each_sample_together() {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct StopOnDrop<'a>(&'a AtomicBool);
    impl Drop for StopOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::Relaxed);
        }
    }
    let recorder = Recorder::new();
    let metrics = recorder.metrics();
    let queue = metrics.register("q", &[1]);
    let board = &metrics.shared.board;
    let attributes = &queue.0.attributes;
    let post = |incoming: u64| {
        board.post(
            attributes,
            Latest {
                sample: Sample {
                    incoming,
                    outgoing: 1 - incoming,
                    incoming_age: if incoming == 1 { 1.0 } else { 0.0 },
                    outgoing_age: if incoming == 1 { 0.0 } else { 1.0 },
                    ..Sample::default()
                },
                at: Instant::now(),
                stale_after: NEVER,
            },
        );
    };
    post(1);
    let running = AtomicBool::new(true);
    let snapshots = std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut incoming = 0;
            while running.load(Ordering::Relaxed) {
                post(incoming);
                incoming = 1 - incoming;
                std::thread::yield_now();
            }
        });
        // Stops the writer before the scope joins it, also when a read panics.
        let _stop = StopOnDrop(&running);
        (0..256).map(|_| recorder.read()).collect::<Vec<_>>()
    });
    for points in snapshots {
        for name in [names::PENDING, names::OLDEST_PENDING_AGE] {
            let sum = get(&points, name, Some(("stage", "incoming")))
                + get(&points, name, Some(("stage", "outgoing")));
            assert!((sum - 1.0).abs() < f64::EPSILON, "{name}: {points:?}");
        }
    }
}
