//! `TypeDirectory`: one filtered read per distinct type, and its answers.
//! The `AnsweringBroker` double here is shared with the pipe loop's tests in
//! `run_tests.rs`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::sync::oneshot;

use async_trait::async_trait;
use event_broker_sdk::api::{
    Ack, EventBrokerApi, FrameStream, IngestOutcome, JoinRequest, ProducerCursors, ProducerMode,
    SeekPosition, SeekResult, SubscriptionAssignment,
};
use event_broker_sdk::ids::{ConsumerGroupId, ProducerId, SubscriptionId};
use event_broker_sdk::models::{
    ConsumerGroup, ConsumerGroupQuery, CreateConsumerGroupRequest, EventType, EventTypeQuery, Page,
    PartitionRange, ResetScope, Subscription, Topic, TopicQuery, TopicSegment,
};
use event_broker_sdk::{EventBrokerError, EventV1, GtsInstanceId, GtsTypeId};
use toolkit_gts::gts_id;
use toolkit_security::SecurityContext;

use crate::produce::type_directory::{BatchKey, TypeDirectory};

/// The event type id these tests resolve.
const TYPE: &str = gts_id!("gts.cf.core.events.event.v1~example.reports.report.requested.v1~");
/// The topic the registered type's `topic` trait names.
const TOPIC: &str = gts_id!("gts.cf.core.events.topic.v1~example.finance.reports.topic.v1");

/// Locks a test mutex; a poisoned one is a test bug.
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    let Ok(guard) = mutex.lock() else {
        panic!("a test mutex was poisoned");
    };
    guard
}

/// The event type the double answers: its id and topic are the fixed ones.
fn registered_type() -> EventType {
    EventType {
        id: GtsTypeId::try_new(TYPE).unwrap_or_else(|_| panic!("{TYPE} is not a GTS type id")),
        topic: GtsInstanceId::try_new(TOPIC)
            .unwrap_or_else(|_| panic!("{TOPIC} is not a GTS instance id")),
        description: None,
        allowed_subject_types: Vec::new(),
        partition_key: "/id".to_owned(),
        data_schema: serde_json::json!({}),
    }
}

/// The page the double answers a type read with: the registered type, one
/// page, no cursor.
pub fn registered_page() -> Page<EventType> {
    Page {
        items: vec![registered_type()],
        next_cursor: None,
        prev_cursor: None,
        limit: 50,
    }
}

/// An empty page: the broker has no such event type.
pub fn empty_page() -> Page<EventType> {
    Page {
        items: Vec::new(),
        next_cursor: None,
        prev_cursor: None,
        limit: 50,
    }
}

/// What a configured `publish_batch` answers with, for every batch.
pub(in crate::produce) enum BatchAnswer {
    /// The outcome.
    Outcome(IngestOutcome),
    /// The request never answers: the caller's signal handling must end the
    /// run, not the answer.
    Pending,
    /// No answer was configured; calling it is a test bug.
    Unstubbed,
    /// The broker refuses the batch whole; nothing of it is stored.
    Refused,
}

/// What a configured `list_event_types` answers with.
enum TypesAnswer {
    /// The configured page or error.
    Configured(Result<Page<EventType>, EventBrokerError>),
    /// The page of the queried type id; an id the map lacks is an empty page.
    ById(std::collections::HashMap<GtsTypeId, Page<EventType>>),
    /// The read never answers.
    Pending,
}

/// The `EventBrokerApi` double these tests run against: only
/// `list_event_types` is stubbed, with the answer the test configures, and
/// every call is counted with its query. Any other call fails loudly instead
/// of answering a fake.
pub struct AnsweringBroker {
    calls: AtomicUsize,
    queries: Mutex<Vec<EventTypeQuery>>,
    types: Mutex<TypesAnswer>,
    batch_answer: Mutex<BatchAnswer>,
    /// The event counts of the `publish_batch` calls, in call order.
    batches: Mutex<Vec<usize>>,
    /// When set, the first `publish_batch` call waits for it before
    /// answering, so a signal can land while the request is in flight.
    batch_release: Mutex<Option<oneshot::Receiver<()>>>,
}

