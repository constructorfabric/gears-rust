//! @cpt-dod:cpt-cf-bss-products-dod-events-in-outbox-tx:p1
//! @cpt-dod:cpt-cf-bss-products-dod-outbox-same-tx:p1
//! Typed event enqueueing on the caller's transaction runner. An enqueue wakes the outbox's
//! sequencer only after the transaction commits (P-D-221): the writer enqueues through the
//! transaction's [`TxOutbox`], and [`transaction`] fires what the committed attempt enqueued.
use crate::infra::broker::{EventSink, SinkArm, outbox_partition};
use std::{
    borrow::Cow,
    sync::{Arc, Mutex, PoisonError},
};
use toolkit_db::{Db, DbTx, HasRetrySource, TxConfig, outbox::Wake, secure::DBRunner};

pub const OUTBOX_TABLE_PREFIX: &str = "bss_products_outbox";
pub const QUEUE_NAME: &str = "bss_products_events";
pub const PARTITIONS: u16 = 8;

/// The event sink as one transaction sees it (P-D-221, twin of pricing D-455): the arm the sink had
/// when the transaction began, for every attempt of it (P-D-288). An event enqueued
/// through it leaves its outbox [`Wake`] here instead of waking the sequencer at once: a sequencer
/// woken before the commit finds nothing committed, and the row then waits for the cold
/// reconciler. Whoever opens the transaction settles the handle when the transaction ends:
/// [`fire`](Self::fire) once it has committed, [`discard`](Self::discard) when it rolls back.
/// [`transaction`] does both, and every door that enqueues runs in it; an approval subject holds
/// the attempt's handle, so the events its apply enqueues leave the engine with it. Clones share
/// one handle.
#[derive(Clone)]
pub struct TxOutbox {
    arm: Arc<SinkArm>,
    wake: Arc<Mutex<Wake>>,
}
impl TxOutbox {
    /// A handle over `sink` that holds no wake yet.
    #[must_use]
    pub fn new(sink: &EventSink) -> Self {
        Self {
            arm: sink.arm(),
            wake: Arc::new(Mutex::new(Wake::empty())),
        }
    }
    fn add(&self, wake: Wake) {
        *self.wake.lock().unwrap_or_else(PoisonError::into_inner) += wake;
    }
    fn take(&self) -> Wake {
        std::mem::replace(
            &mut *self.wake.lock().unwrap_or_else(PoisonError::into_inner),
            Wake::empty(),
        )
    }
    /// Wake the sequencers for every event enqueued through this handle. Call it only once the
    /// transaction has committed.
    pub fn fire(&self) {
        self.take().fire();
    }
    /// Drop every enqueued event's wake unfired: the transaction rolled back, and its rows with
    /// it, so there is nothing to wake a sequencer for.
    pub fn discard(&self) {
        self.take().discard();
    }
}

/// Run `work` in `db`'s retrying transaction with a [`TxOutbox`] over `sink`, and wake the
/// outbox's sequencers for what it enqueued only once it has committed (P-D-221). An attempt that
/// the retry repeats has rolled back, so the next attempt first discards its wakes; a transaction
/// that fails discards the rest. This is the toolkit's `outbox::in_transaction` contract on the
/// retrying transaction the gear's doors run in.
/// # Errors
/// The transaction's error after its retries, as [`Db::transaction`] answers it.
pub async fn transaction<T, E, F>(
    db: &Db,
    sink: &EventSink,
    config: TxConfig,
    work: F,
) -> Result<T, E>
where
    E: HasRetrySource + Send + 'static,
    T: Send + 'static,
    F: for<'a, 'b> AsyncFnOnce(&'a DbTx<'b>, TxOutbox) -> Result<T, E> + Copy + Send,
{
    // A borrowed handle keeps the attempt body `Copy`; `work` moves in by value, so it need not
    // be `Sync`. The handle holds the sink's arm as the transaction began, for every attempt.
    let outbox = &TxOutbox::new(sink);
    // Boxed once here, as the legacy runner boxed each attempt: the inline transaction future
    // carries the whole door body and trips `clippy::large_futures` at every caller.
    let result = Box::pin(db.transaction(config.with_retry(), async move |tx| {
        outbox.discard();
        work(tx, outbox.clone()).await
    }))
    .await;
    if result.is_ok() {
        outbox.fire();
    } else {
        outbox.discard();
    }
    result
}

