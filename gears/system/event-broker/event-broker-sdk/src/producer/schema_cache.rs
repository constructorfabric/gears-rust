use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use gts::{GtsId, GtsIdPattern, GtsInstanceId, GtsTypeId};
use toolkit_security::SecurityContext;

use crate::api::EventBrokerApi;
use crate::error::EventBrokerError;
use crate::models::{EventType, EventTypeQuery, TopicQuery};

#[derive(Clone)]
pub(crate) struct PreparedEventType {
    pub(crate) type_id: String,
    pub(crate) topic: String,
    /// JSON Pointer the type declares as its partition key.
    pub(crate) partition_key: String,
    /// Subject-type selectors a publish of this type is checked against.
    pub(crate) allowed_subject_types: Vec<GtsIdPattern>,
    validator: Arc<jsonschema::Validator>,
}

impl PreparedEventType {
    fn new(event_type: &EventType) -> Result<Self, EventBrokerError> {
        let type_id = event_type.id.as_ref().to_owned();
        let topic = event_type.topic.as_ref().to_owned();
        let partition_key = event_type.partition_key.clone();
        // `data_schema` is the payload contract the broker composed out of the
        // type's `data` narrowings - not the whole event schema, which marks the
        // server-stamped members required and so would reject every publish.
        let validator = jsonschema::validator_for(&event_type.data_schema).map_err(|err| {
            EventBrokerError::Internal(format!("compile schema for {type_id}: {err}"))
        })?;
        Ok(Self {
            type_id,
            topic,
            partition_key,
            allowed_subject_types: event_type.allowed_subject_types.clone(),
            validator: Arc::new(validator),
        })
    }

    pub(crate) fn validate(&self, data: &serde_json::Value) -> Result<(), EventBrokerError> {
        let errors = self
            .validator
            .iter_errors(data)
            // `to_string()` and `masked()` can both quote instance values or keys.
            .map(|err| format!("{} at {}", err.kind().keyword(), err.schema_path()))
            .collect::<Vec<_>>();
        if errors.is_empty() {
            Ok(())
        } else {
            Err(EventBrokerError::EventDataInvalid {
                event_type: self.type_id.clone(),
                errors,
                detail: "event payload failed schema validation".to_owned(),
            })
        }
    }
}

/// Maximum ids per `list_topics` call: the broker rejects a `$filter` over
/// 8 KiB with `400 FILTER_TOO_LONG` (`MAX_FILTER_LEN` in
/// `libs/toolkit/src/api/odata.rs`), and the filter is `id in ('a','b',...)`:
/// 8 bytes for the wrapper, and per id the two quotes plus one separator comma
/// over the id's encoded length. A validated GTS instance id is at most
/// `GTS_ID_MAX_LENGTH` = 1024 bytes, so `(8192 - 8) / (1024 + 3) = 7` ids fit
/// one filter.
pub(crate) const IDS_PER_FILTER_CHUNK: usize = 7;

pub(crate) struct ProducerSchemaCache {
    /// Topics confirmed to exist at the broker.
    topics: tokio::sync::RwLock<HashSet<String>>,
    event_types: tokio::sync::RwLock<HashMap<String, PreparedEventType>>,
    resolved_type_ids: tokio::sync::RwLock<HashSet<String>>,
}

impl Default for ProducerSchemaCache {
    fn default() -> Self {
        Self::new()
    }
}

impl ProducerSchemaCache {
    pub(crate) fn new() -> Self {
        Self {
            topics: tokio::sync::RwLock::new(HashSet::new()),
            event_types: tokio::sync::RwLock::new(HashMap::new()),
            resolved_type_ids: tokio::sync::RwLock::new(HashSet::new()),
        }
    }