impl AnsweringBroker {
    /// A double whose `list_event_types` answers `page` on every call.
    pub(crate) fn answering(page: Page<EventType>) -> Self {
        Self::configured(Ok(page))
    }

    /// A double whose `list_event_types` fails with `error` on every call.
    pub(crate) fn erroring(error: EventBrokerError) -> Self {
        Self::configured(Err(error))
    }

    /// A double whose `list_event_types` answers the page of the queried type
    /// id, the way the broker answers a filtered read; a type id the map
    /// lacks gets an empty page.
    pub(crate) fn answering_by_id(
        pages: impl IntoIterator<Item = (GtsTypeId, Page<EventType>)>,
    ) -> Self {
        Self {
            types: Mutex::new(TypesAnswer::ById(pages.into_iter().collect())),
            ..Self::configured(Ok(empty_page()))
        }
    }

    fn configured(answer: Result<Page<EventType>, EventBrokerError>) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            queries: Mutex::new(Vec::new()),
            types: Mutex::new(TypesAnswer::Configured(answer)),
            batch_answer: Mutex::new(BatchAnswer::Unstubbed),
            batches: Mutex::new(Vec::new()),
            batch_release: Mutex::new(None),
        }
    }

    /// A double for the pipe loop's tests: the type read answers `page`, and
    /// `publish_batch` answers `batch` for every batch.
    pub(in crate::produce) fn for_pipe(page: Page<EventType>, batch: BatchAnswer) -> Self {
        Self::configured(Ok(page)).with_batch(batch)
    }

    /// The type read never answers: the caller must end the run by its own
    /// signal handling, not by waiting the read out.
    pub(in crate::produce) fn with_pending_types(self) -> Self {
        *locked(&self.types) = TypesAnswer::Pending;
        self
    }

    /// `publish_batch` answers `batch` for every batch.
    pub(in crate::produce) fn with_batch(self, batch: BatchAnswer) -> Self {
        *locked(&self.batch_answer) = batch;
        self
    }

    /// The first `publish_batch` call is held until the test answers
    /// `release`; a dropped sender (the test ended without answering) reads
    /// as an error and is ignored.
    pub(in crate::produce) fn with_held_first_batch(self, release: oneshot::Receiver<()>) -> Self {
        *locked(&self.batch_release) = Some(release);
        self
    }

    /// The `list_event_types` calls the double saw.
    pub(crate) fn type_calls(&self) -> usize {
        self.calls()
    }

    /// The `list_event_types` calls the double saw.
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// The event counts of the `publish_batch` calls, in call order.
    pub(in crate::produce) fn batch_events(&self) -> Vec<usize> {
        locked(&self.batches).clone()
    }

    /// The type ids the double was asked for, one per call.
    fn queried_ids(&self) -> Vec<GtsTypeId> {
        locked(&self.queries)
            .iter()
            .flat_map(|query| query.ids.clone())
            .collect()
    }
}

#[async_trait]
impl EventBrokerApi for AnsweringBroker {
    async fn register_producer(
        &self,
        _ctx: &SecurityContext,
        _mode: ProducerMode,
        _client_agent: &str,
    ) -> Result<ProducerId, EventBrokerError> {
        unimplemented!(
            "{} does not stub register_producer",
            std::any::type_name::<Self>()
        )
    }

    async fn publish(
        &self,
        _ctx: &SecurityContext,
        _event: &EventV1,
        _ack: Ack,
    ) -> Result<IngestOutcome, EventBrokerError> {
        unimplemented!("{} does not stub publish", std::any::type_name::<Self>())
    }