/// The queue's processor while no broker producer is bound: it answers `Retry` to every message, so
/// nothing leaves the queue and nothing is reported delivered. The waiting rows show in the
/// outbox's own gauges, `toolkit.outbox.pending` and `toolkit.outbox.oldest_pending_age` of the
/// queue [`QUEUE_NAME`] (P-D-288).
pub struct PendingBrokerProducer;

#[async_trait::async_trait]
impl toolkit_db::outbox::LeasedMessageHandler for PendingBrokerProducer {
    async fn handle(
        &self,
        msg: &toolkit_db::outbox::OutboxMessage,
    ) -> toolkit_db::outbox::MessageResult {
        tracing::debug!(
            queue = QUEUE_NAME,
            payload_type = %msg.payload_type,
            "bss-products: no broker producer is bound; holding the message in the queue"
        );
        toolkit_db::outbox::MessageResult::Retry
    }
}

/// Ambient W3C trace context, if present.
#[must_use]
pub fn traceparent() -> Option<String> {
    use tracing_opentelemetry::OpenTelemetrySpanExt as _;

    let context = tracing::Span::current().context();
    let span = opentelemetry::trace::TraceContextExt::span(&context);
    let span_context = span.span_context();
    (span_context.trace_id() != opentelemetry::trace::TraceId::INVALID).then(|| {
        format!(
            "00-{}-{}-{:02x}",
            span_context.trace_id(),
            span_context.span_id(),
            span_context.trace_flags().to_u8()
        )
    })
}

