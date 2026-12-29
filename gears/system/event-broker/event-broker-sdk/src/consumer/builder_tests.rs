use crate::api::{JoinRequest, SubscriptionAssignment};
use crate::broker_stub::BrokerStub;
use crate::consumer::{
    BatchHandler, BatchHandlerOutcome, ConsumerBuffering, ConsumerBuilder, ConsumerGroupRef,
    ConsumerHandle, ConsumerListenerSettings, ConsumerProfile, ConsumerRecovery, Delivery,
    EventBatch, EventHandler, Fallback, HandlerOutcome, InMemoryOffsetManager,
};
use crate::error::{ConsumerError, EventBrokerError};
use crate::gts::EventV1;
use crate::ids::ConsumerGroupId;
use crate::models::{
    ConsumerGroup, ConsumerGroupKind, CreateConsumerGroupRequest, EventType, EventTypeQuery, Page,
};
use gts::{GtsIdPattern, GtsInstanceId};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use toolkit_gts::{GTS_ID_PREFIX, gts_id};
use toolkit_security::SecurityContext;
use uuid::Uuid;

fn ginst(id: impl AsRef<str>) -> GtsInstanceId {
    GtsInstanceId::try_new(id.as_ref()).expect("valid GTS instance id")
}

fn gpat(id: impl AsRef<str>) -> GtsIdPattern {
    GtsIdPattern::try_new(id.as_ref()).expect("valid GTS pattern")
}

struct NoopHandler;

#[async_trait::async_trait]
impl EventHandler<serde_json::Value> for NoopHandler {
    async fn handle(
        &self,
        _event: EventV1,
        _delivery: &Delivery,
    ) -> Result<HandlerOutcome, ConsumerError> {
        Ok(HandlerOutcome::Success)
    }
}

struct NoopBatchHandler;

#[async_trait::async_trait]
impl BatchHandler<serde_json::Value> for NoopBatchHandler {
    async fn handle_batch(
        &self,
        _batch: &EventBatch<'_, serde_json::Value>,
        _delivery: &Delivery,
    ) -> Result<BatchHandlerOutcome, ConsumerError> {
        Ok(BatchHandlerOutcome::Success)
    }
}

/// A broker every call of which panics, so a consumer that reaches it fails the test.
struct NoBroker;

impl BrokerStub for NoBroker {}

/// Bounds every await on a consumer start or stop, so a hang fails the test.
const BOUND: Duration = Duration::from_secs(5);

/// The group `RecordingBroker` creates for every create request.
const CREATED_GROUP: ConsumerGroupId = ConsumerGroupId(Uuid::from_u128(0x2301));

/// A broker call `RecordingBroker` received, in the order received.
#[derive(Debug, Clone, PartialEq)]
enum BrokerCall {
    ListEventTypes,
    CreateConsumerGroup {
        client_agent: String,
        description: Option<String>,
    },
    Join {
        group: ConsumerGroupId,
    },
}

/// A broker that records the calls a consumer start makes. It lists no event types,
/// or refuses the lookup as unauthorized, creates `CREATED_GROUP` for every create
/// request, and fails every JOIN in transport, so the slot that sent it waits to
/// try again.
struct RecordingBroker {
    refuses_type_lookup: bool,
    calls: Mutex<Vec<BrokerCall>>,
}

impl RecordingBroker {
    fn listing_no_event_types() -> Self {
        Self {
            refuses_type_lookup: false,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn refusing_the_event_type_lookup() -> Self {
        Self {
            refuses_type_lookup: true,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<BrokerCall> {
        self.calls.lock().expect("calls lock").clone()
    }

    fn record(&self, call: BrokerCall) {
        self.calls.lock().expect("calls lock").push(call);
    }
}

#[async_trait::async_trait]
impl BrokerStub for RecordingBroker {
    async fn list_event_types(
        &self,
        _ctx: &SecurityContext,
        _query: EventTypeQuery,
    ) -> Result<Page<EventType>, EventBrokerError> {
        self.record(BrokerCall::ListEventTypes);
        if self.refuses_type_lookup {
            return Err(EventBrokerError::Unauthorized {
                detail: "the caller may not read event types".to_owned(),
            });
        }
        Ok(Page {
            items: Vec::new(),
            next_cursor: None,
            prev_cursor: None,
            limit: 25,
        })
    }

    async fn create_consumer_group(
        &self,
        _ctx: &SecurityContext,
        req: CreateConsumerGroupRequest,
    ) -> Result<ConsumerGroup, EventBrokerError> {
        self.record(BrokerCall::CreateConsumerGroup {
            client_agent: req.client_agent,
            description: req.description,
        });
        Ok(ConsumerGroup {
            id: CREATED_GROUP,
            tenant: Uuid::from_u128(0x1402),
            owner_principal: Uuid::from_u128(0x1401),
            kind: ConsumerGroupKind::Anonymous,
            description: None,
            created_at: chrono::DateTime::UNIX_EPOCH,
        })
    }

    async fn join(
        &self,
        _ctx: &SecurityContext,
        req: JoinRequest,
    ) -> Result<SubscriptionAssignment, EventBrokerError> {
        self.record(BrokerCall::Join {
            group: req.consumer_group,
        });
        Err(EventBrokerError::Transport(
            "the broker refuses every JOIN".to_owned(),
        ))
    }
}

/// A context that identifies its caller in process, so `start()` gets past the
/// identity check.
fn identified_context() -> SecurityContext {
    SecurityContext::builder()
        .subject_id(Uuid::from_u128(0x1401))
        .subject_tenant_id(Uuid::from_u128(0x1402))
        .build()
        .expect("context with ids builds")
}

#[test]
fn a_consumer_with_a_nil_subject_and_no_token_has_no_identity() {
    let ctx = SecurityContext::builder()
        .subject_id(Uuid::nil())
        .subject_tenant_id(Uuid::from_u128(0x1402))
        .build()
        .expect("context with a nil subject builds");
    let builder = ConsumerBuilder::new_unbound().security_context(ctx);

    let Err(EventBrokerError::InvalidConsumerOptions { detail }) = builder.require_identity()
    else {
        panic!("a nil subject without a bearer token must be refused");
    };

    assert_eq!(
        detail,
        "the consumer has no identity: set a security context with a subject and a tenant, \
         or one with a bearer token"
    );
}

#[test]
fn a_consumer_with_a_nil_tenant_and_no_token_has_no_identity() {
    let ctx = SecurityContext::builder()
        .subject_id(Uuid::from_u128(0x1401))
        .subject_tenant_id(Uuid::nil())
        .build()
        .expect("context with a nil tenant builds");
    let builder = ConsumerBuilder::new_unbound().security_context(ctx);

    let Err(EventBrokerError::InvalidConsumerOptions { detail }) = builder.require_identity()
    else {
        panic!("a nil tenant without a bearer token must be refused");
    };

    assert_eq!(
        detail,
        "the consumer has no identity: set a security context with a subject and a tenant, \
         or one with a bearer token"
    );
}

#[test]
fn a_consumer_with_a_token_but_no_ids_has_an_identity() {
    let ctx = SecurityContext::builder()
        .subject_id(Uuid::nil())
        .subject_tenant_id(Uuid::nil())
        .bearer_token("bearer-token".to_owned())
        .build()
        .expect("token-only context builds");
    let builder = ConsumerBuilder::new_unbound().security_context(ctx);

    assert!(
        matches!(builder.require_identity(), Ok(())),
        "a bearer token alone identifies the caller over REST"
    );
}

#[test]
fn a_consumer_with_a_subject_and_a_tenant_has_an_identity() {
    let ctx = SecurityContext::builder()
        .subject_id(Uuid::from_u128(0x1401))
        .subject_tenant_id(Uuid::from_u128(0x1402))
        .build()
        .expect("context with ids builds");
    let builder = ConsumerBuilder::new_unbound().security_context(ctx);

    assert!(
        matches!(builder.require_identity(), Ok(())),
        "a subject and a tenant identify the caller in process"
    );
}

/// The default context is anonymous; `start()` refuses it before the type cache is
/// primed, so the panicking broker is never called.
#[tokio::test]
async fn a_consumer_without_an_identity_is_refused_before_it_calls_the_broker() {
    let ready = ConsumerBuilder::new(Arc::new(NoBroker))
        .group(ConsumerGroupRef::auto_anonymous("builder-no-identity"))
        .topics([ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        ))])
        .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
        .handler(NoopHandler);

    let Err(EventBrokerError::InvalidConsumerOptions { detail }) = ready.start().await else {
        panic!("a consumer without an identity must be refused at start");
    };

    assert_eq!(
        detail,
        "the consumer has no identity: set a security context with a subject and a tenant, \
         or one with a bearer token"
    );
}

#[tokio::test]
async fn an_unbound_consumer_with_an_identity_is_refused_for_its_missing_broker() {
    let ctx = SecurityContext::builder()
        .subject_id(Uuid::from_u128(0x1401))
        .subject_tenant_id(Uuid::from_u128(0x1402))
        .build()
        .expect("context with ids builds");
    let ready = ConsumerBuilder::new_unbound()
        .group(ConsumerGroupRef::auto_anonymous("builder-start"))
        .security_context(ctx)
        .topics([ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        ))])
        .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
        .handler(NoopHandler);

