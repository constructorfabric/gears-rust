//! Tests for [`ConsumerTypeCache`], the consumer's map from an event type to the
//! topic it publishes to.
//!
//! `ConsumerTypeCache` is `pub(crate)`, so these are in-crate unit tests; the
//! real broker lives in the gear crate and cannot be reached here (that would be
//! a dependency cycle). The cache only ever lists event types (the prime walk
//! filtered by the declared topics, and one id-filtered listing per unresolved
//! type), so a `CannedBroker` that answers just `list_event_types` - every
//! other `EventBrokerApi` method is `unimplemented!()` - is enough to drive it.
//! A second lookup is proved to make no broker call by passing a *different*
//! `CannedBroker` that does not know the type: if the lookup still succeeds, it
//! was served from what the cache already held.

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use serde_json::json;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use ::gts::{GtsInstanceId, GtsTypeId};

use super::type_cache::ConsumerTypeCache;
use crate::api::EventBrokerApi;
use crate::broker_stub::BrokerStub;
use crate::error::EventBrokerError;
use crate::models::{EventType, EventTypeQuery, Page};
use toolkit_gts::gts_id;

const TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~example.cache.broker.orders.v1");
const OTHER_TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~example.cache.broker.audit.v1");
const EVENT_TYPE: &str = gts_id!("gts.cf.core.events.event.v1~example.cache.orders.created.v1~");
const SECOND_TYPE: &str = gts_id!("gts.cf.core.events.event.v1~example.cache.orders.shipped.v1~");
const OTHER_TYPE: &str = gts_id!("gts.cf.core.events.event.v1~example.cache.audit.logged.v1~");

fn ctx() -> SecurityContext {
    SecurityContext::builder()
        .subject_tenant_id(Uuid::from_u128(1))
        .subject_id(Uuid::from_u128(1))
        .build()
        .expect("test security context")
}

fn event_type_on(topic: &str, type_id: &str) -> EventType {
    EventType {
        id: GtsTypeId::try_new(type_id).expect("a valid event type id"),
        topic: GtsInstanceId::try_new(topic).expect("a valid topic instance id"),
        description: None,
        allowed_subject_types: Vec::new(),
        partition_key: "/subject_tenant".to_owned(),
        data_schema: json!({ "type": "object" }),
    }
}

/// A broker that answers only event-type listings from fixed pages - the sole
/// surface `ConsumerTypeCache` touches. Each listing is served the next page in
/// order (the last one repeats once the pages run out), filtered by the ids and
/// topics the query names, and the query itself is recorded. Not a broker:
/// every other operation panics, so a test that leans on one fails loudly
/// rather than passing against a fake.
struct CannedBroker {
    pages: Vec<Vec<EventType>>,
    served: AtomicUsize,
    queries: Mutex<Vec<EventTypeQuery>>,
}

impl CannedBroker {
    /// One page holding one type per `(topic, type id)` binding.
    fn new(bindings: &[(&str, &str)]) -> Self {
        Self::with_pages(vec![
            bindings
                .iter()
                .map(|(topic, event_type)| event_type_on(topic, event_type))
                .collect(),
        ])
    }

    /// The pages served in listing order; a page after the first is announced
    /// by the previous page's `next_cursor`.
    fn with_pages(pages: Vec<Vec<EventType>>) -> Self {
        Self {
            pages,
            served: AtomicUsize::new(0),
            queries: Mutex::new(Vec::new()),
        }
    }

    /// Every `EventTypeQuery` a listing received, in order.
    fn queries(&self) -> Vec<EventTypeQuery> {
        self.queries.lock().expect("the query record lock").clone()
    }
}

fn broker_with(bindings: &[(&str, &str)]) -> Arc<dyn EventBrokerApi> {
    Arc::new(CannedBroker::new(bindings))
}

#[async_trait]
impl BrokerStub for CannedBroker {
    async fn list_event_types(
        &self,
        _ctx: &SecurityContext,
        query: EventTypeQuery,
    ) -> Result<Page<EventType>, EventBrokerError> {
        self.queries
            .lock()
            .expect("the query record lock")
            .push(query.clone());
        let index = self.served.fetch_add(1, Ordering::SeqCst);
        let items = self.pages[index.min(self.pages.len() - 1)]
            .iter()
            .filter(|event_type| {
                query.ids.is_empty() || query.ids.iter().any(|id| id == &event_type.id)
            })
            .filter(|event_type| {
                query.topics.is_empty()
                    || query.topics.iter().any(|topic| topic == &event_type.topic)
            })
            .cloned()
            .collect();
        Ok(Page {
            items,
            next_cursor: (index + 1 < self.pages.len()).then(|| format!("page-{}", index + 1)),
            prev_cursor: None,
            limit: 25,
        })
    }
}

#[tokio::test]
async fn priming_resolves_the_types_of_declared_topics() {
    let broker = broker_with(&[(TOPIC, EVENT_TYPE), (OTHER_TOPIC, OTHER_TYPE)]);
    let cache = ConsumerTypeCache::default();

    cache
        .prime(
            &broker,
            &ctx(),
            &[GtsInstanceId::try_new(TOPIC).expect("a valid topic instance id")],
        )
        .await
        .expect("priming succeeds");

    // Served from what priming held: a broker that knows nothing would fail.
    let empty = broker_with(&[]);
    assert_eq!(
        cache
            .topic_of(&empty, &ctx(), EVENT_TYPE)
            .await
            .expect("the declared topic's type was primed")
            .as_ref(),
        TOPIC
    );
}

