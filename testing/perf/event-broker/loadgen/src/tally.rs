//! Correctness tallies: which seqs a producer had acked and a consumer
//! received, and whether delivery kept partition and key order.

use std::collections::{BTreeMap, HashMap};
use std::fmt;

use event_broker_sdk::{EventV1, GtsInstanceId, GtsTypeId};
use serde::{Serialize, Serializer};
use uuid::Uuid;

use crate::error::LoadgenError;
use crate::phase::PartitionKey;

/// How many violation examples a report keeps per check.
pub const MAX_EXAMPLES: usize = 10;

const LABEL_MAX_LEN: usize = 64;

/// A set of `u64` values kept as sorted, disjoint, inclusive ranges.
///
/// Serializes as a list of `[lo, hi]` pairs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IntervalSet {
    /// Range start to range end, both inclusive.
    ranges: BTreeMap<u64, u64>,
}

impl IntervalSet {
    /// Adds `value`, merging it with an adjacent range on either side.
    /// Returns `false` when the value was already present.
    pub fn insert(&mut self, value: u64) -> bool {
        let left = self
            .ranges
            .range(..=value)
            .next_back()
            .map(|(&lo, &hi)| (lo, hi));
        if let Some((_, left_hi)) = left
            && value <= left_hi
        {
            return false;
        }
        let mut lo = value;
        let mut hi = value;
        if let Some((left_lo, left_hi)) = left
            && left_hi.checked_add(1) == Some(value)
        {
            lo = left_lo;
        }
        if let Some(next) = value.checked_add(1)
            && let Some(right_hi) = self.ranges.remove(&next)
        {
            hi = right_hi;
        }
        self.ranges.insert(lo, hi);
        true
    }

    /// The ranges, ascending.
    #[must_use]
    pub fn ranges(&self) -> Vec<[u64; 2]> {
        self.ranges.iter().map(|(&lo, &hi)| [lo, hi]).collect()
    }
}

impl Serialize for IntervalSet {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.ranges().serialize(serializer)
    }
}

/// A producer's name inside a subject: `[A-Za-z0-9-]{1,64}`, so it never
/// holds the subject's `:` separator.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProducerLabel(String);

impl ProducerLabel {
    /// Checks `label` against the grammar.
    ///
    /// # Errors
    ///
    /// [`LoadgenError::InvalidLabel`] when the label is empty, longer than 64
    /// characters, or holds a character outside `[A-Za-z0-9-]`.
    pub fn new(label: impl Into<String>) -> Result<Self, LoadgenError> {
        let label = label.into();
        if label.is_empty()
            || label.len() > LABEL_MAX_LEN
            || !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return Err(LoadgenError::InvalidLabel(label));
        }
        Ok(Self(label))
    }

    /// The label of producer `producer` in phase `phase_index`: `ph<i>p<p>`.
    #[must_use]
    pub fn for_producer(phase_index: u32, producer: u32) -> Self {
        Self(format!("{}{producer}", phase_prefix(phase_index)))
    }

    /// The label text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProducerLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The label prefix every producer of phase `phase_index` shares.
fn phase_prefix(phase_index: u32) -> String {
    format!("ph{phase_index}p")
}

/// What a producer writes into an event's `subject` so a consumer can tally
/// it: `<run_id>:<label>:<seq>:<sent_at_ns>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubjectTally {
    pub run_id: Uuid,
    pub label: ProducerLabel,
    /// The event's 1-based number within its producer.
    pub seq: u64,
    /// Wall-clock nanoseconds where the event's latency starts: the slot's due
    /// time in an open loop, the send time in a closed one.
    pub sent_at_ns: u64,
}

impl SubjectTally {
    /// Reads a subject back; `None` when it is not in the loadgen's format.
    #[must_use]
    pub fn parse(subject: &str) -> Option<Self> {
        let mut parts = subject.split(':');
        let run_id = Uuid::parse_str(parts.next()?).ok()?;
        let label = ProducerLabel::new(parts.next()?).ok()?;
        let seq = parts.next()?.parse().ok()?;
        let sent_at_ns = parts.next()?.parse().ok()?;
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            run_id,
            label,
            seq,
            sent_at_ns,
        })
    }
}