    let err = match ready.start().await {
        Ok(_) => panic!("unbound builder cannot open subscriptions"),
        Err(err) => err,
    };

    assert!(
        err.to_string().contains("broker not wired"),
        "unexpected error: {err}"
    );
}

#[test]
fn consumer_builder_accepts_batch_handler_terminal_method() {
    let _ready = ConsumerBuilder::new_unbound()
        .group(ConsumerGroupRef::auto_anonymous("builder-batch"))
        .topics([ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        ))])
        .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
        .batch_handler(NoopBatchHandler);
}

#[test]
fn consumer_builder_accepts_default_and_routed_handlers() {
    let _ready = ConsumerBuilder::new_unbound()
        .group(ConsumerGroupRef::auto_anonymous("builder-routed"))
        .topics([ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        ))])
        .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
        .default_handler(NoopHandler)
        .route()
        .topic(ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        )))
        .event_type(gpat(gts_id!(
            "cf.core.events.event.v1~example.orders.order_created.x.v1~"
        )))
        .handler(NoopHandler)
        .route()
        .topic(ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        )))
        .event_type(gpat(format!(
            "{GTS_ID_PREFIX}cf.core.events.event.v1~example.orders.*"
        )))
        .batch_handler(NoopBatchHandler);
}

#[test]
fn consumer_builder_accepts_route_only_with_topic_catch_all() {
    let _ready = ConsumerBuilder::new_unbound()
        .group(ConsumerGroupRef::auto_anonymous("builder-route-only"))
        .topics([ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        ))])
        .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
        .route()
        .topic(ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        )))
        .handler(NoopHandler);
}

#[test]
fn consumer_builders_keep_independent_profiles_and_listener_settings() {
    let low_latency = ConsumerBuilder::new_unbound()
        .group(ConsumerGroupRef::auto_anonymous("builder-independent-low"))
        .topics([ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        ))])
        .profile(ConsumerProfile::low_latency())
        .listener_settings(ConsumerListenerSettings {
            timeout: Duration::from_millis(25),
            channel_capacity: 8,
        })
        .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
        .handler(NoopHandler);

    let high_throughput = ConsumerBuilder::new_unbound()
        .group(ConsumerGroupRef::auto_anonymous("builder-independent-high"))
        .topics([ginst(gts_id!(
            "cf.core.events.topic.v1~example.payments.x.x.v1"
        ))])
        .profile(ConsumerProfile::high_throughput())
        .buffering(ConsumerBuffering {
            partition_capacity: 1024,
            high_watermark: 900,
            low_watermark: 512,
        })
        .listener_settings(ConsumerListenerSettings {
            timeout: Duration::from_millis(250),
            channel_capacity: 64,
        })
        .offset_manager(InMemoryOffsetManager::new(Fallback::Latest))
        .handler(NoopHandler);

    let low_settings = low_latency.builder.effective_settings().unwrap();
    let high_settings = high_throughput.builder.effective_settings().unwrap();

    assert_ne!(low_latency.builder.topics, high_throughput.builder.topics);
    assert_ne!(low_settings.batching, high_settings.batching);
    assert_ne!(low_settings.listener, high_settings.listener);
    assert_eq!(high_settings.buffering.partition_capacity, 1024);
}

#[tokio::test]
async fn routed_consumer_rejects_route_outside_subscription_topics() {
    let ready = ConsumerBuilder::new_unbound()
        .group(ConsumerGroupRef::auto_anonymous(
            "builder-routed-invalid-topic",
        ))
        .topics([ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        ))])
        .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
        .default_handler(NoopHandler)
        .route()
        .topic(ginst(gts_id!(
            "cf.core.events.topic.v1~example.payments.x.x.v1"
        )))
        .handler(NoopHandler);

    let err = match ready.start().await {
        Ok(_) => panic!("route validation must fail"),
        Err(err) => err,
    };

    assert!(
        matches!(err, EventBrokerError::InvalidConsumerOptions { .. }),
        "unexpected error: {err}"
    );
    assert!(
        err.to_string().contains("not part of the configured"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn routed_consumer_rejects_duplicate_routes() {
    let ready = ConsumerBuilder::new_unbound()
        .group(ConsumerGroupRef::auto_anonymous("builder-routed-duplicate"))
        .topics([ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        ))])
        .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
        .default_handler(NoopHandler)
        .route()
        .topic(ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        )))
        .event_type(gpat(gts_id!(
            "cf.core.events.event.v1~example.orders.order_created.x.v1~"
        )))
        .handler(NoopHandler)
        .route()
        .topic(ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        )))
        .event_type(gpat(gts_id!(
            "cf.core.events.event.v1~example.orders.order_created.x.v1~"
        )))
        .handler(NoopHandler);

    let err = match ready.start().await {
        Ok(_) => panic!("duplicate route validation must fail"),
        Err(err) => err,
    };

    assert!(
        matches!(err, EventBrokerError::InvalidConsumerOptions { .. }),
        "unexpected error: {err}"
    );
    assert!(
        err.to_string().contains("duplicate consumer route"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn routed_consumer_without_default_rejects_incomplete_routes() {
    let ready = ConsumerBuilder::new_unbound()
        .group(ConsumerGroupRef::auto_anonymous(
            "builder-routed-missing-default",
        ))
        .topics([ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        ))])
        .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
        .route()
        .topic(ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        )))
        .event_type(gpat(gts_id!(
            "cf.core.events.event.v1~example.orders.order_created.x.v1~"
        )))
        .handler(NoopHandler);

    let err = match ready.start().await {
        Ok(_) => panic!("route-only consumer without catch-all must fail"),
        Err(err) => err,
    };

    assert!(
        matches!(err, EventBrokerError::InvalidConsumerOptions { .. }),
        "unexpected error: {err}"
    );
    assert!(
        err.to_string().contains("without a default handler"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn routed_consumer_rejects_missing_subscription_topics() {
    let ready = ConsumerBuilder::new_unbound()
        .group(ConsumerGroupRef::auto_anonymous("builder-routed-no-topics"))
        .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
        .route()
        .topic(ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        )))
        .handler(NoopHandler);

    let err = match ready.start().await {
        Ok(_) => panic!("routed consumer without topics must fail"),
        Err(err) => err,
    };

    assert!(
        matches!(err, EventBrokerError::InvalidConsumerOptions { .. }),
        "unexpected error: {err}"
    );
    assert!(
        err.to_string()
            .contains("requires at least one configured topic"),
        "unexpected error: {err}"
    );
}

