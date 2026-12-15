use crate::sequence::Sequence;
use chrono::{DateTime, Utc};
use uuid::Uuid;

use gts::{GtsIdPattern, GtsInstanceId, GtsTypeId};
use toolkit_utils::iso8601_duration::Iso8601Duration;

use crate::api::SubscriptionInterest;
use crate::error::EventBrokerError;
use crate::ids::ConsumerGroupId;

/// A topic as the broker's API reports it.
///
/// A topic is an instance of the topic base type, so every field here is the
/// instance's own data. How many partitions the broker gives the topic and which
/// backend stores them are the broker's own configuration and are not reported
/// here.
#[derive(Debug, Clone)]
pub struct Topic {
    pub id: GtsInstanceId,
    /// Required on the topic instance, so always present on a projected topic.
    pub description: String,
    pub retention: Option<Iso8601Duration>,
}

/// An event type as the broker's API reports it.
///
/// Projected from the event type's resolved type schema. `data_schema` is the
/// payload contract composed out of the schema's `data` narrowings, and
/// `topic`, `allowed_subject_types` and `partition_key` are resolved traits.
#[derive(Debug, Clone)]
pub struct EventType {
    pub id: GtsTypeId,
    pub topic: GtsInstanceId,
    pub description: Option<String>,
    /// Subject-type selectors: GTS **patterns** (a bare type id, a trailing-`*`
    /// wildcard, or a base type covering its subtree), matched against an event's
    /// `subject_type` at publish. Patterns, so `GtsIdPattern` rather than a
    /// concrete `GtsTypeId`.
    pub allowed_subject_types: Vec<GtsIdPattern>,
    /// JSON Pointer into an event naming the member its partition is derived
    /// from. Resolved from the type's trait, which the base defaults, so every
    /// event type reports one.
    pub partition_key: String,
    pub data_schema: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConsumerGroup {
    pub id: ConsumerGroupId,
    pub tenant: Uuid,
    pub owner_principal: Uuid,
    pub kind: ConsumerGroupKind,
    pub description: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsumerGroupKind {
    Named,
    Anonymous,
}

#[derive(Debug, Clone)]
pub struct Subscription {
    pub id: crate::ids::SubscriptionId,
    pub consumer_group: ConsumerGroupId,
    /// RFC 9110 User-Agent grammar; ASCII 1-256 bytes. Required on the wire
    /// (subscription schema); informational.
    pub client_agent: String,
    /// The member's declared interests, echoed back on the subscription.
    pub interests: Vec<SubscriptionInterest>,
    pub assigned: Vec<PartitionAssignment>,
    pub topology_version: i64,
    /// When the subscription was created (at JOIN); the stable sort key for
    /// listing subscriptions.
    pub created_at: DateTime<Utc>,
}

/// One `(topic, partition)` pair a subscription owns. The topic is named rather
/// than indexed, matching what the subscription's schema declares and what the
/// `topology` and `control` frames carry, so an assignment is readable on its own.
#[derive(Debug, Clone)]
pub struct PartitionAssignment {
    pub topic: GtsInstanceId,
    pub partition: u32,
}

#[derive(Debug, Clone)]
pub struct CreateConsumerGroupRequest {
    /// RFC 9110 User-Agent grammar; ASCII 1-256 bytes. Diagnostic only - no broker semantic.
    pub client_agent: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct PartitionRange {
    pub start_offset: Option<Sequence>,
    pub end_offset: Option<Sequence>,
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicSegment {
    pub topic: String,
    pub partition: u32,
    pub start_sequence: Sequence,
    pub end_sequence: Sequence,
    /// Optional on the wire: an empty partition has no span to report.
    pub start_time: Option<DateTime<Utc>>,
    pub end_time: Option<DateTime<Utc>>,
    /// Backend-specific per-segment opaque entries. Required in the wire response envelope.
    pub segments: Vec<serde_json::Value>,
}

/// Paginated result wrapper used by list endpoints (e.g. GET /v1/consumer-groups).
#[derive(Debug, Clone)]
pub struct Page<T> {
    pub items: Vec<T>,
    pub next_cursor: Option<String>,
    pub prev_cursor: Option<String>,
    pub limit: u32,
}

/// Query parameters for
/// [`EventBrokerApi::list_consumer_groups`](crate::api::EventBrokerApi::list_consumer_groups).
/// Built fluently; `ConsumerGroupQuery::default()` requests the first page with the
/// broker's default limit and no filter. The listing has one fixed order, by id.
///
/// ```ignore
/// let q = ConsumerGroupQuery::new().limit(50).kind(ConsumerGroupKind::Anonymous);
/// ```
#[derive(Debug, Clone, Default)]
pub struct ConsumerGroupQuery {
    /// Max items per page (broker default when unset).
    pub limit: Option<u32>,
    /// A cursor from a previous page's `next_cursor` or `prev_cursor`; valid only with the same
    /// `ids` and `kind`.
    pub cursor: Option<String>,
    /// Only these groups (any of them); empty means no id filter.
    pub ids: Vec<ConsumerGroupId>,
    /// Only groups of this kind.
    pub kind: Option<ConsumerGroupKind>,
}

impl ConsumerGroupQuery {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    #[must_use]
    pub fn limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }
    #[must_use]
    pub fn cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }
    /// Adds `id` to the groups the listing keeps.
    #[must_use]
    pub fn id(mut self, id: ConsumerGroupId) -> Self {
        self.ids.push(id);
        self
    }
    #[must_use]
    pub fn kind(mut self, kind: ConsumerGroupKind) -> Self {
        self.kind = Some(kind);
        self
    }
}

/// Query parameters for
/// [`EventBrokerApi::list_topics`](crate::api::EventBrokerApi::list_topics).
/// Built fluently; `TopicQuery::default()` requests the first page with the
/// broker's default limit and no filter. The listing has one fixed order, by id.
///
///
/// ```ignore
/// let q = TopicQuery::new().limit(50).id(topic_id);
/// ```
#[derive(Debug, Clone, Default)]
pub struct TopicQuery {
    /// Max items per page (broker default when unset).
    pub limit: Option<u32>,
    /// A cursor from a previous page's `next_cursor` or `prev_cursor`; valid only with the
    /// same `ids`.
    pub cursor: Option<String>,
    /// Only these topics (any of them); empty means no id filter.
    pub ids: Vec<GtsInstanceId>,
}

impl TopicQuery {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    #[must_use]
    pub fn limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }
    #[must_use]
    pub fn cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }
    /// Adds `id` to the topics the listing keeps.
    #[must_use]
    pub fn id(mut self, id: GtsInstanceId) -> Self {
        self.ids.push(id);
        self
    }
}

