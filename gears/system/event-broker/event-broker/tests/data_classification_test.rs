//! Data classes (`x-cf-data-classification`) of event types, from the producer to a consumer that
//! shows the event to people. The real types registry admits and resolves the types. The broker
//! transports personal data as it is; the consumer hides it. In-process: real services, `SQLite`
//! gear database, memory backend.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use async_trait::async_trait;
use event_broker::test_support::EventBrokerHarness;
use event_broker_sdk::gts::{EventV1, EventV1Traits, TopicV1};
use event_broker_sdk::models::EventTypeQuery;
use event_broker_sdk::{
    Ack, ConsumerBuilder, ConsumerError, ConsumerGroupRef, Delivery, DirectProducer, EventHandler,
    EventPayload, Fallback, HandlerOutcome, InMemoryOffsetManager, OwnershipFilter,
    SubscriptionInterest,
};
use gts::{GtsId, GtsIdPattern, GtsInstanceId, GtsSchema, GtsTypeId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use toolkit_data_classification::{
    DataClass, Exposed, Pii, PiiString, SchemaClassification, classify,
};
use toolkit_gts::{gts_id, gts_type_schema};
use toolkit_security::PlatformSecurityContext;
use types_registry::testing::TestRegistry;
use types_registry_sdk::{
    EntityField, FieldSelection, PlatformTypesRegistryApiExt, Projection, PublisherContext,
    ReadOptions,
};
use uuid::Uuid;

const TOPIC: &str = gts_id!("cf.core.events.topic.v1~cf.core.classify.people.v1");
const SUBJECT_TYPE: &str = gts_id!("cf.core.classify.person.v1~");

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Contact {
    pub city: String,
    pub email: Exposed<PiiString>,
}

#[gts_type_schema(
    dir_path = "schemas",
    base = EventV1,
    type_id = gts_id!("cf.core.events.event.v1~cf.core.classify.invited.v1~"),
    description = "A person was invited.",
    properties = "team,contact,birth_year,answer",
    traits = EventV1Traits::builder()
        .with_topic(TOPIC)
        .with_allowed_subject_types([SUBJECT_TYPE])
        .build(),
)]
#[derive(Debug)]
pub struct InvitedV1 {
    pub team: String,
    pub contact: Contact,
    pub birth_year: Exposed<Pii<u16>>,
    #[schemars(transform = classify::opaque(&["/client_ip"]))]
    pub answer: Value,
}

/// The producer forgot `Exposed` for a text.
#[gts_type_schema(
    dir_path = "schemas",
    base = EventV1,
    type_id = gts_id!("cf.core.events.event.v1~cf.core.classify.called.v1~"),
    description = "A person was called.",
    properties = "phone",
    traits = EventV1Traits::builder()
        .with_topic(TOPIC)
        .with_allowed_subject_types([SUBJECT_TYPE])
        .build(),
)]
#[derive(Debug)]
pub struct CalledV1 {
    pub phone: PiiString,
}

/// The producer forgot `Exposed` for a number.
#[gts_type_schema(
    dir_path = "schemas",
    base = EventV1,
    type_id = gts_id!("cf.core.events.event.v1~cf.core.classify.born.v1~"),
    description = "A person was born.",
    properties = "birth_year",
    traits = EventV1Traits::builder()
        .with_topic(TOPIC)
        .with_allowed_subject_types([SUBJECT_TYPE])
        .build(),
)]
#[derive(Debug)]
pub struct BornV1 {
    pub birth_year: Pii<u16>,
}

/// The broker over a real registry that has admitted the topic and both event types.
async fn broker() -> (TestRegistry, EventBrokerHarness) {
    let registry = TestRegistry::new(&[TopicV1::TYPE_ID, EventV1::<()>::TYPE_ID])
        .await
        .unwrap();
    let publisher = PublisherContext {
        name: "classification-test".to_owned(),
        version: "1.0.0".parse().unwrap(),
    };
    let documents = [
        (TOPIC, json!({ "id": TOPIC, "description": "People" })),
        (InvitedV1::TYPE_ID, InvitedV1::gts_schema_with_refs()),
        (CalledV1::TYPE_ID, CalledV1::gts_schema_with_refs()),
        (BornV1::TYPE_ID, BornV1::gts_schema_with_refs()),
    ]
    .map(|(id, document)| (GtsId::try_new(id).unwrap(), document));
    registry.publish(publisher, &documents).await.unwrap();
    let harness = EventBrokerHarness::builder()
        .with_types_registry_client(registry.platform(), &[(TOPIC, 1)])
        .build()
        .await;
    (registry, harness)
}

async fn producer(harness: &EventBrokerHarness) -> DirectProducer {
    DirectProducer::builder()
        .broker(harness.broker())
        .security_context(harness.security_context().clone())
        .source("classification-test")
        .topics([TOPIC])
        .event_type_patterns(["gts.cf.core.events.event.v1~cf.core.classify.*"])
        .build()
        .await
        .unwrap()
}

fn event<P: EventPayload>(harness: &EventBrokerHarness, payload: P) -> EventV1<P> {
    EventV1::builder(payload)
        .subject_tenant(harness.security_context().subject_tenant_id())
        .subject(Uuid::from_u128(7).to_string())
        .subject_type_of(GtsTypeId::try_new(SUBJECT_TYPE).unwrap())
        .build()
        .unwrap()
}

struct Forward(mpsc::UnboundedSender<EventV1>);