#[tokio::test]
async fn consumer_handle_exposes_subscription_inspection_and_stop() {
    let handle = ConsumerHandle::from_consumer(super::runtime::Consumer::new());

    assert!(handle.subscriptions().is_empty());
    handle.stop().await.expect("empty handle stop");
}

/// A consumer that names no group joins a new anonymous group created with its
/// client agent.
#[test]
fn a_consumer_without_a_group_joins_an_anonymous_group_created_with_its_client_agent() {
    let builder = ConsumerBuilder::new_unbound().client_agent("orders-worker/1.4.0");

    assert_eq!(
        builder.effective_group(),
        ConsumerGroupRef::AutoAnonymous {
            alias: "orders-worker/1.4.0".to_owned(),
        }
    );
}

/// A group set on the builder is the one the consumer joins, whatever its client
/// agent.
#[test]
fn a_consumer_joins_the_group_set_on_its_builder() {
    let builder = ConsumerBuilder::new_unbound()
        .client_agent("orders-worker/1.4.0")
        .group(ConsumerGroupRef::id(crate::ids::ConsumerGroupId(
            Uuid::from_u128(0x2201),
        )));

    assert_eq!(
        builder.effective_group(),
        ConsumerGroupRef::Id(crate::ids::ConsumerGroupId(Uuid::from_u128(0x2201)))
    );
}

/// A consumer with no slots would create its anonymous group and never join it, so
/// `start()` refuses it before any broker call.
#[tokio::test]
async fn a_consumer_with_no_parallel_slots_is_refused_and_creates_no_group() {
    let broker = Arc::new(RecordingBroker::listing_no_event_types());
    let ready = ConsumerBuilder::new(broker.clone())
        .security_context(identified_context())
        .client_agent("orders-worker/1.4.0")
        .topics([ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        ))])
        .parallelism(0)
        .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
        .handler(NoopHandler);

    let started = tokio::time::timeout(BOUND, ready.start())
        .await
        .expect("start returns within the bound");

    let Err(error) = started else {
        panic!("a consumer with no slots must be refused at start");
    };
    let EventBrokerError::InvalidConsumerOptions { detail } = &error else {
        panic!("a consumer with no slots must be refused as invalid, got {error:?}");
    };
    assert_eq!(detail, "parallelism must be at least 1");
    assert_eq!(broker.calls(), Vec::<BrokerCall>::new());
}

/// The broker refuses a zero `session_timeout` on every JOIN, so each slot would end
/// at its first JOIN and the anonymous group would be left without members. `start()`
/// refuses it before any broker call.
#[tokio::test]
async fn a_consumer_with_a_zero_session_timeout_is_refused_and_creates_no_group() {
    let broker = Arc::new(RecordingBroker::listing_no_event_types());
    let ready = ConsumerBuilder::new(broker.clone())
        .security_context(identified_context())
        .client_agent("orders-worker/1.4.0")
        .topics([ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        ))])
        .session_timeout(Duration::ZERO)
        .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
        .handler(NoopHandler);

    let started = tokio::time::timeout(BOUND, ready.start())
        .await
        .expect("start returns within the bound");

    let Err(error) = started else {
        panic!("a consumer with a zero session timeout must be refused at start");
    };
    let EventBrokerError::InvalidConsumerOptions { detail } = &error else {
        panic!("a zero session timeout must be refused as invalid, got {error:?}");
    };
    assert_eq!(detail, "session_timeout must be positive");
    assert_eq!(broker.calls(), Vec::<BrokerCall>::new());
}

/// Only a zero duration is refused: a positive one under a second passes the checks
/// `start()` makes before any broker call.
#[test]
fn a_consumer_accepts_a_sub_second_session_timeout() {
    let builder = ConsumerBuilder::new_unbound().session_timeout(Duration::from_millis(1));

    builder
        .effective_settings()
        .expect("a positive sub-second session timeout passes start's checks");

    assert_eq!(builder.session_timeout, Some(Duration::from_millis(1)));
}

/// The event types are listed before the group is resolved, so a start that fails
/// to list them creates no anonymous group.
#[tokio::test]
async fn a_consumer_whose_type_lookup_fails_creates_no_group() {
    let broker = Arc::new(RecordingBroker::refusing_the_event_type_lookup());
    let ready = ConsumerBuilder::new(broker.clone())
        .security_context(identified_context())
        .client_agent("orders-worker/1.4.0")
        .topics([ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        ))])
        .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
        .handler(NoopHandler);

    let started = tokio::time::timeout(BOUND, ready.start())
        .await
        .expect("start returns within the bound");

    let Err(error) = started else {
        panic!("the failed type lookup must fail the start");
    };
    let EventBrokerError::Unauthorized { detail } = &error else {
        panic!("the start must fail with the type lookup's error, got {error:?}");
    };
    assert_eq!(detail, "the caller may not read event types");
    assert_eq!(broker.calls(), vec![BrokerCall::ListEventTypes]);
}

/// The broker refuses a client agent outside the RFC 9110 User-Agent grammar on
/// every JOIN, so a consumer of an existing group with one would start and never
/// consume. `start()` refuses it before any broker call.
#[tokio::test]
async fn a_consumer_of_an_existing_group_with_an_off_grammar_client_agent_is_refused_at_start() {
    let broker = Arc::new(RecordingBroker::listing_no_event_types());
    let ready = ConsumerBuilder::new(broker.clone())
        .security_context(identified_context())
        .client_agent("agent/")
        .group(ConsumerGroupRef::existing(CREATED_GROUP))
        .topics([ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        ))])
        .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
        .handler(NoopHandler);

    let started = tokio::time::timeout(BOUND, ready.start())
        .await
        .expect("start returns within the bound");

    let Err(error) = started else {
        panic!("a consumer with an off-grammar client agent must be refused at start");
    };
    let EventBrokerError::InvalidTextField {
        field,
        detail,
        reason,
    } = &error
    else {
        panic!("the client agent must be refused as an invalid text field, got {error:?}");
    };
    assert_eq!(
        (*field, detail.as_str(), *reason),
        (
            "client_agent",
            "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )",
            "user_agent_grammar"
        )
    );
    assert_eq!(broker.calls(), Vec::<BrokerCall>::new());
}

/// A consumer that names no group creates its anonymous group with its client
/// agent, which the broker would refuse when over 256 bytes. `start()` refuses
/// it first, so no group is created.
#[tokio::test]
async fn a_consumer_with_an_over_long_client_agent_is_refused_before_creating_its_group() {
    let broker = Arc::new(RecordingBroker::listing_no_event_types());
    let ready = ConsumerBuilder::new(broker.clone())
        .security_context(identified_context())
        .client_agent("a".repeat(257))
        .topics([ginst(gts_id!(
            "cf.core.events.topic.v1~example.orders.x.x.v1"
        ))])
        .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
        .handler(NoopHandler);

    let started = tokio::time::timeout(BOUND, ready.start())
        .await
        .expect("start returns within the bound");

    let Err(error) = started else {
        panic!("a consumer with an over-long client agent must be refused at start");
    };
    let EventBrokerError::InvalidTextField {
        field,
        detail,
        reason,
    } = &error
    else {
        panic!("the client agent must be refused as an invalid text field, got {error:?}");
    };
    assert_eq!(
        (*field, detail.as_str(), *reason),
        (
            "client_agent",
            "must be 1-256 bytes, got 257",
            "field_too_long"
        )
    );
    assert_eq!(broker.calls(), Vec::<BrokerCall>::new());
}