impl fmt::Display for SubjectTally {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}:{}:{}",
            self.run_id, self.label, self.seq, self.sent_at_ns
        )
    }
}

/// What a consumer tally needs to know about the phase.
#[derive(Debug, Clone)]
pub struct TallyScope {
    pub run_id: Uuid,
    pub phase_index: u32,
    /// Each event type's topic: a delivered event names its type, not its topic.
    pub topic_of_type: HashMap<GtsTypeId, GtsInstanceId>,
    pub partition_key: PartitionKey,
}

/// A violation count plus the first [`MAX_EXAMPLES`] examples.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OrderViolations<E> {
    pub violations: u64,
    pub examples: Vec<E>,
}

impl<E> Default for OrderViolations<E> {
    fn default() -> Self {
        Self {
            violations: 0,
            examples: Vec::new(),
        }
    }
}

impl<E> OrderViolations<E> {
    fn record(&mut self, example: E) {
        self.violations += 1;
        if self.examples.len() < MAX_EXAMPLES {
            self.examples.push(example);
        }
    }
}

/// A broker `sequence` that did not increase within one partition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PartitionExample {
    pub topic: String,
    pub partition: u32,
    pub previous: i64,
    pub sequence: i64,
}

/// A producer seq that did not increase for one key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KeyExample {
    pub producer: String,
    pub key: Uuid,
    pub previous: u64,
    pub seq: u64,
}

/// The key-order check: run, or skipped because the partition key is the
/// event id, which gives every event its own key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyOrder {
    Checked(OrderViolations<KeyExample>),
    Skipped,
}

impl Serialize for KeyOrder {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Checked(violations) => violations.serialize(serializer),
            Self::Skipped => serializer.serialize_str("skipped"),
        }
    }
}

/// End-to-end latency in nanoseconds: count, min, max and sum.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct LatencyStats {
    pub count: u64,
    pub min: u64,
    pub max: u64,
    pub sum: u64,
}

impl LatencyStats {
    fn record(&mut self, ns: u64) {
        self.min = if self.count == 0 {
            ns
        } else {
            self.min.min(ns)
        };
        self.max = self.max.max(ns);
        self.sum = self.sum.saturating_add(ns);
        self.count += 1;
    }
}

/// A consumer tally's numbers, as the report carries them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TallyReport {
    pub events: u64,
    pub foreign: u64,
    pub duplicates: u64,
    pub received: BTreeMap<String, IntervalSet>,
    pub partition_order: OrderViolations<PartitionExample>,
    pub key_order: KeyOrder,
    pub e2e_ns: LatencyStats,
    pub first_event_unix_ns: Option<u64>,
    pub last_event_unix_ns: Option<u64>,
}

/// Everything one consumer group observed.
#[derive(Debug)]
pub struct ConsumerTally {
    run_id: Uuid,
    label_prefix: String,
    topic_of_type: HashMap<GtsTypeId, GtsInstanceId>,
    events: u64,
    foreign: u64,
    duplicates: u64,
    received: BTreeMap<ProducerLabel, IntervalSet>,
    last_sequence: HashMap<(GtsInstanceId, u32), i64>,
    /// The broker sequences each partition has delivered, to tell a foreign
    /// event's redelivery from its first arrival.
    seen_sequences: HashMap<(GtsInstanceId, u32), IntervalSet>,
    partition_order: OrderViolations<PartitionExample>,
    last_seq: HashMap<(ProducerLabel, Uuid), u64>,
    key_order: KeyOrder,
    e2e_ns: LatencyStats,
    first_event_unix_ns: Option<u64>,
    last_event_unix_ns: Option<u64>,
}