    pub(crate) async fn prepare_all(
        &self,
        broker: &Arc<dyn EventBrokerApi>,
        ctx: &SecurityContext,
        topics: &[String],
        patterns: &[String],
    ) -> Result<(), EventBrokerError> {
        self.prepare_topics(broker, ctx, topics).await?;

        let event_types = list_all_event_types(broker, ctx).await?;
        let selected = event_types
            .into_iter()
            .filter(|event_type| {
                patterns
                    .iter()
                    .any(|pattern| gts_pattern_matches(pattern, event_type.id.as_ref()))
            })
            .collect::<Vec<_>>();

        if selected.is_empty() {
            return Err(EventBrokerError::EventTypeUnknown {
                event_type: patterns.join(","),
                detail: "declared producer event type patterns matched zero event types".to_owned(),
            });
        }

        let declared_topics = topics.iter().cloned().collect::<HashSet<_>>();
        let mut cached = self.event_types.write().await;
        let mut resolved = self.resolved_type_ids.write().await;
        for event_type in &selected {
            let prepared = PreparedEventType::new(event_type)?;
            if !declared_topics.contains(&prepared.topic) {
                return Err(EventBrokerError::TypeNotInDeclaredTopic {
                    event_type: prepared.type_id,
                    expected_topic: topics.join(","),
                    detail: "resolved event type belongs to a topic not declared on producer"
                        .to_owned(),
                });
            }
            resolved.insert(prepared.type_id.clone());
            cached.insert(prepared.type_id.clone(), prepared);
        }
        Ok(())
    }

    pub(crate) async fn prepare_one(
        &self,
        broker: &Arc<dyn EventBrokerApi>,
        ctx: &SecurityContext,
        topics: &[String],
        patterns: &[String],
        type_id: &str,
    ) -> Result<(), EventBrokerError> {
        self.ensure_declared(patterns, type_id).await?;
        self.prepare_topics(broker, ctx, topics).await?;

        let id = GtsTypeId::try_new(type_id)
            .map_err(|_| EventBrokerError::unknown_event_type(type_id))?;
        let page = broker
            .list_event_types(ctx, EventTypeQuery::new().id(id))
            .await?;
        let event_type = page
            .items
            .into_iter()
            .next()
            .ok_or_else(|| EventBrokerError::unknown_event_type(type_id))?;
        let prepared = PreparedEventType::new(&event_type)?;
        if !topics.iter().any(|topic| topic == &prepared.topic) {
            return Err(EventBrokerError::TypeNotInDeclaredTopic {
                event_type: type_id.to_owned(),
                expected_topic: topics.join(","),
                detail: "event type belongs to a topic not declared on producer".to_owned(),
            });
        }
        self.resolved_type_ids
            .write()
            .await
            .insert(type_id.to_owned());
        self.event_types
            .write()
            .await
            .insert(type_id.to_owned(), prepared);
        Ok(())
    }

    pub(crate) async fn ensure_declared(
        &self,
        patterns: &[String],
        type_id: &str,
    ) -> Result<(), EventBrokerError> {
        if self.resolved_type_ids.read().await.contains(type_id) {
            return Ok(());
        }
        if patterns
            .iter()
            .any(|pattern| gts_pattern_matches(pattern, type_id))
        {
            Ok(())
        } else {
            Err(EventBrokerError::EventTypeNotDeclared {
                event_type: type_id.to_owned(),
                detail: "this event type does not match any declared event_type_patterns"
                    .to_owned(),
            })
        }
    }

    pub(crate) async fn is_prepared(&self, type_id: &str) -> bool {
        self.event_types.read().await.contains_key(type_id)
    }

    pub(crate) async fn validate_prepared(
        &self,
        type_id: &str,
        data: &serde_json::Value,
    ) -> Result<(), EventBrokerError> {
        self.prepared(type_id).await?.validate(data)
    }

    /// The topic the prepared event type publishes to, taken from its `topic`
    /// trait. A typed event declares no topic - this is the only source.
    pub(crate) async fn prepared_topic(&self, type_id: &str) -> Result<String, EventBrokerError> {
        Ok(self.prepared(type_id).await?.topic)
    }

    /// The `allowed_subject_types` patterns of the prepared event type: the
    /// subject-type selectors a publish of this type is checked against.
    pub(crate) async fn prepared_allowed_subject_types(
        &self,
        type_id: &str,
    ) -> Result<Vec<GtsIdPattern>, EventBrokerError> {
        Ok(self.prepared(type_id).await?.allowed_subject_types)
    }