#[tokio::test]
async fn priming_ignores_types_of_topics_the_consumer_did_not_declare() {
    let broker = broker_with(&[(TOPIC, EVENT_TYPE), (OTHER_TOPIC, OTHER_TYPE)]);
    let cache = ConsumerTypeCache::default();

    cache
        .prime(
            &broker,
            &ctx(),
            &[GtsInstanceId::try_new(TOPIC).expect("a valid topic instance id")],
        )
        .await
        .expect("priming succeeds");

    let empty = broker_with(&[]);
    assert!(
        cache.topic_of(&empty, &ctx(), OTHER_TYPE).await.is_err(),
        "a type on an undeclared topic is not primed, so it needs the broker"
    );
}

#[tokio::test]
async fn a_consumer_declaring_a_topic_with_no_types_still_primes() {
    let broker = broker_with(&[]);

    ConsumerTypeCache::default()
        .prime(
            &broker,
            &ctx(),
            &[GtsInstanceId::try_new(TOPIC).expect("a valid topic instance id")],
        )
        .await
        .expect("a topic with no registered event types is a legitimate state");
}

#[tokio::test]
async fn a_type_absent_at_priming_is_resolved_on_first_sight() {
    let broker = broker_with(&[]);
    let cache = ConsumerTypeCache::default();
    cache
        .prime(
            &broker,
            &ctx(),
            &[GtsInstanceId::try_new(TOPIC).expect("a valid topic instance id")],
        )
        .await
        .expect("priming an empty broker succeeds");

    // Registered after the consumer would have started.
    let later = broker_with(&[(TOPIC, EVENT_TYPE)]);
    assert_eq!(
        cache
            .topic_of(&later, &ctx(), EVENT_TYPE)
            .await
            .expect("a type registered later resolves on first sight")
            .as_ref(),
        TOPIC
    );
}

#[tokio::test]
async fn a_resolved_type_is_not_resolved_twice() {
    let broker = broker_with(&[(TOPIC, EVENT_TYPE)]);
    let cache = ConsumerTypeCache::default();

    cache
        .topic_of(&broker, &ctx(), EVENT_TYPE)
        .await
        .expect("first lookup resolves through the broker");

    let empty = broker_with(&[]);
    assert_eq!(
        cache
            .topic_of(&empty, &ctx(), EVENT_TYPE)
            .await
            .expect("the second lookup is served locally")
            .as_ref(),
        TOPIC
    );
}

#[tokio::test]
async fn an_unresolvable_type_is_reported_with_its_identifier() {
    let broker = broker_with(&[]);

    let err = ConsumerTypeCache::default()
        .topic_of(&broker, &ctx(), EVENT_TYPE)
        .await
        .expect_err("a type no broker knows cannot resolve to a topic");

    assert!(
        matches!(err, EventBrokerError::EventTypeUnknown { ref event_type, .. } if event_type == EVENT_TYPE),
        "the failure must name the type it could not resolve: {err:?}"
    );
}

/// Priming names only the declared topics in its listing, and sends nothing
/// else: the broker filters, so an undeclared topic's types never arrive.
#[tokio::test]
async fn prime_lists_only_the_declared_topics() {
    let broker = Arc::new(CannedBroker::new(&[
        (TOPIC, EVENT_TYPE),
        (OTHER_TOPIC, OTHER_TYPE),
    ]));
    let cache = ConsumerTypeCache::default();

    cache
        .prime(
            &(Arc::clone(&broker) as Arc<dyn EventBrokerApi>),
            &ctx(),
            &[GtsInstanceId::try_new(TOPIC).expect("a valid topic instance id")],
        )
        .await
        .expect("priming succeeds");

    let queries = broker.queries();
    assert_eq!(queries.len(), 1, "priming sends one listing");
    assert_eq!(
        queries[0].topics,
        vec![GtsInstanceId::try_new(TOPIC).expect("a valid topic instance id")]
    );
}

/// Priming follows `next_cursor` to every page of the declared topics'
/// listings, so a type the broker paginates onto a later page still resolves
/// locally afterwards.
#[tokio::test]
async fn prime_reads_every_page_of_the_declared_topics() {
    let broker = Arc::new(CannedBroker::with_pages(vec![
        vec![event_type_on(TOPIC, EVENT_TYPE)],
        vec![event_type_on(TOPIC, SECOND_TYPE)],
    ]));
    let cache = ConsumerTypeCache::default();

    cache
        .prime(
            &(Arc::clone(&broker) as Arc<dyn EventBrokerApi>),
            &ctx(),
            &[GtsInstanceId::try_new(TOPIC).expect("a valid topic instance id")],
        )
        .await
        .expect("priming succeeds");

    let queries = broker.queries();
    assert_eq!(queries.len(), 2, "priming walks both pages");
    assert_eq!(queries[1].cursor.as_deref(), Some("page-1"));

    // Both pages' types resolve locally: a broker that knows nothing would
    // fail either lookup if its page had been skipped.
    let empty = broker_with(&[]);
    for type_id in [EVENT_TYPE, SECOND_TYPE] {
        assert_eq!(
            cache
                .topic_of(&empty, &ctx(), type_id)
                .await
                .expect("the type was primed from its page")
                .as_ref(),
            TOPIC
        );
    }
}