    async fn publish_batch(
        &self,
        _ctx: &SecurityContext,
        events: &[EventV1],
        _ack: Ack,
    ) -> Result<IngestOutcome, EventBrokerError> {
        locked(&self.batches).push(events.len());
        // The hold is taken before any await: no lock is held across it.
        let release = locked(&self.batch_release).take();
        if let Some(release) = release {
            // A dropped sender (the test ended without answering) reads as an
            // error and is ignored.
            let _released = release.await;
        }
        // The answer is read out before any await: no lock is held across it.
        let held = matches!(&*locked(&self.batch_answer), BatchAnswer::Pending);
        if held {
            let _never = std::future::pending::<Result<IngestOutcome, EventBrokerError>>().await;
        }
        match &*locked(&self.batch_answer) {
            BatchAnswer::Outcome(outcome) => Ok(*outcome),
            BatchAnswer::Refused => Err(EventBrokerError::Unauthorized {
                detail: "not allowed to produce this event type".to_owned(),
            }),
            BatchAnswer::Pending | BatchAnswer::Unstubbed => panic!(
                "{} was not configured with a publish_batch answer",
                std::any::type_name::<Self>()
            ),
        }
    }

    async fn get_producer_cursors(
        &self,
        _ctx: &SecurityContext,
        _producer_id: ProducerId,
    ) -> Result<ProducerCursors, EventBrokerError> {
        unimplemented!(
            "{} does not stub get_producer_cursors",
            std::any::type_name::<Self>()
        )
    }

    async fn reset_producer_chain(
        &self,
        _ctx: &SecurityContext,
        _producer_id: ProducerId,
        _scope: ResetScope<'_>,
    ) -> Result<(), EventBrokerError> {
        unimplemented!(
            "{} does not stub reset_producer_chain",
            std::any::type_name::<Self>()
        )
    }

    async fn create_consumer_group(
        &self,
        _ctx: &SecurityContext,
        _req: CreateConsumerGroupRequest,
    ) -> Result<ConsumerGroup, EventBrokerError> {
        unimplemented!(
            "{} does not stub create_consumer_group",
            std::any::type_name::<Self>()
        )
    }

    async fn get_consumer_group(
        &self,
        _ctx: &SecurityContext,
        _id: &ConsumerGroupId,
    ) -> Result<ConsumerGroup, EventBrokerError> {
        unimplemented!(
            "{} does not stub get_consumer_group",
            std::any::type_name::<Self>()
        )
    }

    async fn list_consumer_groups(
        &self,
        _ctx: &SecurityContext,
        _query: ConsumerGroupQuery,
    ) -> Result<Page<ConsumerGroup>, EventBrokerError> {
        unimplemented!(
            "{} does not stub list_consumer_groups",
            std::any::type_name::<Self>()
        )
    }

    async fn delete_consumer_group(
        &self,
        _ctx: &SecurityContext,
        _id: &ConsumerGroupId,
    ) -> Result<(), EventBrokerError> {
        unimplemented!(
            "{} does not stub delete_consumer_group",
            std::any::type_name::<Self>()
        )
    }

    async fn join(
        &self,
        _ctx: &SecurityContext,
        _req: JoinRequest,
    ) -> Result<SubscriptionAssignment, EventBrokerError> {
        unimplemented!("{} does not stub join", std::any::type_name::<Self>())
    }

    async fn get_subscription(
        &self,
        _ctx: &SecurityContext,
        _id: SubscriptionId,
    ) -> Result<Subscription, EventBrokerError> {
        unimplemented!(
            "{} does not stub get_subscription",
            std::any::type_name::<Self>()
        )
    }

    async fn list_subscriptions(
        &self,
        _ctx: &SecurityContext,
    ) -> Result<Vec<Subscription>, EventBrokerError> {
        unimplemented!(
            "{} does not stub list_subscriptions",
            std::any::type_name::<Self>()
        )
    }

    async fn leave(
        &self,
        _ctx: &SecurityContext,
        _id: SubscriptionId,
    ) -> Result<(), EventBrokerError> {
        unimplemented!("{} does not stub leave", std::any::type_name::<Self>())
    }

    async fn stream(
        &self,
        _ctx: &SecurityContext,
        _id: SubscriptionId,
    ) -> Result<FrameStream, EventBrokerError> {
        unimplemented!("{} does not stub stream", std::any::type_name::<Self>())
    }

    async fn seek(
        &self,
        _ctx: &SecurityContext,
        _id: SubscriptionId,
        _topology_version: i64,
        _positions: &[SeekPosition],
    ) -> Result<Vec<SeekResult>, EventBrokerError> {
        unimplemented!("{} does not stub seek", std::any::type_name::<Self>())
    }