impl ConsumerTally {
    /// An empty tally; key order is skipped when the partition key is the
    /// event id.
    #[must_use]
    pub fn new(scope: TallyScope) -> Self {
        let key_order = match scope.partition_key {
            PartitionKey::TenantId => KeyOrder::Checked(OrderViolations::default()),
            PartitionKey::Id => KeyOrder::Skipped,
        };
        Self {
            run_id: scope.run_id,
            label_prefix: phase_prefix(scope.phase_index),
            topic_of_type: scope.topic_of_type,
            events: 0,
            foreign: 0,
            duplicates: 0,
            received: BTreeMap::new(),
            last_sequence: HashMap::new(),
            seen_sequences: HashMap::new(),
            partition_order: OrderViolations::default(),
            last_seq: HashMap::new(),
            key_order,
            e2e_ns: LatencyStats::default(),
            first_event_unix_ns: None,
            last_event_unix_ns: None,
        }
    }

    /// Tallies one delivered event, received at `received_at_ns`.
    ///
    /// A foreign event (an unknown type, or a subject from another run or
    /// phase) counts as foreign on every arrival. A reconnect redelivers from
    /// the persisted cursor, so a redelivery records no order violation and
    /// moves neither order check's last value:
    /// - This run's and phase's own event is a redelivery when its seq was
    ///   already received for its producer. It counts only as a duplicate.
    /// - A foreign event of a known type is a redelivery when its partition
    ///   already delivered its broker sequence.
    ///
    /// Every other event of a known type goes through the partition-order
    /// check, and its broker sequence counts as delivered. So an own event
    /// that is not a duplicate is checked even on a delivered broker sequence,
    /// which only a broker fault produces. A negative broker sequence is
    /// never counted as delivered.
    pub fn observe(&mut self, event: &EventV1, received_at_ns: u64) {
        self.events += 1;
        self.first_event_unix_ns.get_or_insert(received_at_ns);
        self.last_event_unix_ns = Some(received_at_ns);

        let Some(topic) = self.topic_of_type.get(event.event_type()).cloned() else {
            self.foreign += 1;
            return;
        };
        let subject = SubjectTally::parse(event.subject()).filter(|subject| {
            subject.run_id == self.run_id && subject.label.as_str().starts_with(&self.label_prefix)
        });
        if let Some(subject) = &subject
            && !self
                .received
                .entry(subject.label.clone())
                .or_default()
                .insert(subject.seq)
        {
            self.duplicates += 1;
            return;
        }

        let (Some(sequence), Some(number)) = (event.sequence(), event.partition()) else {
            self.foreign += 1;
            return;
        };
        let sequence = sequence.as_i64();
        let partition = (topic.clone(), number);
        if let Ok(delivered) = u64::try_from(sequence)
            && !self
                .seen_sequences
                .entry(partition.clone())
                .or_default()
                .insert(delivered)
            && subject.is_none()
        {
            self.foreign += 1;
            return;
        }
        let previous = self.last_sequence.insert(partition, sequence);
        if let Some(previous) = previous
            && sequence <= previous
        {
            self.partition_order.record(PartitionExample {
                topic: topic.to_string(),
                partition: number,
                previous,
                sequence,
            });
        }

        let Some(subject) = subject else {
            self.foreign += 1;
            return;
        };
        if let KeyOrder::Checked(violations) = &mut self.key_order {
            let previous = self
                .last_seq
                .insert((subject.label.clone(), event.subject_tenant()), subject.seq);
            if let Some(previous) = previous
                && subject.seq <= previous
            {
                violations.record(KeyExample {
                    producer: subject.label.to_string(),
                    key: event.subject_tenant(),
                    previous,
                    seq: subject.seq,
                });
            }
        }
        self.e2e_ns
            .record(received_at_ns.saturating_sub(subject.sent_at_ns));
    }

    /// The tally's numbers so far.
    #[must_use]
    pub fn report(&self) -> TallyReport {
        TallyReport {
            events: self.events,
            foreign: self.foreign,
            duplicates: self.duplicates,
            received: self
                .received
                .iter()
                .map(|(label, set)| (label.to_string(), set.clone()))
                .collect(),
            partition_order: self.partition_order.clone(),
            key_order: self.key_order.clone(),
            e2e_ns: self.e2e_ns.clone(),
            first_event_unix_ns: self.first_event_unix_ns,
            last_event_unix_ns: self.last_event_unix_ns,
        }
    }
}

#[cfg(test)]
#[path = "tally_tests.rs"]
mod tests;
