#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "a failed assertion is a test failure"
)]
//! What the counting functions record, read back through an in-memory
//! exporter, without a database.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, SdkMeterProvider, Temporality};

use super::{
    CLOCK_SHARDS, CommitClock, OutboxMetrics, QueueMetrics, SHARD_GENERATION, Sample, Stamp, Tally,
};
use crate::outbox::batch::Rejection;
use crate::outbox::handler::{HandlerResult, OutboxMessage};
use crate::outbox::metrics::names;
use crate::outbox::types::OutboxMessageId;

/// A meter provider whose exports land in memory, each one holding only what
/// was recorded since the previous.
struct Recorder {
    provider: SdkMeterProvider,
    exporter: InMemoryMetricExporter,
}

/// One export: `(metric, sorted attributes) -> value`, histograms as their
/// count.
type Points = BTreeMap<(String, Vec<(String, String)>), f64>;

impl Recorder {
    fn new() -> Self {
        let exporter = opentelemetry_sdk::metrics::InMemoryMetricExporterBuilder::new()
            .with_temporality(Temporality::Delta)
            .build();
        let provider = SdkMeterProvider::builder()
            .with_periodic_exporter(exporter.clone())
            .build();
        Self { provider, exporter }
    }

    fn metrics(&self) -> OutboxMetrics {
        OutboxMetrics::with_meter(&self.provider.meter("otel-tests"), "t")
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
            delivery_lags: n(names::DELIVERY_LAG, None),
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
fn the_commit_clock_starts_with_the_first_collection() {
    let recorder = Recorder::new();
    let metrics = recorder.metrics();
    let queue = metrics.register("q", &[1]);
    let unstamped = |points: &Points, lag| get(points, names::LAG_UNSTAMPED, Some(("lag", lag)));

    // Before any collection nothing reads the lags: no stamp is kept.
    Tally::of(&queue, 2).fire(&ids(10..12));
    queue.sequenced(1, 0, [10, 11].into_iter());
    queue.acked_batch(&batch()[..2], &HandlerResult::Success);
    let before = recorder.read();
    assert!((get(&before, names::ENQUEUED, None) - 2.0).abs() < f64::EPSILON);
    assert!((unstamped(&before, "sequencing") - 2.0).abs() < f64::EPSILON);
    assert!(get(&before, names::SEQUENCING_LAG, None).abs() < f64::EPSILON);
    assert!((unstamped(&before, "delivery") - 2.0).abs() < f64::EPSILON);
    assert!((get(&before, names::DELIVERY_LAG, None) - 2.0).abs() < f64::EPSILON);

    // That read was a collection: from now on the stamps follow the messages.
    Tally::of(&queue, 2).fire(&ids(20..22));
    queue.sequenced(1, 0, [20, 21].into_iter());
    queue.acked_batch(&batch()[..2], &HandlerResult::Success);
    let after = recorder.read();
    assert!(unstamped(&after, "sequencing").abs() < f64::EPSILON);
    assert!((get(&after, names::SEQUENCING_LAG, None) - 2.0).abs() < f64::EPSILON);
    assert!(unstamped(&after, "delivery").abs() < f64::EPSILON);
    assert!((get(&after, names::DELIVERY_LAG, None) - 2.0).abs() < f64::EPSILON);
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
    board.stale_after.store(
        u64::try_from(Duration::from_secs(1).as_nanos()).unwrap(),
        std::sync::atomic::Ordering::Relaxed,
    );
    let sample = Sample {
        dead_letters: 7,
        ..Sample::default()
    };
    board.post(&queue.0.attributes, sample, Instant::now());
    let fresh = recorder.read();
    assert!((get(&fresh, names::DEAD_LETTERS, None) - 7.0).abs() < f64::EPSILON);

    let old = Instant::now().checked_sub(Duration::from_secs(2)).unwrap();
    board.post(&queue.0.attributes, sample, old);
    let stale = recorder.read();
    assert!(
        !stale.keys().any(|(name, _)| name == names::DEAD_LETTERS),
        "{stale:?}"
    );
}

#[test]
fn a_collection_asks_for_a_sample() {
    let recorder = Recorder::new();
    let metrics = recorder.metrics();
    let board = &metrics.shared.board;
    assert!(!board.asked.load(std::sync::atomic::Ordering::Relaxed));
    assert!(!metrics.shared.clock_on());
    recorder.read();
    assert!(
        board
            .asked
            .swap(false, std::sync::atomic::Ordering::Relaxed)
    );
    assert!(metrics.shared.clock_on());
}