/// Serialization or durable enqueue failure.
#[derive(Debug, thiserror::Error)]
pub enum EventsError {
    #[error("event serialization: {0}")]
    Serialize(String),
    #[error("broker producer: {0}")]
    Producer(#[source] event_broker_sdk::EventBrokerError),
    #[error("event database: {0}")]
    Db(#[source] sea_orm::DbErr),
    #[error("interim outbox: {0}")]
    Outbox(#[source] toolkit_db::outbox::OutboxError),
}

/// The per-event envelope values a products event carries beside its `data`. `Serialize` writes
/// that `data` into the interim envelope.
pub(crate) trait BrokerEvent: event_broker_sdk::EventPayload + serde::Serialize {
    /// The subject entity identifier.
    fn subject(&self) -> Cow<'_, str>;
    /// The tenant the event belongs to.
    fn tenant_id(&self) -> Option<uuid::Uuid> {
        None
    }
    /// The W3C trace context the event is produced under.
    fn trace_parent(&self) -> Option<Cow<'_, str>> {
        None
    }
}

/// Write a typed event about a `subject_type` entity through the bound broker producer or the
/// interim outbox. Its wake stays with `outbox` until the transaction ends (P-D-221).
/// # Errors
/// Returns serialization or enqueue failures; the caller must roll back its transaction.
pub(crate) async fn enqueue_typed<E: BrokerEvent>(
    outbox: &TxOutbox,
    runner: &(impl DBRunner + Sync),
    event: E,
    subject_type: &str,
) -> Result<(), EventsError> {
    // Neither arm fires its `Wake`: the transaction is still open, and a
    // sequencer woken now would find nothing committed. `outbox` keeps it for
    // the transaction's end.
    match &*outbox.arm {
        // The SDK's OutboxProducer::enqueue keeps a database error as the source
        // of EventBrokerError::Outbox; From<EventBrokerError> below recovers it.
        SinkArm::Broker(producer) => {
            let subject = event.subject().into_owned();
            let tenant_id = event.tenant_id();
            let trace_parent = event.trace_parent().map(Cow::into_owned);
            let mut builder = event_broker_sdk::EventV1::builder(event)
                .subject(subject)
                .subject_type_of(event_broker_sdk::GtsTypeId::new(subject_type));
            if let Some(tenant_id) = tenant_id {
                builder = builder.subject_tenant(tenant_id);
            }
            if let Some(trace_parent) = trace_parent {
                builder = builder.trace_parent(trace_parent);
            }
            producer
                .enqueue(runner, builder.build()?)
                .await
                .map(|wake| outbox.add(wake))
                .map_err(EventsError::from)
        }
        SinkArm::Interim(queue) => {
            // The SDK constructor is crate-private and only OutboxProducer::enqueue builds
            // the envelope, which needs a prepared broker/schema cache. Persist its v1 wire
            // format here.
            // Stateless backlog needs no producer registration; the SDK's processor, once
            // bound, honors the mode in each envelope and publishes this durable event id.
            let envelope = serde_json::json!({
                "version": 1,
                "event_id": uuid::Uuid::now_v7(),
                "type": E::TYPE_ID,
                "topic": crate::infra::broker::TOPIC,
                "subject_tenant": event.tenant_id(),
                "source": crate::infra::broker::SOURCE,
                "subject": event.subject(),
                "subject_type": subject_type,
                "occurred_at": time::OffsetDateTime::now_utc().format(&time::format_description::well_known::Rfc3339).map_err(|e| EventsError::Serialize(e.to_string()))?,
                "trace_parent": event.trace_parent(),
                "data": serde_json::to_value(&event).map_err(|e| EventsError::Serialize(e.to_string()))?,
                "producer_mode": "stateless",
                "diagnostic_metadata": {"sdk_client_agent": crate::infra::broker::SOURCE}
            });
            let payload =
                serde_json::to_vec(&envelope).map_err(|e| EventsError::Serialize(e.to_string()))?;
            let partition = event
                .tenant_id()
                .map_or(0, |tenant| outbox_partition(tenant, u32::from(PARTITIONS)));
            let record = toolkit_db::outbox::Record::to(QUEUE_NAME, partition)
                .payload(
                    payload,
                    "application/vnd.constructorfabric.event-broker.producer-outbox+json;version=1",
                )
                .build()?;
            queue
                .enqueue(runner, record)
                .await
                .map(|wake| outbox.add(wake))
                .map_err(EventsError::from)
        }
    }
}

impl From<toolkit_db::outbox::OutboxError> for EventsError {
    fn from(error: toolkit_db::outbox::OutboxError) -> Self {
        match error {
            toolkit_db::outbox::OutboxError::Database(source) => Self::Db(source),
            other => Self::Outbox(other),
        }
    }
}
// `ApprovalError::Store` is the engine's string, and that string is the internal detail.
#[allow(unknown_lints, de1302_error_from_to_string)]
impl From<EventsError> for bss_approval::ApprovalError {
    fn from(error: EventsError) -> Self {
        match error {
            EventsError::Db(source) => Self::Db(source),
            other => Self::Store(other.to_string()),
        }
    }
}

impl From<event_broker_sdk::EventBrokerError> for EventsError {
    fn from(error: event_broker_sdk::EventBrokerError) -> Self {
        // Recover any typed source the SDK exposes, such as the database
        // error its outbox enqueue keeps as the source of `Outbox`.
        let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(&error);
        while let Some(error) = cause {
            if let Some(db) = error.downcast_ref::<sea_orm::DbErr>() {
                return Self::Db(db.clone());
            }
            // SDK offset-manager and outbox errors store their source in an Arc.
            // Walking Arc::source directly would skip the wrapped error itself.
            cause = error
                .downcast_ref::<std::sync::Arc<dyn std::error::Error + Send + Sync>>()
                .map_or_else(|| error.source(), |shared| Some(shared.as_ref()));
        }
        Self::Producer(error)
    }
}