#[async_trait]
impl EventHandler<Value> for Forward {
    async fn handle(
        &self,
        event: EventV1,
        _delivery: &Delivery,
    ) -> Result<HandlerOutcome, ConsumerError> {
        self.0.send(event).unwrap();
        Ok(HandlerOutcome::Success)
    }
}

/// Publishes the payload and returns the event that a consumer gets.
async fn deliver<P: EventPayload>(harness: &EventBrokerHarness, payload: P) -> EventV1 {
    let (sender, mut received) = mpsc::unbounded_channel();
    let consumer = ConsumerBuilder::new(harness.broker())
        .group(ConsumerGroupRef::auto_anonymous("classification"))
        .subject_tenant(harness.security_context().subject_tenant_id())
        .ownership_filter(OwnershipFilter::EntireTenant)
        .security_context(harness.security_context().clone())
        .subscription_interests([SubscriptionInterest::builder()
            .topic(GtsInstanceId::try_new(TOPIC).unwrap())
            .types([GtsIdPattern::try_new(P::TYPE_ID).unwrap()])
            .build()
            .unwrap()])
        .offset_manager(InMemoryOffsetManager::new(Fallback::Earliest))
        .handler(Forward(sender))
        .start()
        .await
        .unwrap();
    producer(harness)
        .await
        .publish(event(harness, payload), Ack::Accepted)
        .await
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(10), received.recv())
        .await
        .expect("the event is delivered")
        .unwrap();
    consumer.stop().await.unwrap();
    event
}

fn invited() -> InvitedV1 {
    InvitedV1 {
        team: "support".to_owned(),
        contact: Contact {
            city: "Berlin".to_owned(),
            email: "maria@example.com".into(),
        },
        birth_year: 1990.into(),
        answer: json!({ "status": 250, "client_ip": "10.0.0.1" }),
    }
}

/// What a reader without rights gets.
fn shown(classification: &SchemaClassification, root: &str, data: &Value) -> Value {
    let mut data = data.clone();
    classification
        .redact(root, &mut data, DataClass::Public, &Value::Null)
        .unwrap();
    data
}

#[tokio::test]
async fn a_consumer_gets_personal_data_and_can_hide_it() {
    let (registry, harness) = broker().await;

    let event = deliver(&harness, invited()).await;

    let data = event.data().unwrap();
    assert_eq!(
        *data,
        json!({
            "team": "support",
            "contact": { "city": "Berlin", "email": "maria@example.com" },
            "birth_year": 1990,
            "answer": { "status": 250, "client_ip": "10.0.0.1" }
        })
    );
    // In a typed event, the fields hide themselves whose type does it. A mark only
    // changes the schema: the address in `answer` is visible here. To log all of the
    // event, hide it with the schema, as below.
    let typed = event.decode::<InvitedV1>().unwrap().into_data().unwrap();
    assert_eq!(typed.contact.email.expose(), "maria@example.com");
    let log = format!("{typed:?}");
    assert!(!log.contains("maria") && !log.contains("1990"), "{log}");
    assert!(log.contains("10.0.0.1"), "{log}");

    let expected = json!({
        "team": "support",
        "contact": { "city": "Berlin", "email": null },
        "birth_year": null,
        "answer": { "status": 250, "client_ip": null }
    });

    // The classes come from the registry ...
    let options = ReadOptions {
        projection: Projection::Select(FieldSelection::with(&[EntityField::ResolvedSchema])),
        ..ReadOptions::default()
    };
    let id = GtsTypeId::try_new(InvitedV1::TYPE_ID).unwrap();
    let resolved = registry
        .platform()
        .get_type_schema(&PlatformSecurityContext::outbound_marker(), &id, options)
        .await
        .unwrap()
        .resolved_schema
        .unwrap();
    let classification = SchemaClassification::new(resolved);
    let inspection = classification.inspect("");
    assert_eq!(inspection.issues, []);
    assert_eq!(inspection.strictest, DataClass::Pii);
    assert_eq!(shown(&classification, "/data", data), expected);

    // ... or from the event type of the broker, whose schema describes only `data`.
    let page = harness
        .broker()
        .list_event_types(harness.security_context(), EventTypeQuery::new().id(id))
        .await
        .unwrap();
    let classification = SchemaClassification::new(page.items[0].data_schema.clone());
    assert_eq!(classification.inspect("").issues, []);
    assert_eq!(shown(&classification, "", data), expected);
}

/// The broker cannot see that the text `[REDACTED]` is no phone number. A typed consumer
/// refuses it, so nobody takes it for the value.
#[tokio::test]
async fn an_event_with_a_hidden_text_is_delivered_but_a_typed_consumer_refuses_it() {
    let (_registry, harness) = broker().await;
    let called = CalledV1 {
        phone: "+49 30 1".into(),
    };

    let event = deliver(&harness, called).await;

    assert_eq!(event.data(), Some(&json!({ "phone": "[REDACTED]" })));
    event.decode::<CalledV1>().unwrap_err();
}

/// `[REDACTED]` is not a number, so the producer gets an error before the value is lost.
#[tokio::test]
async fn an_event_with_a_hidden_number_is_refused() {
    let (_registry, harness) = broker().await;
    let producer = producer(&harness).await;
    let born = BornV1 {
        birth_year: 1990.into(),
    };

    let error = producer
        .publish(event(&harness, born), Ack::Accepted)
        .await
        .unwrap_err();

    let error = format!("{error} {error:?}");
    assert!(error.contains("/birth_year"), "{error}");
    assert!(!error.contains("1990"), "{error}");
}
