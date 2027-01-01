//! The phase file the runner writes for one loadgen run, and the checks that
//! refuse what the thin slice cannot run.

use std::num::{NonZeroU32, NonZeroU64, NonZeroUsize};
use std::path::Path;

use event_broker_sdk::{GtsInstanceId, GtsTypeId};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::error::LoadgenError;
use crate::shapes::ShapeGenerator;
use crate::tally::{ProducerLabel, SubjectTally};

/// The `source` every loadgen event carries.
pub const SOURCE: &str = "eb-perf-loadgen";

/// The longest `occurred_at` a publish body carries (nanosecond precision).
const LONGEST_OCCURRED_AT: &str = "2026-01-01T00:00:00.000000000Z";

/// One phase of a run, as the runner resolved it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhaseSpec {
    pub run_id: Uuid,
    pub phase: PhaseInfo,
    pub broker_url: String,
    pub consumers_start_at_unix_ns: u64,
    pub start_at_unix_ns: u64,
    pub end_at_unix_ns: u64,
    pub drain_deadline_unix_ns: u64,
    pub quiet_period_ms: u64,
    pub request_timeout_ms: u64,
    pub partition_key: PartitionKey,
    pub tenants: Vec<Uuid>,
    pub batch: BatchLimits,
    pub encoding: String,
    pub topics: Vec<TopicSpec>,
    pub producers: Option<ProducersSpec>,
    pub consumers: Option<ConsumersSpec>,
    pub prefill: Option<Value>,
}

/// Which phase of the run this is.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhaseInfo {
    pub index: u32,
    pub name: String,
    pub scenario: String,
}

/// The event member the broker derives the partition from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartitionKey {
    TenantId,
    Id,
}

/// The broker's batch limits.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BatchLimits {
    pub max_size: u32,
    pub max_payload_bytes: u64,
}

/// A topic and the event types published to it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TopicSpec {
    pub id: GtsInstanceId,
    pub event_types: Vec<EventTypeSpec>,
}

/// An event type, its body shape and its share of a producer's events.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventTypeSpec {
    pub id: GtsTypeId,
    pub shape: String,
    pub params: Map<String, Value>,
    pub weight: u32,
    pub body: Option<BodySpec>,
}

/// How big an event body is.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BodySpec {
    pub distribution: String,
    /// The body size in bytes, already parsed by the runner.
    pub bytes: u64,
}

/// The phase's producers.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProducersSpec {
    /// Producers across every replica.
    pub count: u32,
    pub keys: NonZeroU32,
    pub mode: String,
    /// `tenant_wide` publishes unowned events as the tenant's worker; `user_scoped`
    /// publishes `subject_owner = U` as the user the producer binds to.
    #[serde(default = "default_identity")]
    pub identity: String,
    /// The `subject_type` every event of the phase carries: the kind of the event's
    /// subject (the tenant's worker or the bound user), never the loadgen itself.
    pub subject_type: GtsTypeId,
    pub batch_size: NonZeroU32,
    pub rate: RateSpec,
    /// Indexes into [`PhaseSpec::topics`].
    pub topics: Vec<usize>,
}

/// How fast the producers send.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RateSpec {
    pub kind: RateKind,
    /// Events per second across every producer of the phase.
    pub events_per_second: Option<NonZeroU64>,
    pub profile: Option<Value>,
}

/// Closed loop: back to back. Open loop: at a fixed rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RateKind {
    Closed,
    Open,
}

/// The phase's consumer groups.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsumersSpec {
    /// Consumer groups across every replica.
    pub groups: u32,
    pub members_per_group: NonZeroU32,
    pub transport: String,
    pub start: String,
    /// `entire_tenant` reads every event of the named tenants; `only_mine` reads the
    /// caller's own events through one `Caller` interest per topic.
    #[serde(default = "default_ownership")]
    pub ownership: String,
    /// Indexes into [`PhaseSpec::topics`].
    pub topics: Vec<usize>,
}

impl PhaseSpec {
    /// Reads and checks a phase file.
    ///
    /// # Errors
    ///
    /// [`LoadgenError::ReadPhase`] when the file cannot be read, and the
    /// errors of [`PhaseSpec::from_json`].
    pub fn load(path: &Path) -> Result<Self, LoadgenError> {
        let text = std::fs::read_to_string(path).map_err(|source| LoadgenError::ReadPhase {
            path: path.display().to_string(),
            source,
        })?;
        Self::from_json(&text)
    }

    /// Parses and checks a phase file's text.
    ///
    /// # Errors
    ///
    /// [`LoadgenError::Unsupported`] for a field value the thin slice does not
    /// run yet, [`LoadgenError::PhaseJson`] for text that does not parse, and
    /// [`LoadgenError::Invalid`] for values that contradict each other.
    pub fn from_json(text: &str) -> Result<Self, LoadgenError> {
        let spec: Self = serde_json::from_str(text)?;
        spec.check()?;
        Ok(spec)
    }

