//! Publishing task events to the Event Broker.
//!
//! An event is written to the broker's outbox in the transaction that
//! writes it to the task history, so an event is published exactly when its
//! change is committed. The outbox delivers it to the broker afterwards, in
//! the order of the task.
//!
//! Publishing is off unless `event_producer.enabled` is set. The engine then
//! needs the Event Broker in the process, and refuses to change a task until
//! the producer is bound: an event that cannot be written is never dropped
//! in silence.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use event_broker_sdk::{
    EventBrokerApi, EventBrokerError, EventV1, GtsTypeId, OutboxProducer, OutboxProducerHandle,
    OutboxRegistration, OutboxSetup, ProducerMode,
};
use toolkit_db::secure::DBRunner;
use toolkit_gts::gts_id;
use toolkit_security::SecurityContext;
use uuid::Uuid;

use crate::config::EventProducerConfig;
use crate::domain::clock::Clock;
use crate::domain::events::EventRecord;
use crate::domain::publication::{Published, Suppression, published};

/// Prefix of the outbox tables of the engine.
pub const OUTBOX_TABLE_PREFIX: &str = "te_outbox";
/// How the engine names itself as the source of an event.
pub const SOURCE: &str = "task-engine";
/// Every event type of the engine.
const EVENT_TYPES: &str = gts_id!("cf.core.events.event.v1~cf.core.tasks.*");
/// The type of the subject the engine publishes as. An `AuthZ` policy can
/// key on it to tell the engine's producer from tenant traffic.
const PRODUCER_SUBJECT_TYPE: &str = "task-engine.system";
/// Tasks whose queue is remembered. The memory is emptied when it is full;
/// a task that is not in it is read from its history.
const REMEMBERED_TASKS: usize = 50_000;

/// An event that could not be handed to the outbox.
#[derive(Debug, thiserror::Error)]
pub enum PublishError {
    /// Publishing is enabled and the producer is not bound yet.
    #[error("event publishing is enabled and the producer is not ready yet")]
    NotReady,
    /// The outbox or the database refused the event.
    #[error("the event could not be written to the outbox: {0}")]
    Outbox(#[source] Box<EventBrokerError>),
}

/// Where the history sends its events (to the broker, or nowhere), and
/// the clock that numbers them.
#[derive(Clone, Default)]
pub struct Events {
    publisher: Option<Arc<Publisher>>,
    /// The clock of the engine; without one, the clock of the node.
    clock: Option<Arc<Clock>>,
}

impl std::fmt::Debug for Events {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Events")
            .field(
                &self
                    .publisher
                    .as_ref()
                    .map(|publisher| publisher.is_bound()),
            )
            .finish()
    }
}

impl Events {
    /// Events stay in the task history only.
    #[must_use]
    pub const fn none() -> Self {
        Self {
            publisher: None,
            clock: None,
        }
    }

    /// Events are published through `publisher`.
    #[must_use]
    pub const fn to(publisher: Arc<Publisher>) -> Self {
        Self {
            publisher: Some(publisher),
            clock: None,
        }
    }

    /// The same, with the identifiers of the events taken from `clock`:
    /// the clock all nodes agree on, so that the events of one task keep
    /// their order when different nodes write them.
    #[must_use]
    pub fn with_clock(mut self, clock: Arc<Clock>) -> Self {
        self.clock = Some(clock);
        self
    }

    /// The identifier of a new event, or of another row of a task that
    /// is listed in the order of its identifiers.
    #[must_use]
    pub fn next_id(&self) -> Uuid {
        self.clock
            .as_ref()
            .map_or_else(crate::domain::ids::next_v7, |clock| clock.next_id())
    }

    /// The publisher, if events are published.
    #[must_use]
    pub const fn publisher(&self) -> Option<&Arc<Publisher>> {
        self.publisher.as_ref()
    }
}

/// Writes task events to the broker's outbox.
#[derive(Default)]
pub struct Publisher {
    producer: OnceLock<OutboxProducer>,
    suppression: Suppression,
    queues: Mutex<HashMap<Uuid, Arc<str>>>,
}

impl Publisher {
    /// A publisher whose producer is bound later, by [`Publisher::bind`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// A publisher that keeps the event types of `suppression` from the
    /// broker.
    #[must_use]
    pub fn suppressing(suppression: Suppression) -> Self {
        Self {
            suppression,
            ..Self::default()
        }
    }

    /// Whether the producer is bound.
    #[must_use]
    pub fn is_bound(&self) -> bool {
        self.producer.get().is_some()
    }

    /// The queue of a task, if it is remembered.
    #[must_use]
    pub fn queue_of(&self, task_id: Uuid) -> Option<Arc<str>> {
        let queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        queues.get(&task_id).cloned()
    }

    /// Remembers the queue of a task.
    pub fn remember(&self, task_id: Uuid, queue: &str) {
        let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        if queues.len() >= REMEMBERED_TASKS {
            queues.clear();
        }
        queues.insert(task_id, Arc::from(queue));
    }