/// Query parameters for
/// [`EventBrokerApi::list_event_types`](crate::api::EventBrokerApi::list_event_types).
/// Built fluently; `EventTypeQuery::default()` requests the first page with the
/// broker's default limit and no filter. The listing has one fixed order, by id.
///
///
/// ```ignore
/// let q = EventTypeQuery::new().limit(50).topic(topic_id);
/// ```
#[derive(Debug, Clone, Default)]
pub struct EventTypeQuery {
    /// Max items per page (broker default when unset).
    pub limit: Option<u32>,
    /// A cursor from a previous page's `next_cursor` or `prev_cursor`; valid only with the
    /// same `ids` and `topics`.
    pub cursor: Option<String>,
    /// Only these event types (any of them); empty means no id filter.
    pub ids: Vec<GtsTypeId>,
    /// Only the event types of these topics (any of them); empty means no topic filter.
    pub topics: Vec<GtsInstanceId>,
}

impl EventTypeQuery {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    #[must_use]
    pub fn limit(mut self, limit: u32) -> Self {
        self.limit = Some(limit);
        self
    }
    #[must_use]
    pub fn cursor(mut self, cursor: impl Into<String>) -> Self {
        self.cursor = Some(cursor.into());
        self
    }
    /// Adds `id` to the event types the listing keeps.
    #[must_use]
    pub fn id(mut self, id: GtsTypeId) -> Self {
        self.ids.push(id);
        self
    }
    /// Adds `topic` to the topics the listing keeps the event types of.
    #[must_use]
    pub fn topic(mut self, topic: GtsInstanceId) -> Self {
        self.topics.push(topic);
        self
    }
}

/// Scope of a producer chain reset
/// ([`EventBrokerApi::reset_producer_chain`](crate::api::EventBrokerApi::reset_producer_chain)).
/// A producer keeps one chain per topic (ADR-0004 "Chain Scope"), so a reset
/// clears every topic's chain or one topic's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetScope<'a> {
    /// Reset the producer's chain on every topic.
    AllTopics,
    /// Reset the producer's chain on one topic.
    Topic(&'a str),
}