#[cfg(feature = "db")]
mod tx_typestate {

    use async_trait::async_trait;

    use super::*;
    use crate::consumer::{
        CommitOffsetInTx, ConsumerOffsetManager, OffsetManagerError, OffsetStore, Position,
        TxBatchHandler, TxCommitHandle, TxEventHandler, WithTx,
    };
    use crate::ids::ConsumerGroupId;
    use crate::sequence::Sequence;

    #[derive(Default)]
    struct RecordingTxOffsetManager;

    #[async_trait]
    impl OffsetStore for RecordingTxOffsetManager {
        async fn load_position(
            &self,
            _group: &ConsumerGroupId,
            _topic: &GtsInstanceId,
            _partition: u32,
        ) -> Result<Position, OffsetManagerError> {
            Ok(Fallback::Earliest.into())
        }
    }

    #[async_trait]
    impl CommitOffsetInTx for RecordingTxOffsetManager {
        async fn commit_in_tx<TX>(
            &self,
            _txn: &TX,
            _group: &ConsumerGroupId,
            _topic: &GtsInstanceId,
            _partition: u32,
            _offset: Sequence,
        ) -> Result<(), OffsetManagerError>
        where
            TX: toolkit_db::secure::DBRunner + Sync,
        {
            Ok(())
        }
    }

    impl ConsumerOffsetManager for RecordingTxOffsetManager {
        type BuilderState = WithTx<Self>;

        fn into_builder_state(self) -> Self::BuilderState {
            WithTx(self)
        }
    }

    struct NoopTxHandler;

    #[async_trait]
    impl TxEventHandler<serde_json::Value, RecordingTxOffsetManager> for NoopTxHandler {
        async fn handle(
            &self,
            _event: EventV1,
            _delivery: &Delivery,
            _commit: TxCommitHandle<RecordingTxOffsetManager>,
        ) -> Result<HandlerOutcome, ConsumerError> {
            Ok(HandlerOutcome::Success)
        }
    }

    struct NoopTxBatchHandler;

    #[async_trait]
    impl TxBatchHandler<serde_json::Value, RecordingTxOffsetManager> for NoopTxBatchHandler {
        async fn handle_batch(
            &self,
            _batch: &EventBatch<'_, serde_json::Value>,
            _delivery: &Delivery,
            _commit: TxCommitHandle<RecordingTxOffsetManager>,
        ) -> Result<HandlerOutcome, ConsumerError> {
            Ok(HandlerOutcome::Success)
        }
    }

    /// As for the broker-only runtime, the transactional runtime refuses the default
    /// anonymous context before it calls the panicking broker.
    #[tokio::test]
    async fn a_transactional_consumer_without_an_identity_is_refused_before_it_calls_the_broker() {
        let ready = ConsumerBuilder::new(Arc::new(NoBroker))
            .group(ConsumerGroupRef::auto_anonymous("builder-tx-no-identity"))
            .topics([ginst(gts_id!(
                "cf.core.events.topic.v1~example.orders.x.x.v1"
            ))])
            .offset_manager(RecordingTxOffsetManager)
            .handler(NoopTxHandler);

        let Err(EventBrokerError::InvalidConsumerOptions { detail }) = ready.start().await else {
            panic!("a transactional consumer without an identity must be refused at start");
        };

        assert_eq!(
            detail,
            "the consumer has no identity: set a security context with a subject and a tenant, \
             or one with a bearer token"
        );
    }

    /// As for the broker-only runtime, the event types are listed before the group
    /// is resolved, so a start that fails to list them creates no anonymous group.
    #[tokio::test]
    async fn a_transactional_consumer_whose_type_lookup_fails_creates_no_group() {
        let broker = Arc::new(RecordingBroker::refusing_the_event_type_lookup());
        let ready = ConsumerBuilder::new(broker.clone())
            .security_context(identified_context())
            .client_agent("orders-worker/1.4.0")
            .topics([ginst(gts_id!(
                "cf.core.events.topic.v1~example.orders.x.x.v1"
            ))])
            .offset_manager(RecordingTxOffsetManager)
            .handler(NoopTxHandler);

        let started = tokio::time::timeout(BOUND, ready.start())
            .await
            .expect("start returns within the bound");

        let Err(error) = started else {
            panic!("the failed type lookup must fail the start");
        };
        let EventBrokerError::Unauthorized { detail } = &error else {
            panic!("the start must fail with the type lookup's error, got {error:?}");
        };
        assert_eq!(detail, "the caller may not read event types");
        assert_eq!(broker.calls(), vec![BrokerCall::ListEventTypes]);
    }

    /// As for the broker-only runtime, the transactional runtime refuses a client
    /// agent outside the RFC 9110 User-Agent grammar before any broker call.
    #[tokio::test]
    async fn a_transactional_consumer_with_an_off_grammar_client_agent_is_refused_at_start() {
        let broker = Arc::new(RecordingBroker::listing_no_event_types());
        let ready = ConsumerBuilder::new(broker.clone())
            .security_context(identified_context())
            .client_agent("agent/")
            .group(ConsumerGroupRef::existing(CREATED_GROUP))
            .topics([ginst(gts_id!(
                "cf.core.events.topic.v1~example.orders.x.x.v1"
            ))])
            .offset_manager(RecordingTxOffsetManager)
            .handler(NoopTxHandler);

        let started = tokio::time::timeout(BOUND, ready.start())
            .await
            .expect("start returns within the bound");

        let Err(error) = started else {
            panic!("a transactional consumer with an off-grammar client agent must be refused");
        };
        let EventBrokerError::InvalidTextField {
            field,
            detail,
            reason,
        } = &error
        else {
            panic!("the client agent must be refused as an invalid text field, got {error:?}");
        };
        assert_eq!(
            (*field, detail.as_str(), *reason),
            (
                "client_agent",
                "must follow the RFC 9110 User-Agent grammar: product *( SP ( product / comment ) )",
                "user_agent_grammar"
            )
        );
        assert_eq!(broker.calls(), Vec::<BrokerCall>::new());
    }

    /// As for the broker-only runtime, the transactional runtime refuses a zero
    /// `session_timeout` before any broker call.
    #[tokio::test]
    async fn a_transactional_consumer_with_a_zero_session_timeout_is_refused_at_start() {
        let broker = Arc::new(RecordingBroker::listing_no_event_types());
        let ready = ConsumerBuilder::new(broker.clone())
            .security_context(identified_context())
            .client_agent("orders-worker/1.4.0")
            .group(ConsumerGroupRef::existing(CREATED_GROUP))
            .topics([ginst(gts_id!(
                "cf.core.events.topic.v1~example.orders.x.x.v1"
            ))])
            .session_timeout(Duration::ZERO)
            .offset_manager(RecordingTxOffsetManager)
            .handler(NoopTxHandler);

        let started = tokio::time::timeout(BOUND, ready.start())
            .await
            .expect("start returns within the bound");

        let Err(error) = started else {
            panic!("a transactional consumer with a zero session timeout must be refused");
        };
        let EventBrokerError::InvalidConsumerOptions { detail } = &error else {
            panic!("a zero session timeout must be refused as invalid, got {error:?}");
        };
        assert_eq!(detail, "session_timeout must be positive");
        assert_eq!(broker.calls(), Vec::<BrokerCall>::new());
    }