    async fn list_topics(
        &self,
        _ctx: &SecurityContext,
        _query: TopicQuery,
    ) -> Result<Page<Topic>, EventBrokerError> {
        unimplemented!(
            "{} does not stub list_topics",
            std::any::type_name::<Self>()
        )
    }

    async fn list_topic_segments(
        &self,
        _ctx: &SecurityContext,
        _topic: &str,
        _partition: u32,
        _range: PartitionRange,
    ) -> Result<TopicSegment, EventBrokerError> {
        unimplemented!(
            "{} does not stub list_topic_segments",
            std::any::type_name::<Self>()
        )
    }

    async fn list_event_types(
        &self,
        _ctx: &SecurityContext,
        query: EventTypeQuery,
    ) -> Result<Page<EventType>, EventBrokerError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let asked = query.ids.first().cloned();
        locked(&self.queries).push(query);
        // The answer is read out before any await: no lock is held across it.
        let held = matches!(&*locked(&self.types), TypesAnswer::Pending);
        if held {
            let _never = std::future::pending::<Result<Page<EventType>, EventBrokerError>>().await;
        }
        match &*locked(&self.types) {
            TypesAnswer::Configured(answer) => answer.clone(),
            TypesAnswer::ById(pages) => Ok(pages
                .get(
                    asked
                        .as_ref()
                        .unwrap_or_else(|| panic!("a by-id double was asked without a type id")),
                )
                .cloned()
                .unwrap_or_else(empty_page)),
            // The pending answer held the read above and never resolves.
            TypesAnswer::Pending => unreachable!("the pending answer never resolves"),
        }
    }
}

#[tokio::test]
async fn a_registered_type_resolves_to_its_topic_once() {
    let broker = Arc::new(AnsweringBroker::answering(Page {
        items: vec![registered_type()],
        next_cursor: None,
        prev_cursor: None,
        limit: 50,
    }));
    let mut directory = TypeDirectory::new(broker.clone());
    let ctx = SecurityContext::anonymous();

    match directory
        .batch_key(
            &ctx,
            &GtsTypeId::try_new(TYPE).unwrap_or_else(|_| panic!("{TYPE} is not a GTS type id")),
        )
        .await
    {
        Ok(BatchKey::Topic(resolved)) => assert_eq!(
            resolved,
            GtsInstanceId::try_new(TOPIC)
                .unwrap_or_else(|_| panic!("{TOPIC} is not a GTS instance id"))
        ),
        other => panic!("a registered type did not resolve to its topic: {other:?}"),
    }
    // One filtered request, on the type id.
    assert_eq!(broker.calls(), 1);
    assert_eq!(
        broker.queried_ids(),
        vec![GtsTypeId::try_new(TYPE).unwrap_or_else(|_| panic!("{TYPE} is not a GTS type id"))]
    );

    // A second call for the same type is cached: no request goes out.
    match directory
        .batch_key(
            &ctx,
            &GtsTypeId::try_new(TYPE).unwrap_or_else(|_| panic!("{TYPE} is not a GTS type id")),
        )
        .await
    {
        Ok(BatchKey::Topic(resolved)) => assert_eq!(
            resolved,
            GtsInstanceId::try_new(TOPIC)
                .unwrap_or_else(|_| panic!("{TOPIC} is not a GTS instance id"))
        ),
        other => panic!("the cached answer changed: {other:?}"),
    }
    assert_eq!(broker.calls(), 1);
}

#[tokio::test]
async fn an_unregistered_type_resolves_to_unresolved() {
    let broker = Arc::new(AnsweringBroker::answering(empty_page()));
    let mut directory = TypeDirectory::new(broker.clone());
    let ctx = SecurityContext::anonymous();

    // No error: the broker's publish answer decides the outcome later.
    match directory
        .batch_key(
            &ctx,
            &GtsTypeId::try_new(TYPE).unwrap_or_else(|_| panic!("{TYPE} is not a GTS type id")),
        )
        .await
    {
        Ok(BatchKey::Unresolved(unresolved)) => assert_eq!(
            unresolved,
            GtsTypeId::try_new(TYPE).unwrap_or_else(|_| panic!("{TYPE} is not a GTS type id"))
        ),
        other => panic!("an unregistered type was not left unresolved: {other:?}"),
    }
    assert_eq!(broker.calls(), 1);
}