    /// Forgets a task that ended.
    pub fn forget(&self, task_id: Uuid) {
        let mut queues = self.queues.lock().unwrap_or_else(PoisonError::into_inner);
        queues.remove(&task_id);
    }

    /// Registers the engine as a producer of the task events topic and
    /// starts the outbox that delivers them. The handle stops the outbox.
    ///
    /// # Errors
    ///
    /// Returns an error when the broker refuses the registration, an event
    /// type or the topic is not known to it, the outbox cannot start, or the
    /// producer is bound already.
    pub async fn bind(
        &self,
        broker: Arc<dyn EventBrokerApi>,
        db: toolkit_db::Db,
        config: &EventProducerConfig,
    ) -> anyhow::Result<OutboxProducerHandle> {
        let actor = SecurityContext::builder()
            .subject_id(config.producer_subject_id)
            .subject_type(PRODUCER_SUBJECT_TYPE)
            .subject_tenant_id(config.producer_tenant_id)
            .build()
            .map_err(|e| anyhow::anyhow!("task-engine: the producer's identity: {e}"))?;
        let setup = OutboxSetup::builder()
            .broker(broker)
            .db(db.clone())
            .security_context(actor)
            .source(SOURCE)
            // No version: the stored registration is compared with this text.
            .client_agent(SOURCE)
            .registration(OutboxRegistration::managed(ProducerMode::Monotonic, SOURCE))
            .topics([config.topic.as_str()])
            .event_type_patterns([EVENT_TYPES])
            .queue(
                config.outbox_queue.as_str(),
                toolkit_db::outbox::Partitions::of(config.partitions),
            )
            .build()
            .await?;
        // The schemas are resolved now, so no transaction of a task waits
        // for the registry.
        setup.prepare_all_event_types().await?;
        let handle = setup
            .start(toolkit_db::outbox::Outbox::builder(db).table_prefix(OUTBOX_TABLE_PREFIX)?)
            .await?;
        self.producer
            .set(handle.producer().clone())
            .map_err(|_| anyhow::anyhow!("task-engine: the event producer is bound already"))?;
        Ok(handle)
    }

    /// Writes the published form of `event` to the outbox, on the connection
    /// of the transaction that wrote the event. An event type that is not
    /// published writes nothing.
    ///
    /// An event its own schema refuses is counted, logged and left out: the
    /// change of the task is not undone for it.
    ///
    /// # Errors
    ///
    /// [`PublishError::NotReady`] before the producer is bound;
    /// [`PublishError::Outbox`] when the outbox or the database fails. The
    /// caller rolls its transaction back.
    pub async fn enqueue<C: DBRunner>(
        &self,
        conn: &C,
        event: &EventRecord,
        queue: Option<&str>,
    ) -> Result<(), PublishError> {
        let Some(form) = published(event, queue) else {
            return Ok(());
        };
        if self.suppression.suppresses(event.event_type) {
            crate::telemetry::event_suppressed();
            return Ok(());
        }
        let producer = self.producer.get().ok_or(PublishError::NotReady)?;
        let type_id = form.type_id.clone();
        let outcome = match envelope(event, form) {
            Ok(envelope) => producer.enqueue(conn, envelope).await,
            Err(error) => Err(error),
        };
        match outcome {
            // The transaction that holds the event wakes the outbox when it
            // commits.
            Ok(wake) => {
                drop(wake);
                crate::telemetry::event_published(true);
                Ok(())
            }
            Err(
                error @ (EventBrokerError::EventDataInvalid { .. }
                | EventBrokerError::InvalidEventField { .. }
                | EventBrokerError::InvalidTextField { .. }),
            ) => {
                tracing::warn!(
                    event_id = %event.id,
                    event_type = %type_id,
                    %error,
                    "a task event does not fit its schema and is not published"
                );
                crate::telemetry::event_published(false);
                Ok(())
            }
            Err(error) => Err(PublishError::Outbox(Box::new(error))),
        }
    }
}

/// The broker's envelope of an event. Its identifier is the identifier of
/// the history event, so a consumer can drop a duplicate.
fn envelope(
    event: &EventRecord,
    form: Published,
) -> Result<EventV1<serde_json::Value>, EventBrokerError> {
    let nanos = event.at.unix_timestamp_nanos();
    let seconds = i64::try_from(nanos.div_euclid(1_000_000_000)).unwrap_or_default();
    let fraction = u32::try_from(nanos.rem_euclid(1_000_000_000)).unwrap_or_default();
    let mut builder = EventV1::builder_for(GtsTypeId::new(&form.type_id), form.data)
        .id(event.id)
        .subject_tenant(event.tenant_id)
        .subject(form.subject)
        .subject_type_of(GtsTypeId::new(form.subject_type));
    if let Some(at) = chrono::DateTime::from_timestamp(seconds, fraction) {
        builder = builder.occurred_at(at);
    }
    builder.build()
}

#[cfg(test)]
#[path = "publisher_tests.rs"]
mod publisher_tests;