    pub(crate) async fn prepared_partition_key(
        &self,
        type_id: &str,
    ) -> Result<String, EventBrokerError> {
        Ok(self.prepared(type_id).await?.partition_key)
    }

    async fn prepared(&self, type_id: &str) -> Result<PreparedEventType, EventBrokerError> {
        self.event_types
            .read()
            .await
            .get(type_id)
            .cloned()
            .ok_or_else(|| EventBrokerError::SchemaNotPrepared {
                event_type: type_id.to_owned(),
                detail: "schema must be prepared before validating this event".to_owned(),
            })
    }

    pub(crate) async fn ensure_topic(&self, topic: &str) -> Result<(), EventBrokerError> {
        self.topics
            .read()
            .await
            .contains(topic)
            .then_some(())
            .ok_or_else(|| EventBrokerError::TopicNotFound {
                topic: topic.to_owned(),
                detail: "topic was not prepared for this producer".to_owned(),
            })
    }

    async fn prepare_topics(
        &self,
        broker: &Arc<dyn EventBrokerApi>,
        ctx: &SecurityContext,
        topics: &[String],
    ) -> Result<(), EventBrokerError> {
        let cached_topics = self.topics.read().await;
        let missing = topics
            .iter()
            .filter(|topic| !cached_topics.contains(*topic))
            .count();
        drop(cached_topics);
        if missing == 0 {
            return Ok(());
        }

        let declared = topics.iter().cloned().collect::<HashSet<_>>();
        // A declared topic that is not a valid GTS instance id cannot be named
        // in the broker's `id` filter; it stays uncached and fails the
        // `TopicNotFound` check below.
        let valid_ids: Vec<GtsInstanceId> = topics
            .iter()
            .filter_map(|topic| GtsInstanceId::try_new(topic).ok())
            .collect();
        let mut remote = Vec::new();
        // One `list_topics` call per chunk of ids: a filter over every
        // declared id can pass the broker's 8 KiB `$filter` budget only while
        // the id count stays within `IDS_PER_FILTER_CHUNK`. Each chunk pages
        // like the single query did, and the pages merge into one list.
        for chunk in valid_ids.chunks(IDS_PER_FILTER_CHUNK) {
            let mut query = TopicQuery::new();
            for id in chunk {
                query = query.id(id.clone());
            }
            loop {
                let page = broker.list_topics(ctx, query.clone()).await?;
                remote.extend(page.items);
                let Some(next) = page.next_cursor else {
                    break;
                };
                query = query.cursor(next);
            }
        }
        let mut cached = self.topics.write().await;
        for topic in remote {
            let id = topic.id.into_string();
            if declared.contains(&id) {
                cached.insert(id);
            }
        }
        for topic in topics {
            if !cached.contains(topic) {
                return Err(EventBrokerError::TopicNotFound {
                    topic: topic.clone(),
                    detail: "declared producer topic was not returned by Event Broker".to_owned(),
                });
            }
        }
        Ok(())
    }
}

/// Lists every event type the broker serves, one page at a time: the pattern
/// match over them is client-side, so no filter can narrow the listing.
async fn list_all_event_types(
    broker: &Arc<dyn EventBrokerApi>,
    ctx: &SecurityContext,
) -> Result<Vec<EventType>, EventBrokerError> {
    let mut event_types = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut query = EventTypeQuery::new();
        if let Some(next) = cursor.clone() {
            query = query.cursor(next);
        }
        let page = broker.list_event_types(ctx, query).await?;
        cursor = page.next_cursor.clone();
        event_types.extend(page.items);
        if cursor.is_none() {
            break;
        }
    }
    Ok(event_types)
}

/// Matches by the GTS library rule (derived-type coverage, trailing `*`), as
/// the consumer does; an unparsable pattern matches nothing.
pub(crate) fn gts_pattern_matches(pattern: &str, type_id: &str) -> bool {
    let (Ok(pattern), Ok(id)) = (GtsIdPattern::try_new(pattern), GtsId::try_new(type_id)) else {
        return false;
    };
    id.matches_pattern(&pattern)
}

#[cfg(test)]
#[path = "schema_cache_tests.rs"]
mod tests;