#[tokio::test]
async fn a_broker_error_ends_the_resolution() {
    let broker = Arc::new(AnsweringBroker::erroring(EventBrokerError::Transport(
        "the broker did not answer".to_owned(),
    )));
    let mut directory = TypeDirectory::new(broker.clone());
    let ctx = SecurityContext::anonymous();

    let Err(error) = directory
        .batch_key(
            &ctx,
            &GtsTypeId::try_new(TYPE).unwrap_or_else(|_| panic!("{TYPE} is not a GTS type id")),
        )
        .await
    else {
        panic!("a broker error was swallowed");
    };
    assert!(matches!(error, EventBrokerError::Transport(_)));
    assert_eq!(broker.calls(), 1);
}

/// `schema_of` answers the full type the broker reports, or `None` for a type
/// its page does not name, with one read per distinct type.
#[tokio::test]
async fn schema_of_returns_the_cached_type_or_unresolved() {
    let other = GtsTypeId::try_new("gts.cf.core.events.event.v1~example.reports.report.closed.v1~")
        .expect(
            "gts.cf.core.events.event.v1~example.reports.report.closed.v1~ is not a GTS type id",
        );
    let broker = Arc::new(AnsweringBroker::answering_by_id([(
        GtsTypeId::try_new(TYPE).unwrap_or_else(|_| panic!("{TYPE} is not a GTS type id")),
        registered_page(),
    )]));
    let mut directory = TypeDirectory::new(broker.clone());
    let ctx = SecurityContext::anonymous();

    let Some(found) = directory
        .schema_of(
            &ctx,
            &GtsTypeId::try_new(TYPE).unwrap_or_else(|_| panic!("{TYPE} is not a GTS type id")),
        )
        .await
        .expect("the read succeeded")
    else {
        panic!("the registered type did not resolve");
    };
    // The full type the broker reports, every field.
    assert_eq!(
        found.id,
        GtsTypeId::try_new(TYPE).unwrap_or_else(|_| panic!("{TYPE} is not a GTS type id"))
    );
    assert_eq!(
        found.topic,
        GtsInstanceId::try_new(TOPIC)
            .unwrap_or_else(|_| panic!("{TOPIC} is not a GTS instance id"))
    );
    assert_eq!(found.description, None);
    assert!(found.allowed_subject_types.is_empty());
    assert_eq!(found.partition_key, "/id");
    assert_eq!(found.data_schema, serde_json::json!({}));
    assert_eq!(broker.type_calls(), 1);

    // A second ask for the same type is cached: no request goes out, and the
    // answer is the same type, every field.
    let Some(cached) = directory
        .schema_of(
            &ctx,
            &GtsTypeId::try_new(TYPE).unwrap_or_else(|_| panic!("{TYPE} is not a GTS type id")),
        )
        .await
        .expect("the read succeeded")
    else {
        panic!("the cached type disappeared");
    };
    let registered = registered_type();
    assert_eq!(cached.id, registered.id);
    assert_eq!(cached.topic, registered.topic);
    assert_eq!(cached.description, registered.description);
    assert_eq!(
        cached.allowed_subject_types,
        registered.allowed_subject_types
    );
    assert_eq!(cached.partition_key, registered.partition_key);
    assert_eq!(cached.data_schema, registered.data_schema);
    assert_eq!(broker.type_calls(), 1);

    // A distinct type the double has no page for: unresolved, one more read.
    let unresolved = directory
        .schema_of(&ctx, &other)
        .await
        .expect("the read succeeded");
    assert!(unresolved.is_none());
    assert_eq!(broker.type_calls(), 2);
    let cached = directory
        .schema_of(&ctx, &other)
        .await
        .expect("the read succeeded");
    assert!(cached.is_none());
    assert_eq!(broker.type_calls(), 2);
}