    /// The topic behind a validated index.
    ///
    /// # Panics
    ///
    /// Only on a broken internal invariant: [`PhaseSpec::from_json`] refuses
    /// every out-of-range topic index.
    #[must_use]
    pub fn topic(&self, index: usize) -> &TopicSpec {
        &self.topics[index]
    }

    fn check(&self) -> Result<(), LoadgenError> {
        require_value("encoding", &self.encoding, "text")?;
        if let Some(prefill) = &self.prefill {
            return Err(unsupported("prefill", prefill.to_string()));
        }
        if let Some(producers) = &self.producers {
            require_value("producers.mode", &producers.mode, "stateless")?;
            require_one_of(
                "producers.identity",
                &producers.identity,
                &["tenant_wide", "user_scoped"],
            )?;
            if let Some(profile) = &producers.rate.profile {
                return Err(unsupported("producers.rate.profile", profile.to_string()));
            }
        }
        if let Some(consumers) = &self.consumers {
            require_value("consumers.transport", &consumers.transport, "multipart")?;
            require_value("consumers.start", &consumers.start, "latest")?;
            require_one_of(
                "consumers.ownership",
                &consumers.ownership,
                &["entire_tenant", "only_mine"],
            )?;
            if consumers.ownership == "only_mine" {
                match &self.producers {
                    None => {
                        return Err(LoadgenError::Invalid(
                            "consumers.ownership only_mine needs a producers block".to_owned(),
                        ));
                    }
                    Some(producers) if producers.identity != "user_scoped" => {
                        return Err(LoadgenError::Invalid(
                            "consumers.ownership only_mine needs producers.identity user_scoped"
                                .to_owned(),
                        ));
                    }
                    Some(_) => {}
                }
            }
            if consumers.members_per_group.get() > 1 {
                return Err(unsupported(
                    "consumers.members_per_group",
                    consumers.members_per_group.to_string(),
                ));
            }
        }
        require_non_empty("tenants", &self.tenants)?;
        for (topic_index, topic) in self.topics.iter().enumerate() {
            require_non_empty(
                &format!("topics[{topic_index}].event_types"),
                &topic.event_types,
            )?;
            for (type_index, event_type) in topic.event_types.iter().enumerate() {
                let place = format!("topics[{topic_index}].event_types[{type_index}]");
                self.check_body_size(&place, event_type)?;
                event_type.generator(&place)?;
            }
        }
        if let Some(producers) = &self.producers {
            self.check_topic_indexes("producers.topics", &producers.topics)?;
            self.check_producers(producers)?;
        }
        if let Some(consumers) = &self.consumers {
            self.check_topic_indexes("consumers.topics", &consumers.topics)?;
        }
        Ok(())
    }

    /// Refuses a body no batch can carry. A generator builds its body whole, so
    /// this runs before one is made: a size typo must not exhaust the memory.
    fn check_body_size(&self, place: &str, event_type: &EventTypeSpec) -> Result<(), LoadgenError> {
        let limit = self.batch.max_payload_bytes;
        match &event_type.body {
            Some(body) if body.bytes > limit => Err(LoadgenError::Invalid(format!(
                "{place} body.bytes {} exceeds batch.max_payload_bytes {limit}",
                body.bytes
            ))),
            _ => Ok(()),
        }
    }

    fn check_topic_indexes(&self, field: &str, indexes: &[usize]) -> Result<(), LoadgenError> {
        require_non_empty(field, indexes)?;
        for (position, &index) in indexes.iter().enumerate() {
            if index >= self.topics.len() {
                return Err(LoadgenError::Invalid(format!(
                    "{field}[{position}] = {index} is out of range for {} topics",
                    self.topics.len()
                )));
            }
        }
        Ok(())
    }

    fn check_producers(&self, producers: &ProducersSpec) -> Result<(), LoadgenError> {
        if producers.rate.kind == RateKind::Open && producers.rate.events_per_second.is_none() {
            return Err(LoadgenError::Invalid(
                "producers.rate is open but events_per_second is null".to_owned(),
            ));
        }
        let batch_size = producers.batch_size.get();
        if batch_size > self.batch.max_size {
            return Err(LoadgenError::Invalid(format!(
                "producers.batch_size {batch_size} exceeds batch.max_size {}",
                self.batch.max_size
            )));
        }
        let largest = self.largest_event_bytes(producers)?;
        let request = u64::from(batch_size).saturating_mul(largest);
        if request > self.batch.max_payload_bytes {
            return Err(LoadgenError::Invalid(format!(
                "producers.batch_size {batch_size} x largest event {largest} bytes = {request} \
                 bytes exceeds batch.max_payload_bytes {}",
                self.batch.max_payload_bytes
            )));
        }
        Ok(())
    }