    /// The group is resolved once, in `start()` before any slot spawns, so both slots
    /// join the one group created. The test runtime is single-threaded and nothing
    /// is awaited between `start()` returning and the first read, so no slot has run
    /// yet at that read. The test then yields until both JOINs have reached the broker,
    /// so the assert after the stop does not rely on a slot sending its JOIN before it
    /// first checks its cancel. A yield lets each slot run until it next waits, and a
    /// slot sends its JOIN in its first run, so the 16 yields allowed are far more than
    /// the wait needs. Each JOIN fails in transport, so its slot waits 125 to 250 ms
    /// to try again. The paused clock moves only when every task waits, and a test that
    /// yields is not waiting, so those 125 ms cannot pass before the stop, however long
    /// the process is held up. The stop cancels the wait, so no slot sends a second JOIN.
    #[tokio::test(start_paused = true)]
    async fn the_slots_of_one_transactional_consumer_resolve_one_group() {
        let broker = Arc::new(RecordingBroker::listing_no_event_types());
        let ready = ConsumerBuilder::new(broker.clone())
            .security_context(identified_context())
            .client_agent("orders-worker/1.4.0")
            .topics([ginst(gts_id!(
                "cf.core.events.topic.v1~example.orders.x.x.v1"
            ))])
            .parallelism(2)
            .offset_manager(RecordingTxOffsetManager)
            .handler(NoopTxHandler);

        let handle = tokio::time::timeout(BOUND, ready.start())
            .await
            .expect("start returns within the bound")
            .expect("the consumer starts");

        assert_eq!(
            broker.calls(),
            vec![
                BrokerCall::ListEventTypes,
                BrokerCall::CreateConsumerGroup {
                    client_agent: "orders-worker/1.4.0".to_owned(),
                    description: None,
                },
            ]
        );

        tokio::time::timeout(BOUND, async {
            for _ in 0..16 {
                if broker.calls().len() == 4 {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the wait for both JOINs ends within the bound");
        tokio::time::timeout(BOUND, handle.stop())
            .await
            .expect("stop returns within the bound")
            .expect("the consumer stops");

        assert_eq!(
            broker.calls(),
            vec![
                BrokerCall::ListEventTypes,
                BrokerCall::CreateConsumerGroup {
                    client_agent: "orders-worker/1.4.0".to_owned(),
                    description: None,
                },
                BrokerCall::Join {
                    group: CREATED_GROUP
                },
                BrokerCall::Join {
                    group: CREATED_GROUP
                },
            ]
        );
    }

    #[test]
    fn consumer_builder_accepts_transactional_typestate_quadrants() {
        let _single = ConsumerBuilder::new_unbound()
            .group(ConsumerGroupRef::auto_anonymous("builder-tx-single"))
            .topics([ginst(gts_id!(
                "cf.core.events.topic.v1~example.orders.x.x.v1"
            ))])
            .offset_manager(RecordingTxOffsetManager)
            .handler(NoopTxHandler);

        let _batch = ConsumerBuilder::new_unbound()
            .group(ConsumerGroupRef::auto_anonymous("builder-tx-batch"))
            .topics([ginst(gts_id!(
                "cf.core.events.topic.v1~example.orders.x.x.v1"
            ))])
            .offset_manager(RecordingTxOffsetManager)
            .batch_handler(NoopTxBatchHandler);

        let _routed = ConsumerBuilder::new_unbound()
            .group(ConsumerGroupRef::auto_anonymous("builder-tx-routed"))
            .topics([ginst(gts_id!(
                "cf.core.events.topic.v1~example.orders.x.x.v1"
            ))])
            .offset_manager(RecordingTxOffsetManager)
            .default_handler(NoopTxHandler)
            .route()
            .topic(ginst(gts_id!(
                "cf.core.events.topic.v1~example.orders.x.x.v1"
            )))
            .event_type(gpat(gts_id!(
                "cf.core.events.event.v1~example.orders.order_created.x.v1~"
            )))
            .batch_handler(NoopTxBatchHandler);
    }
}

/// Tests for `run_blocking`: it returns the first slot failure with its cause, and
/// `Ok(())` only after the caller's cancel.
mod run_blocking {
    use std::sync::Mutex;
    use std::time::Duration;

    use async_trait::async_trait;
    use tokio_util::sync::CancellationToken;
    use toolkit_canonical_errors::CanonicalError;
    use uuid::Uuid;

    use super::*;
    use crate::api::{AssignedPartition, FrameStream, SeekPosition, SeekResult, WireFrame};
    use crate::broker_stub::BrokerStub;
    use crate::gts::StoredPosition;
    use crate::ids::SubscriptionId;
    use crate::sequence::Sequence;

    /// How long a `run_blocking` call may take to end. On the paused clock this
    /// bound is virtual time: a run whose cause arrives ends inside it (the 16
    /// waits of a spent budget sum to at most 62.75 s virtual), and a run
    /// that would hang makes the outer timer the only pending one, which fires.
    const RUN_BOUND: Duration = Duration::from_secs(70);

    const ORDERS_TOPIC: &str = gts_id!("cf.core.events.topic.v1~example.mock.route.orders.v1");
    const ORDER_CREATED: &str =
        gts_id!("cf.core.events.event.v1~example.mock.route.order_created.v1~");
    const SUBJECT_TYPE: &str = "gts.x.eb.test.subject.v1~";

    /// What a stream opened on a `RunBlockingBroker` does.
    #[derive(Clone, Copy)]
    enum StreamShape {
        /// Ends before its first frame.
        Ends,
        /// Serves one event on the first opened stream, and no frame on any.
        OneEvent,
        /// Never sends a frame.
        Pending,
    }

    /// A broker double for the `run_blocking` tests: each JOIN (counted from 1)
    /// hands out the next subscription with the orders partition or is refused
    /// with `join_error`'s, each SEEK (counted from 1) may fail, and every stream
    /// follows `streams`. The `run_blocking` tests mirror
    /// `dispatcher_tests::SeekOrJoinFailsBroker` without wiring doubles between
    /// the test modules.
    struct RunBlockingBroker {
        joins: Mutex<u128>,
        seek_count: Mutex<usize>,
        leaves: Mutex<Vec<SubscriptionId>>,
        streams_opened: Mutex<usize>,
        join_error: fn(u128) -> Option<EventBrokerError>,
        seek_fails: fn(usize) -> bool,
        streams: StreamShape,
        /// The caller's cancel token to fire while JOIN `n` (counted from 1) is
        /// being answered, so a test can land the cancel and the slot's later
        /// failure in one poll of `run_blocking`'s select.
        cancel_at_join: Option<(u128, CancellationToken)>,
    }

    impl RunBlockingBroker {
        fn with(
            join_error: fn(u128) -> Option<EventBrokerError>,
            seek_fails: fn(usize) -> bool,
            streams: StreamShape,
        ) -> Self {
            Self {
                joins: Mutex::new(0),
                seek_count: Mutex::new(0),
                leaves: Mutex::new(Vec::new()),
                streams_opened: Mutex::new(0),
                join_error,
                seek_fails,
                streams,
                cancel_at_join: None,
            }
        }

        /// `with(..)` plus the caller's cancel token, fired by the broker as JOIN
        /// number `at_join` is refused, before its error is handed back.
        fn with_cancel_at_join(
            join_error: fn(u128) -> Option<EventBrokerError>,
            seek_fails: fn(usize) -> bool,
            streams: StreamShape,
            at_join: u128,
            cancel: CancellationToken,
        ) -> Self {
            Self {
                cancel_at_join: Some((at_join, cancel)),
                ..Self::with(join_error, seek_fails, streams)
            }
        }

        fn join_count(&self) -> u128 {
            *self.joins.lock().expect("joins lock")
        }

        fn leaves_seen(&self) -> Vec<SubscriptionId> {
            self.leaves.lock().expect("leaves lock").clone()
        }
    }

    /// The id of the nth JOIN's subscription, counting from 1.
    fn joined_subscription(n: u128) -> SubscriptionId {
        SubscriptionId(Uuid::from_u128(0x3000 + n))
    }

    /// The one partition every JOIN is assigned.
    fn orders_partition() -> Vec<AssignedPartition> {
        vec![AssignedPartition {
            topic: ginst(ORDERS_TOPIC),
            partition: 0,
        }]
    }

    /// The 401 a REST JOIN reads back: a canonical `Unauthenticated` in the `Other`
    /// form the SDK's error inversion leaves it in.
    fn unauthenticated_join() -> EventBrokerError {
        EventBrokerError::Other {
            canonical: CanonicalError::unauthenticated()
                .with_reason("AUTHN_FAILED".to_owned())
                .create(),
        }
    }

    /// A JOIN never refused.
    fn no_join_error(_n: u128) -> Option<EventBrokerError> {
        None
    }

    /// Every re-JOIN after the first, refused with the 401.
    fn every_rejoin_join_refused(n: u128) -> Option<EventBrokerError> {
        (n > 1).then(unauthenticated_join)
    }

    /// A SEEK never failing.
    fn no_seek_failure(_n: usize) -> bool {
        false
    }

    /// A SEEK always failing.
    fn every_seek_fails(_n: usize) -> bool {
        true
    }

    /// The SEEK error the double injects, afresh for each failing SEEK.
    fn injected_seek_error() -> EventBrokerError {
        EventBrokerError::Transport("injected".to_owned())
    }

    /// The one event the double serves on its first stream.
    fn served_event() -> EventV1 {
        EventV1::builder_for(
            gts::GtsTypeId::new(ORDER_CREATED),
            serde_json::json!({ "offset": 10 }),
        )
        .id(Uuid::from_u128(10))
        .subject_tenant(Uuid::nil())
        .subject("event-10")
        .subject_type_of(gts::GtsTypeId::new(SUBJECT_TYPE))
        .occurred_at("2026-01-02T03:04:05Z".parse().expect("valid timestamp"))
        .build()
        .expect("the served event builds")
        .stamp_position(StoredPosition {
            partition: 0,
            sequence: Sequence::assigned(10),
            sequence_time: "2026-01-02T03:04:06Z".parse().expect("valid timestamp"),
        })
    }

    /// A stream that never sends a frame.
    fn pending_stream() -> FrameStream {
        Box::pin(futures_util::stream::once(std::future::pending::<
            Result<WireFrame, EventBrokerError>,
        >()))
    }

    #[async_trait]
    impl BrokerStub for RunBlockingBroker {
        async fn list_event_types(
            &self,
            _ctx: &SecurityContext,
            _query: EventTypeQuery,
        ) -> Result<Page<EventType>, EventBrokerError> {
            Ok(Page {
                items: vec![EventType {
                    id: gts::GtsTypeId::new(ORDER_CREATED),
                    topic: ginst(ORDERS_TOPIC),
                    description: None,
                    allowed_subject_types: Vec::new(),
                    partition_key: "/source".to_owned(),
                    data_schema: serde_json::json!({}),
                }],
                next_cursor: None,
                prev_cursor: None,
                limit: 25,
            })
        }

        async fn create_consumer_group(
            &self,
            _ctx: &SecurityContext,
            _req: CreateConsumerGroupRequest,
        ) -> Result<ConsumerGroup, EventBrokerError> {
            Ok(ConsumerGroup {
                id: ConsumerGroupId(Uuid::from_u128(0x3101)),
                tenant: Uuid::from_u128(0x1402),
                owner_principal: Uuid::from_u128(0x1401),
                kind: ConsumerGroupKind::Anonymous,
                description: None,
                created_at: chrono::DateTime::UNIX_EPOCH,
            })
        }

        async fn join(
            &self,
            _ctx: &SecurityContext,
            _req: JoinRequest,
        ) -> Result<SubscriptionAssignment, EventBrokerError> {
            let n = {
                let mut joins = self.joins.lock().expect("joins lock");
                *joins += 1;
                *joins
            };
            if let Some((at_join, token)) = &self.cancel_at_join
                && *at_join == n
            {
                token.cancel();
            }
            if let Some(error) = (self.join_error)(n) {
                return Err(error);
            }
            Ok(SubscriptionAssignment {
                id: joined_subscription(n),
                topology_version: 1,
                assigned: orders_partition(),
                unmatched_types: Vec::new(),
            })
        }

        async fn seek(
            &self,
            _ctx: &SecurityContext,
            _id: SubscriptionId,
            _topology_version: i64,
            _positions: &[SeekPosition],
        ) -> Result<Vec<SeekResult>, EventBrokerError> {
            let n = {
                let mut seek_count = self.seek_count.lock().expect("seek count lock");
                *seek_count += 1;
                *seek_count
            };
            if (self.seek_fails)(n) {
                return Err(injected_seek_error());
            }
            Ok(Vec::new())
        }

        async fn leave(
            &self,
            _ctx: &SecurityContext,
            id: SubscriptionId,
        ) -> Result<(), EventBrokerError> {
            self.leaves.lock().expect("leaves lock").push(id);
            Ok(())
        }

        async fn stream(
            &self,
            _ctx: &SecurityContext,
            _id: SubscriptionId,
        ) -> Result<FrameStream, EventBrokerError> {
            match self.streams {
                StreamShape::Ends => Ok(Box::pin(futures_util::stream::empty())),
                StreamShape::OneEvent => {
                    let opened = {
                        let mut streams_opened =
                            self.streams_opened.lock().expect("streams opened lock");
                        *streams_opened += 1;
                        *streams_opened
                    };
                    if opened == 1 {
                        Ok(Box::pin(futures_util::StreamExt::chain(
                            futures_util::stream::iter([Ok(WireFrame::Event(served_event()))]),
                            pending_stream(),
                        )))
                    } else {
                        Ok(pending_stream())
                    }
                }
                StreamShape::Pending => Ok(pending_stream()),
            }
        }
    }

    /// A handler that panics on its first event.
    struct PanickingHandler;

    #[async_trait]
    impl EventHandler<serde_json::Value> for PanickingHandler {
        async fn handle(
            &self,
            _event: EventV1,
            _delivery: &Delivery,
        ) -> Result<HandlerOutcome, ConsumerError> {
            panic!("the handler panicked");
        }
    }

    /// Every re-JOIN after the first is refused with the REST 401: the budget is
    /// spent after 16 refused re-JOINs (the start JOIN succeeded uncounted), and
    /// `run_blocking` returns the exhausted error with the 401 as its cause. The 16
    /// waits sum to 62.75 s at their longest, and half of each is fixed. A run whose
    /// waits are not random takes the whole 62.75 s.
    #[tokio::test(start_paused = true)]
    async fn run_blocking_returns_the_first_slot_failure_with_its_cause() {
        let broker = Arc::new(RunBlockingBroker::with(
            every_rejoin_join_refused,
            no_seek_failure,
            StreamShape::Ends,
        ));
        let ready = ConsumerBuilder::new(broker.clone())
            .security_context(identified_context())
            .client_agent("orders-worker/1.4.0")
            .topics([ginst(ORDERS_TOPIC)])
            .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
            .handler(NoopHandler);
        let cancel = CancellationToken::new();
        let started = tokio::time::Instant::now();

        let result = tokio::time::timeout(RUN_BOUND, ready.run_blocking(cancel))
            .await
            .expect("the run ends within the bound");
        let elapsed = started.elapsed();

        let Err(EventBrokerError::SubscriptionRecoveryExhausted {
            attempts,
            detail,
            last_error,
        }) = result
        else {
            panic!("expected SubscriptionRecoveryExhausted, got {result:?}");
        };
        assert_eq!(
            (attempts, detail.as_str()),
            (17, "max re-JOIN attempts exceeded")
        );
        let Some(error) = last_error else {
            panic!("expected the refused re-JOIN as the last error, got None");
        };
        let EventBrokerError::Other { canonical } = *error else {
            panic!("expected the refused re-JOIN as the last error, got {error:?}");
        };
        assert!(
            matches!(canonical, CanonicalError::Unauthenticated { .. }),
            "expected a canonical Unauthenticated as the last error, got {canonical:?}"
        );
        assert_eq!(broker.join_count(), 17);
        assert_eq!(broker.leaves_seen(), vec![joined_subscription(1)]);
        assert!(
            (Duration::from_millis(31_375)..Duration::from_millis(62_750)).contains(&elapsed),
            "the 16 waits took {elapsed:?}"
        );
    }

    /// `.recovery(..)` sets the slot's attempts and waits: with 2 attempts the third
    /// failure ends the run, after two waits of 0.5 to 1 s each.
    #[tokio::test(start_paused = true)]
    async fn the_recovery_setting_bounds_the_attempts_and_the_waits_of_a_slot() {
        let broker = Arc::new(RunBlockingBroker::with(
            every_rejoin_join_refused,
            no_seek_failure,
            StreamShape::Ends,
        ));
        let ready = ConsumerBuilder::new(broker.clone())
            .security_context(identified_context())
            .client_agent("orders-worker/1.4.0")
            .topics([ginst(ORDERS_TOPIC)])
            .recovery(ConsumerRecovery {
                base_delay: Duration::from_secs(1),
                max_delay: Duration::from_secs(1),
                max_attempts: 2,
            })
            .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
            .handler(NoopHandler);
        let cancel = CancellationToken::new();
        let started = tokio::time::Instant::now();

        let result = tokio::time::timeout(RUN_BOUND, ready.run_blocking(cancel))
            .await
            .expect("the run ends within the bound");
        let elapsed = started.elapsed();

        let Err(EventBrokerError::SubscriptionRecoveryExhausted {
            attempts,
            detail,
            last_error,
        }) = result
        else {
            panic!("expected SubscriptionRecoveryExhausted, got {result:?}");
        };
        assert_eq!(
            (attempts, detail.as_str()),
            (3, "max re-JOIN attempts exceeded")
        );
        let Some(error) = last_error else {
            panic!("expected the refused re-JOIN as the last error, got None");
        };
        let EventBrokerError::Other { canonical } = *error else {
            panic!("expected the refused re-JOIN as the last error, got {error:?}");
        };
        assert!(
            matches!(canonical, CanonicalError::Unauthenticated { .. }),
            "expected a canonical Unauthenticated as the last error, got {canonical:?}"
        );
        assert_eq!(broker.join_count(), 3);
        assert_eq!(broker.leaves_seen(), vec![joined_subscription(1)]);
        // Each wait can round up to the timer's next millisecond.
        assert!(
            (Duration::from_secs(1)..=Duration::from_millis(2_002)).contains(&elapsed),
            "the 2 waits took {elapsed:?}"
        );
    }

    /// A first JOIN refused with 403 ends the run at once through the failure
    /// mailbox, without a re-JOIN and without a LEAVE.
    #[tokio::test(start_paused = true)]
    async fn run_blocking_returns_a_refused_first_join_at_once() {
        fn forbidden_join(n: u128) -> Option<EventBrokerError> {
            (n >= 1).then(|| EventBrokerError::Unauthorized {
                detail: "the caller may not join this group".to_owned(),
            })
        }
        let broker = Arc::new(RunBlockingBroker::with(
            forbidden_join,
            no_seek_failure,
            StreamShape::Pending,
        ));
        let ready = ConsumerBuilder::new(broker.clone())
            .security_context(identified_context())
            .client_agent("orders-worker/1.4.0")
            .topics([ginst(ORDERS_TOPIC)])
            .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
            .handler(NoopHandler);
        let cancel = CancellationToken::new();

        let result = tokio::time::timeout(RUN_BOUND, ready.run_blocking(cancel))
            .await
            .expect("the run ends within the bound");

        let Err(EventBrokerError::Unauthorized { detail }) = result else {
            panic!("expected Unauthorized, got {result:?}");
        };
        assert_eq!(detail, "the caller may not join this group");
        assert_eq!(broker.join_count(), 1);
        assert_eq!(broker.leaves_seen(), Vec::<SubscriptionId>::new());
    }

    /// A healthy run the caller cancels returns `Ok(())` after the stop, which
    /// left the one subscription the slot joined.
    #[tokio::test(start_paused = true)]
    async fn run_blocking_returns_ok_when_the_caller_cancels_a_healthy_run() {
        let broker = Arc::new(RunBlockingBroker::with(
            no_join_error,
            no_seek_failure,
            StreamShape::Pending,
        ));
        let ready = ConsumerBuilder::new(broker.clone())
            .security_context(identified_context())
            .client_agent("orders-worker/1.4.0")
            .topics([ginst(ORDERS_TOPIC)])
            .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
            .handler(NoopHandler);
        let cancel = CancellationToken::new();
        tokio::spawn({
            let cancel = cancel.clone();
            async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                cancel.cancel();
            }
        });

        let result = tokio::time::timeout(RUN_BOUND, ready.run_blocking(cancel))
            .await
            .expect("the run ends within the bound");

        let Ok(()) = result else {
            panic!("expected the cancelled run to end cleanly, got {result:?}");
        };
        assert_eq!(broker.leaves_seen(), vec![joined_subscription(1)]);
    }

    /// A run the caller stops on purpose returns `Ok(())` even when a slot's
    /// failure is already posted: the biased select polls the cancel first, so a
    /// cancel and a ready failure at one poll end the run with the stop, never
    /// with the failure. The broker fires the caller's token while refusing the
    /// last re-JOIN (the 17th), whose error the budget reports as the run's
    /// exhausted cause; the slot ends and posts that failure in the same poll of
    /// its task, so the cancel and the failure are both ready at the select's
    /// next poll.
    #[tokio::test(start_paused = true)]
    async fn cancel_wins_over_a_ready_slot_failure_in_one_poll() {
        let cancel = CancellationToken::new();
        let broker = Arc::new(RunBlockingBroker::with_cancel_at_join(
            every_rejoin_join_refused,
            no_seek_failure,
            StreamShape::Ends,
            17,
            cancel.clone(),
        ));
        let ready = ConsumerBuilder::new(broker.clone())
            .security_context(identified_context())
            .client_agent("orders-worker/1.4.0")
            .topics([ginst(ORDERS_TOPIC)])
            .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
            .handler(NoopHandler);

        let result = tokio::time::timeout(RUN_BOUND, ready.run_blocking(cancel))
            .await
            .expect("the run ends within the bound");

        let Ok(()) = result else {
            panic!("expected the cancelled run to end cleanly, got {result:?}");
        };
        assert_eq!(broker.join_count(), 17);
        assert_eq!(broker.leaves_seen(), vec![joined_subscription(1)]);
    }

    /// The batch form's `run_blocking` (the `ConsumerBatchReady<BrokerOnly, _>`
    /// impl): the same pin as `cancel_wins_over_a_ready_slot_failure_in_one_poll`
    /// on the single-event impl - D24 states the same body in all three
    /// `run_blocking` impls. A run the caller stops on purpose returns `Ok(())`
    /// even when a slot's failure is already posted: the biased select polls the
    /// cancel first, so a cancel and a ready failure at one poll end the run with
    /// the stop, never with the failure. The broker fires the caller's token
    /// while refusing the last re-JOIN (the 17th), whose error the budget
    /// reports as the run's exhausted cause; the slot ends and posts that
    /// failure in the same poll of its task, so the cancel and the failure are
    /// both ready at the select's next poll.
    #[tokio::test(start_paused = true)]
    async fn batch_run_blocking_cancel_wins_over_a_ready_slot_failure_in_one_poll() {
        let cancel = CancellationToken::new();
        let broker = Arc::new(RunBlockingBroker::with_cancel_at_join(
            every_rejoin_join_refused,
            no_seek_failure,
            StreamShape::Ends,
            17,
            cancel.clone(),
        ));
        let ready = ConsumerBuilder::new(broker.clone())
            .security_context(identified_context())
            .client_agent("orders-worker/1.4.0")
            .topics([ginst(ORDERS_TOPIC)])
            .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
            .batch_handler(NoopBatchHandler);

        let result = tokio::time::timeout(RUN_BOUND, ready.run_blocking(cancel))
            .await
            .expect("the run ends within the bound");

        let Ok(()) = result else {
            panic!("expected the cancelled run to end cleanly, got {result:?}");
        };
        assert_eq!(broker.join_count(), 17);
        assert_eq!(broker.leaves_seen(), vec![joined_subscription(1)]);
    }

    /// A slot task whose handler panicked ends without an error and without a
    /// cancel; `run_blocking` reports that as `Internal` and does not propagate
    /// the panic.
    #[tokio::test(start_paused = true)]
    async fn run_blocking_reports_a_slot_task_that_panicked_without_an_error() {
        let broker = Arc::new(RunBlockingBroker::with(
            no_join_error,
            no_seek_failure,
            StreamShape::OneEvent,
        ));
        let ready = ConsumerBuilder::new(broker.clone())
            .security_context(identified_context())
            .client_agent("orders-worker/1.4.0")
            .topics([ginst(ORDERS_TOPIC)])
            .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
            .handler(PanickingHandler);
        let cancel = CancellationToken::new();

        let result = tokio::time::timeout(RUN_BOUND, ready.run_blocking(cancel))
            .await
            .expect("the run ends within the bound");

        let Err(EventBrokerError::Internal(detail)) = result else {
            panic!("expected Internal, got {result:?}");
        };
        assert_eq!(
            detail,
            "a consumer slot task ended without an error or a cancel"
        );
    }

    /// With two slots and one panicked, the failure mailbox keeps a live sender,
    /// so nothing is returned until the caller cancels: `Ok(())`.
    #[tokio::test(start_paused = true)]
    async fn run_blocking_waits_for_the_caller_when_one_of_two_slots_panics() {
        let broker = Arc::new(RunBlockingBroker::with(
            no_join_error,
            no_seek_failure,
            StreamShape::OneEvent,
        ));
        let ready = ConsumerBuilder::new(broker.clone())
            .security_context(identified_context())
            .client_agent("orders-worker/1.4.0")
            .topics([ginst(ORDERS_TOPIC)])
            .parallelism(2)
            .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
            .handler(PanickingHandler);
        let cancel = CancellationToken::new();
        tokio::spawn({
            let cancel = cancel.clone();
            async move {
                tokio::time::sleep(Duration::from_secs(1)).await;
                cancel.cancel();
            }
        });

        let result = tokio::time::timeout(RUN_BOUND, ready.run_blocking(cancel))
            .await
            .expect("the run ends within the bound");

        let Ok(()) = result else {
            panic!("expected the cancelled run to end cleanly, got {result:?}");
        };
        assert_eq!(broker.join_count(), 2);
        assert_eq!(broker.leaves_seen(), vec![joined_subscription(2)]);
    }

    /// A SEEK that fails on every attempt spends the budget: the exhausted error
    /// names the failed SEEK as its cause.
    #[tokio::test(start_paused = true)]
    async fn run_blocking_names_a_failed_seek_as_the_exhausted_cause() {
        let broker = Arc::new(RunBlockingBroker::with(
            no_join_error,
            every_seek_fails,
            StreamShape::Pending,
        ));
        let ready = ConsumerBuilder::new(broker.clone())
            .security_context(identified_context())
            .client_agent("orders-worker/1.4.0")
            .topics([ginst(ORDERS_TOPIC)])
            .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
            .handler(NoopHandler);
        let cancel = CancellationToken::new();

        let result = tokio::time::timeout(RUN_BOUND, ready.run_blocking(cancel))
            .await
            .expect("the run ends within the bound");

        let Err(EventBrokerError::SubscriptionRecoveryExhausted {
            attempts,
            detail,
            last_error,
        }) = result
        else {
            panic!("expected SubscriptionRecoveryExhausted, got {result:?}");
        };
        assert_eq!(
            (attempts, detail.as_str()),
            (17, "max re-JOIN attempts exceeded")
        );
        let Some(error) = last_error else {
            panic!("expected the failed SEEK as the last error, got None");
        };
        let EventBrokerError::Transport(text) = *error else {
            panic!("expected the failed SEEK as the last error, got {error:?}");
        };
        assert_eq!(text, "injected");
        assert_eq!(broker.join_count(), 17);
    }

    /// A stream open that fails on every attempt spends the budget: the exhausted
    /// error names the failed open as its cause.
    #[tokio::test(start_paused = true)]
    async fn run_blocking_names_a_failed_stream_open_as_the_exhausted_cause() {
        let broker = Arc::new(RunBlockingBroker::with(
            no_join_error,
            no_seek_failure,
            StreamShape::Ends,
        ));
        let ready = ConsumerBuilder::new(broker.clone())
            .security_context(identified_context())
            .client_agent("orders-worker/1.4.0")
            .topics([ginst(ORDERS_TOPIC)])
            .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
            .handler(NoopHandler);
        let cancel = CancellationToken::new();

        let result = tokio::time::timeout(RUN_BOUND, ready.run_blocking(cancel))
            .await
            .expect("the run ends within the bound");

        let Err(EventBrokerError::SubscriptionRecoveryExhausted {
            attempts,
            detail,
            last_error,
        }) = result
        else {
            panic!("expected SubscriptionRecoveryExhausted, got {result:?}");
        };
        assert_eq!(
            (attempts, detail.as_str()),
            (17, "max re-JOIN attempts exceeded")
        );
        let Some(error) = last_error else {
            panic!("expected the failed open as the last error, got None");
        };
        let EventBrokerError::Transport(text) = *error else {
            panic!("expected the failed open as the last error, got {error:?}");
        };
        assert_eq!(text, "stream ended before its first frame");
        assert_eq!(broker.join_count(), 17);
    }
}