/// The backend record of an event: what a storage backend appends (`backend::KeyedEvent`)
/// and reads back. A transport publishes an [`EventV1`](crate::gts::EventV1) instead.
/// Broker-stamped fields (`partition`, `sequence`, `sequence_time`) are `None` until the
/// backend assigns them. `sequence` is the only ordering key the wire carries - there is
/// no separate `offset` on an event; a consumer's offset is the `sequence` it has
/// processed.
///
/// This is a plain domain type with no serde derives - construct it via field init. Each
/// backend owns its own (de)serialization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub id: Uuid,
    pub event_type: GtsTypeId,
    pub subject_tenant: Uuid,
    pub source: String,
    pub subject: String,
    pub subject_type: GtsTypeId,
    /// The principal that owns the event; `None` for a tenant-wide event.
    pub subject_owner: Option<Uuid>,
    pub occurred_at: DateTime<Utc>,
    pub trace_parent: Option<String>,
    pub data: Option<serde_json::Value>,

    // Broker-stamped (readOnly on the wire; absent on publish)
    pub partition: Option<u32>,
    pub sequence: Option<Sequence>,
    pub sequence_time: Option<DateTime<Utc>>,

    // Chain metadata a backend record can carry; the broker's backend conversions leave it unset.
    pub meta: Option<ProducerMeta>,

    /// Who published the event, stamped by the broker at ingest; `None` for an anonymous
    /// publisher. A backend stores it, and the broker never delivers it.
    pub ingest: Option<IngestStamp>,
}

/// The publisher of an event as the broker saw it at ingest: the caller's tenant and
/// principal. Internal to the broker, for audit and limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IngestStamp {
    pub tenant: Uuid,
    pub actor: Uuid,
}

impl Event {
    /// Resolves an event type's partition-key JSON Pointer against this event,
    /// yielding the value to hash for partition selection.
    ///
    /// # Errors
    ///
    /// As [`resolve_partition_input`].
    pub fn partition_input(&self, pointer: &str) -> Result<String, EventBrokerError> {
        resolve_partition_input(&self.addressable(), pointer)
    }

    /// The event as its base schema declares it.
    ///
    /// [`Event`] carries no serde derives, and a pointer addresses schema member
    /// names rather than Rust field names, so the mapping lives here; a broker
    /// derives a partition from it at ingest. A producer resolves the same members on
    /// an [`EventV1`](crate::gts::EventV1). Only publish-time members appear: a pointer
    /// into a server-stamped one could never resolve on the way in.
    fn addressable(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "type": self.event_type,
            "subject_tenant": self.subject_tenant,
            "source": self.source,
            "subject": self.subject,
            "subject_type": self.subject_type,
            "subject_owner": self.subject_owner,
            "occurred_at": self.occurred_at,
            "trace_parent": self.trace_parent,
            "data": self.data,
        })
    }
}

/// Resolves a partition-key JSON Pointer against an event's addressable view (its
/// publish-time members by their schema names), yielding the value to hash for
/// partition selection.
///
/// A JSON string resolves to its contents; any other scalar to its JSON form,
/// so a numeric or boolean member is still hashable. The broker checks at
/// event-type registration that the pointer names a declared member, so a
/// pointer resolving to nothing here means the event omitted an optional one.
///
/// # Errors
///
/// [`EventBrokerError::Internal`] when the pointer resolves to nothing, to
/// null, or to a container rather than a scalar.
pub(crate) fn resolve_partition_input(
    addressable: &serde_json::Value,
    pointer: &str,
) -> Result<String, EventBrokerError> {
    let unusable = |detail: &str| {
        EventBrokerError::Internal(format!("partition-key pointer `{pointer}` {detail}"))
    };
    match addressable
        .pointer(pointer)
        .ok_or_else(|| unusable("resolves to no member of the event"))?
    {
        serde_json::Value::String(text) => Ok(text.clone()),
        serde_json::Value::Null => Err(unusable("resolves to null")),
        value @ (serde_json::Value::Number(_) | serde_json::Value::Bool(_)) => {
            Ok(value.to_string())
        }
        _ => Err(unusable(
            "resolves to an object or array, which has no stable hash input",
        )),
    }
}

/// Chain metadata a backend record can carry. The broker's backend conversions never set it
/// and the plugins do not store it; a publish carries [`EventMeta`](crate::gts::EventMeta)
/// instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProducerMeta {
    pub version: u8,
    pub producer: Option<uuid::Uuid>,
    pub previous: Option<i64>,
    pub sequence: Option<i64>,
}