    /// The encoded size of the largest event the producers can send: every
    /// event type of their topics, with the longest subject the phase can
    /// produce and a nanosecond `occurred_at`.
    fn largest_event_bytes(&self, producers: &ProducersSpec) -> Result<u64, LoadgenError> {
        let subject = SubjectTally {
            run_id: self.run_id,
            label: ProducerLabel::for_producer(self.phase.index, producers.count.saturating_sub(1)),
            seq: u64::MAX,
            sent_at_ns: u64::MAX,
        }
        .to_string();
        let mut largest = 0;
        for &topic_index in &producers.topics {
            for (type_index, event_type) in self.topic(topic_index).event_types.iter().enumerate() {
                let generator = event_type
                    .generator(&format!("topics[{topic_index}].event_types[{type_index}]"))?;
                let envelope = json!({
                    "id": Uuid::nil(),
                    "type": event_type.id.to_string(),
                    "subject_tenant": Uuid::nil(),
                    "source": SOURCE,
                    "subject": subject,
                    "subject_type": producers.subject_type.to_string(),
                    "occurred_at": LONGEST_OCCURRED_AT,
                    "data": generator.value(),
                });
                let bytes = u64::try_from(envelope.to_string().len()).unwrap_or(u64::MAX);
                largest = largest.max(bytes);
            }
        }
        Ok(largest)
    }
}

impl EventTypeSpec {
    /// The body generator this type asks for; `place` names the type in an
    /// error (`topics[0].event_types[1]`).
    ///
    /// # Errors
    ///
    /// [`LoadgenError::Unsupported`] for a shape other than `empty` and `flat`
    /// or a body distribution other than `fixed`; [`LoadgenError::Invalid`] for
    /// a `flat` type without a body, without a positive `params.fields`, or
    /// with a body below its minimum size.
    pub fn generator(&self, place: &str) -> Result<ShapeGenerator, LoadgenError> {
        match self.shape.as_str() {
            "empty" => Ok(ShapeGenerator::empty()),
            "flat" => {
                let Some(body) = &self.body else {
                    return Err(LoadgenError::Invalid(format!(
                        "{place} is flat but has no body"
                    )));
                };
                require_value(
                    &format!("{place}.body.distribution"),
                    &body.distribution,
                    "fixed",
                )?;
                let fields = self
                    .params
                    .get("fields")
                    .and_then(Value::as_u64)
                    .and_then(|fields| usize::try_from(fields).ok())
                    .and_then(NonZeroUsize::new)
                    .ok_or_else(|| {
                        LoadgenError::Invalid(format!(
                            "{place} params.fields must be an integer of at least 1"
                        ))
                    })?;
                let bytes = usize::try_from(body.bytes).map_err(|_| {
                    LoadgenError::Invalid(format!("{place} body.bytes {} is too large", body.bytes))
                })?;
                ShapeGenerator::flat(fields, bytes)
            }
            other => Err(unsupported(&format!("{place}.shape"), other.to_owned())),
        }
    }
}

/// Which producers and consumer groups this replica runs: index `i` belongs to
/// replica `i % replicas`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplicaSlot {
    replica: u32,
    replicas: u32,
}

impl ReplicaSlot {
    /// Replica `replica` of `replicas`.
    ///
    /// # Errors
    ///
    /// [`LoadgenError::InvalidReplica`] when `replica` is not below `replicas`.
    pub fn new(replica: u32, replicas: u32) -> Result<Self, LoadgenError> {
        if replica >= replicas {
            return Err(LoadgenError::InvalidReplica { replica, replicas });
        }
        Ok(Self { replica, replicas })
    }

    /// The indexes below `count` this replica owns, ascending.
    #[must_use]
    pub fn owned(self, count: u32) -> Vec<u32> {
        (0..count)
            .filter(|index| index.rem_euclid(self.replicas) == self.replica)
            .collect()
    }
}

fn default_identity() -> String {
    "tenant_wide".to_owned()
}

fn default_ownership() -> String {
    "entire_tenant".to_owned()
}

fn unsupported(field: &str, value: String) -> LoadgenError {
    LoadgenError::Unsupported {
        field: field.to_owned(),
        value,
    }
}

fn require_value(field: &str, value: &str, supported: &str) -> Result<(), LoadgenError> {
    if value != supported {
        return Err(unsupported(field, value.to_owned()));
    }
    Ok(())
}

fn require_one_of(field: &str, value: &str, supported: &[&str]) -> Result<(), LoadgenError> {
    if supported.contains(&value) {
        return Ok(());
    }
    Err(LoadgenError::Invalid(format!(
        "{field} {value} is not one of {}",
        supported.join(", ")
    )))
}

fn require_non_empty<T>(field: &str, values: &[T]) -> Result<(), LoadgenError> {
    if values.is_empty() {
        return Err(LoadgenError::Invalid(format!("{field} is empty")));
    }
    Ok(())
}

#[cfg(test)]
#[path = "phase_tests.rs"]
mod tests;
