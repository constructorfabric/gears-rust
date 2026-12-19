//! `LeasedMessageHandler` draining the ingest outbox. Leases one row ->
//! decodes its `IngestPayload` (event, topic, partition-key value; the backend
//! picks the partition) -> resolves the topic's backend -> `Backend::append`s
//! the event under the fence keyed by `(outbox identity, message partition)`
//! with the message's seq. Delivery learns of the new head through the
//! backend's own watch (`infra::loader::heads`), not from here.
//!
//! The backend is always called outside any transaction;
//! `LeasedMessageHandler::handle`'s signature, with no DB handle, makes that
//! structural.
//!
//! Nothing an ingest outbox holds is dead-lettered (feature 0007 §4.1): a
//! backend error, a payload that does not decode, a topic the registry does
//! not hold and a topic lookup that cannot be read are all retried, so a
//! message that keeps failing stalls its outbox partition visibly - in
//! `infra::metrics` and the log - instead of being lost. A retry of a message
//! the backend already stored is answered `Duplicate` by the fence and
//! acknowledged.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use event_broker_sdk::backend::{AppendRequest, Appended, Fence, FenceSeq, Flush, KeyedEvent};
use toolkit_db::outbox::{LeasedMessageHandler, MessageResult, OutboxMessage, WorkerTuning};
use toolkit_gts::GtsInstanceId;
use tracing::{error, warn};

use crate::domain::backend::{BackendResolver, to_sdk_event};
use crate::domain::model::Topic;
use crate::domain::outbox::{IngestPayload, OutboxId, fence_key};
use crate::domain::specification::SpecificationManager;
use crate::infra::metrics::{IngestMetrics, NO_BACKEND, RetryCause};

/// How often a processor looks at an ingest partition nobody woke it for.
///
/// A publish wakes only the processor of its own instance. When another
/// instance holds the partition's lease, that processor ends its pass with
/// nothing, and the holder reads again only after a full batch. An event
/// enqueued meanwhile would wait for the next publish to the partition, or for
/// the outbox's default of 10 minutes.
///
/// A minute bounds that wait, but does not remove it: a synchronous publish
/// on the instance without the lease can still wait its whole hold and be
/// answered 202, and its event is stored up to a minute later.
///
/// The timer ticks on its own schedule, and a tick also ends a retry pause
/// (until toolkit-db stops that). An interval no shorter than the longest
/// pause, a minute, cuts a pause by at most one interval; a shorter one would
/// retry a failing backend at the interval. The cost is one short pass per
/// idle partition, interval and instance.
const IDLE_INTERVAL: Duration = Duration::from_mins(1);

/// The processor tuning of the ingest outbox: the default, without its pause
/// between batches, and with [`IDLE_INTERVAL`].
///
/// Events of one key share an outbox partition, and one processor drains a
/// partition. The default tuning takes 10 messages at least 100 ms apart, which
/// caps a key at 100 events a second on any backend.
///
/// The batch stays small because a pass is acknowledged as a whole: a
/// synchronous publish is released only after the rest of its batch is
/// appended, and a batch a slow backend cannot finish within the lease has its
/// last append interrupted and retried.
#[must_use]
pub fn processor_tuning() -> WorkerTuning {
    WorkerTuning::processor_default()
        .min_interval(Duration::from_millis(1))
        .active_interval(Duration::from_millis(20))
        .ramp_step(Duration::from_millis(2))
        .idle_interval(IDLE_INTERVAL)
}

pub struct IngestOutboxHandler {
    spec_manager: Arc<dyn SpecificationManager>,
    backend_resolver: Arc<dyn BackendResolver>,
    /// This outbox's identity: the high half of every fence key it appends under.
    outbox: OutboxId,
    metrics: Arc<IngestMetrics>,
}

impl IngestOutboxHandler {
    #[must_use]
    pub fn new(
        spec_manager: Arc<dyn SpecificationManager>,
        backend_resolver: Arc<dyn BackendResolver>,
        outbox: OutboxId,
        metrics: Arc<IngestMetrics>,
    ) -> Self {
        Self {
            spec_manager,
            backend_resolver,
            outbox,
            metrics,
        }
    }

    /// Appends the message's event; on failure, the backend label and the cause
    /// of the retry. A synchronous row is appended with [`Flush::Sync`] so its
    /// event is immediately readable once the publish is answered `201` (feature
    /// 0007 §4.1, AC-2, S2); an async row stays [`Flush::Async`]. The waiting
    /// publish is released through the row's outbox trace, which the ack counts
    /// down - not from here.
    async fn append(&self, msg: &OutboxMessage) -> Result<(), (String, RetryCause)> {
        let payload = decode(msg)?;
        let topic = self.topic(&payload.topic).await?;

        let backend = self.backend_resolver.resolve(&topic);
        let events = [KeyedEvent {
            key: payload.key,
            event: to_sdk_event(&payload.event),
        }];
        let request = AppendRequest {
            fence: Fence {
                key: fence_key(self.outbox, msg.partition_id),
                seq: FenceSeq::new(msg.seq),
            },
            topic: &topic.id,
            events: &events,
            // A `Prefer: wait=N` publish is answered `201` only once its events
            // are stored and readable, so a sync row is flushed synchronously;
            // an async row keeps the cheaper async flush. `Flush` governs only
            // position visibility, never durability: `Ok(Appended)` survives a
            // crash whichever flush was asked (feature 0007 §2.2 "Durable
            // first").
            flush: if payload.stored_wait {
                Flush::Sync
            } else {
                Flush::Async
            },
        };
        match backend.append(&request).await {
            // `Heads` and `Accepted`: stored; `Duplicate`: stored by an earlier
            // attempt of this message.
            Ok(Appended::Heads(_) | Appended::Accepted | Appended::Duplicate) => Ok(()),
            Err(e) => {
                warn!(
                    topic = %topic.id,
                    partition_id = msg.partition_id,
                    seq = msg.seq,
                    error = %e,
                    "ingest outbox append failed - will retry"
                );
                Err((
                    topic.settings.backend().value().to_string(),
                    RetryCause::Append(e),
                ))
            }
        }
    }

    /// The payload's topic. A lookup that cannot be read and a topic the
    /// registry does not hold are retried under causes of their own: the first
    /// heals by itself, the second is the operator's to resolve.
    async fn topic(&self, id: &GtsInstanceId) -> Result<Topic, (String, RetryCause)> {
        match self.spec_manager.get_topic(id).await {
            Ok(Some(topic)) => Ok(topic),
            Ok(None) => {
                error!(topic = %id, "ingest outbox payload references a topic that is not registered - will retry");
                Err((NO_BACKEND.to_owned(), RetryCause::UnregisteredTopic))
            }
            Err(err) => {
                warn!(topic = %id, error = %err, "ingest outbox topic lookup failed - will retry");
                Err((NO_BACKEND.to_owned(), RetryCause::SpecificationUnavailable))
            }
        }
    }
}

fn decode(msg: &OutboxMessage) -> Result<IngestPayload, (String, RetryCause)> {
    serde_json::from_slice::<IngestPayload>(&msg.payload).map_err(|e| {
        error!(
            partition_id = msg.partition_id,
            seq = msg.seq,
            payload_len = msg.payload.len(),
            "ingest outbox payload does not decode - will retry: {e}"
        );
        (NO_BACKEND.to_owned(), RetryCause::UndecodablePayload)
    })
}

#[async_trait]
impl LeasedMessageHandler for IngestOutboxHandler {
    #[tracing::instrument(name = "worker", skip_all, fields(worker = "ingest_outbox"))]
    async fn handle(&self, msg: &OutboxMessage) -> MessageResult {
        self.metrics.handling(msg.partition_id, msg.created_at);
        match self.append(msg).await {
            Ok(()) => {
                self.metrics.handled(msg.partition_id);
                // A synchronous publish waiting on this row's trace is released
                // by the outbox ack counting the trace down, not from here.
                MessageResult::Ok
            }
            Err((backend, cause)) => {
                self.metrics.retried(msg.partition_id, &backend, &cause);
                MessageResult::Retry
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use chrono::{DateTime, Utc};
    use event_broker_sdk::Sequence;
    use event_broker_sdk::api::Position;
    use event_broker_sdk::backend::{
        AppendRequest, Appended, Backend, BackendError, Dedup, Flush, LogClaim, LogId,
        Provisioning, Replacing, Retention, TopicPartition, TopicSpec, Wait, Watch,
    };
    use event_broker_sdk::models::{PartitionRange, TopicSegment};
    use memory_event_broker_plugin::MemoryBackend;
    use opentelemetry::metrics::MeterProvider;
    use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData};
    use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use event_broker_sdk::backend::Partition;

    use super::*;
    use crate::domain::model::{Event, Meta};
    use crate::domain::outbox::{INGEST_PAYLOAD_TYPE, INGEST_QUEUE_NAME};
    use crate::infra::metrics::SCOPE;
    use crate::infra::specification::TypesRegistrySpecificationManager;
    use crate::test_support::SingleBackendResolver;
    use crate::test_support::gear_db::ScratchSqlite;
    use crate::test_support::type_registry::registry_holding;

    const TOPIC_ID: &str =
        toolkit_gts::gts_id!("cf.core.events.topic.v1~example.eb.ingestoutbox.topic.v1");
    /// The Registry Reference the tests hand the backend for `TOPIC_ID`.
    const TOPIC_REFERENCE: Uuid = Uuid::from_u128(0x7091);
    const OUTBOX: OutboxId = OutboxId::new(0x0123_4567_89ab_cdef);
    const RETRIES: &str = "evbk_ingest_append_retries_total";
    const OLDEST_AGE: &str = "evbk_ingest_outbox_oldest_age_seconds";

    /// When every test message was enqueued.
    fn created_at() -> DateTime<Utc> {
        "2026-10-29T12:00:00Z".parse().unwrap()
    }

    /// The clock the metrics read: 90 s after [`created_at`].
    fn now() -> DateTime<Utc> {
        "2026-10-29T12:01:30Z".parse().unwrap()
    }

    /// One data point: its labels, sorted by key, and its value.
    type Point = (Vec<(String, String)>, f64);

    /// The handler's metrics, read back from an in-memory exporter.
    struct Recorder {
        provider: SdkMeterProvider,
        exporter: InMemoryMetricExporter,
    }

    impl Recorder {
        fn new() -> (Self, Arc<IngestMetrics>) {
            let exporter = InMemoryMetricExporter::default();
            let provider = SdkMeterProvider::builder()
                .with_reader(PeriodicReader::builder(exporter.clone()).build())
                .build();
            let metrics = IngestMetrics::new(&provider.meter(SCOPE), INGEST_QUEUE_NAME, now);
            (Self { provider, exporter }, Arc::new(metrics))
        }

        /// Every data point of `name` as its labels and value, sorted.
        fn points(&self, name: &str) -> Vec<Point> {
            self.provider.force_flush().unwrap();
            let exported = self.exporter.get_finished_metrics().unwrap();
            let Some(latest) = exported.last() else {
                return Vec::new();
            };
            let mut points = Vec::new();
            for metric in latest
                .scope_metrics()
                .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
            {
                if metric.name() != name {
                    continue;
                }
                match metric.data() {
                    AggregatedMetrics::U64(MetricData::Sum(sum)) => {
                        for point in sum.data_points() {
                            #[allow(clippy::cast_precision_loss)]
                            points.push((labels(point.attributes()), point.value() as f64));
                        }
                    }
                    AggregatedMetrics::F64(MetricData::Gauge(gauge)) => {
                        for point in gauge.data_points() {
                            points.push((labels(point.attributes()), point.value()));
                        }
                    }
                    other => panic!("{name} has an unexpected shape: {other:?}"),
                }
            }
            points.sort_by(|a, b| a.0.cmp(&b.0));
            points
        }
    }

    fn labels<'a>(
        attributes: impl Iterator<Item = &'a opentelemetry::KeyValue>,
    ) -> Vec<(String, String)> {
        let mut labels: Vec<(String, String)> = attributes
            .map(|kv| (kv.key.to_string(), kv.value.to_string()))
            .collect();
        labels.sort();
        labels
    }

    fn label(key: &str, value: &str) -> (String, String) {
        (key.to_owned(), value.to_owned())
    }

    /// A fresh `SQLite` gear database, and a DSN that reaches the same file.
    async fn test_db() -> ScratchSqlite {
        ScratchSqlite::open("cf-eb-ingestoutbox-test").await
    }

    fn topic() -> toolkit_gts::GtsInstanceId {
        toolkit_gts::GtsInstanceId::try_new(TOPIC_ID).unwrap()
    }

    /// The handler over a registered topic, and its gear database;
    /// `provisioned` decides whether the backend holds the topic's log.
    async fn test_handler(
        provisioned: bool,
    ) -> (IngestOutboxHandler, MemoryBackend, Recorder, ScratchSqlite) {
        let scratch = test_db().await;
        let db = Arc::clone(scratch.db());
        let client: Arc<dyn types_registry_sdk::PlatformTypesRegistryApi> = registry_holding(
            &[serde_json::json!({
                "id": TOPIC_ID,
                "description": "a topic this test drains the outbox into",
            })],
            &[],
        );
        crate::infra::specification::bulk_load(
            &client,
            &db,
            &crate::test_support::StaticTypesRegistry::empty_config(),
        )
        .await
        .expect("bulk_load");
        let spec_manager: Arc<dyn SpecificationManager> =
            Arc::new(TypesRegistrySpecificationManager::new(Arc::clone(&db)));
        let backend = MemoryBackend::new();
        if provisioned {
            backend
                .provision(
                    &TopicSpec {
                        topic: topic(),
                        uuid: TOPIC_REFERENCE,
                        partitions: 1,
                        retention: Retention::default(),
                    },
                    &LogClaim {
                        replacing: Replacing::Nothing,
                        new: LogId::from_uuid(Uuid::from_u128(1)),
                    },
                )
                .await
                .expect("provision");
        }
        let resolver = Arc::new(SingleBackendResolver::new(Arc::new(backend.clone())));
        let (recorder, metrics) = Recorder::new();
        (
            IngestOutboxHandler::new(spec_manager, resolver, OUTBOX, metrics),
            backend,
            recorder,
            scratch,
        )
    }

    fn test_event(sequence: i64) -> Event {
        Event {
            id: Uuid::new_v4(),
            r#type: gts::GtsTypeId::try_new(toolkit_gts::gts_id!(
                "cf.core.events.event.v1~example.eb.ingestoutbox.event.v1~"
            ))
            .expect("valid GTS type id"),
            topic: topic(),
            subject_tenant: Uuid::new_v4(),
            source: "test".to_owned(),
            subject: "subject".to_owned(),
            subject_type: gts::GtsTypeId::new(toolkit_gts::gts_id!(
                "example.eb.ingestoutbox.subject.v1~"
            )),
            subject_owner: None,
            occurred_at: chrono::Utc::now(),
            trace_parent: None,
            data: serde_json::json!({"k": "v"}),
            meta: Some(Meta {
                version: 1,
                producer_id: Uuid::new_v4(),
                previous: Some(0),
                sequence,
            }),
            ingest: None,
            partition: None,
            sequence: None,
            sequence_time: None,
        }
    }

    fn test_message(event: &Event) -> OutboxMessage {
        outbox_message(event, 1, false)
    }

    /// An outbox row carrying `event` under `seq`, with its payload's
    /// `stored_wait` set (a `Prefer: wait` publish) or not.
    fn outbox_message(event: &Event, seq: i64, stored_wait: bool) -> OutboxMessage {
        OutboxMessage {
            partition_id: 0,
            seq,
            payload: serde_json::to_vec(&IngestPayload {
                topic: event.topic.clone(),
                key: "key".to_owned(),
                event: event.clone(),
                stored_wait,
            })
            .expect("serialize payload"),
            payload_type: INGEST_PAYLOAD_TYPE.to_owned(),
            created_at: created_at(),
            attempts: 0,
        }
    }

    /// A redelivery of the exact same outbox row - a crash between `append`
    /// succeeding and the row being marked done - carries the same fence, so
    /// the backend answers `Duplicate`, the row is acknowledged, and the event
    /// is stored once.
    #[tokio::test]
    async fn redelivery_after_append_is_a_duplicate() {
        let (handler, backend, recorder, _scratch) = test_handler(true).await;
        let event = test_event(1);
        let msg = test_message(&event);

        assert!(matches!(handler.handle(&msg).await, MessageResult::Ok));
        assert!(matches!(handler.handle(&msg).await, MessageResult::Ok));

        let stored = backend
            .read(
                &TopicPartition::new(topic(), Partition::new(0)),
                Sequence::NONE,
                100,
                Wait::No,
            )
            .await
            .expect("read must succeed");
        let stored: Vec<_> = stored
            .iter()
            .map(|e| (e.id, e.partition, e.sequence))
            .collect();
        assert_eq!(
            stored,
            vec![(event.id, Some(0_u32), Some(Sequence::assigned(1)))]
        );
        assert_eq!(recorder.points(RETRIES), vec![]);
        assert_eq!(
            recorder.points(OLDEST_AGE),
            vec![(
                vec![label("outbox", "default"), label("partition", "0")],
                0.0
            )]
        );
    }

    /// Not provisioned yet: retried, counted against the topic's backend, and
    /// the message's age reported while it waits.
    #[tokio::test]
    async fn a_topic_not_provisioned_is_retried() {
        let (handler, _backend, recorder, _scratch) = test_handler(false).await;
        let result = handler.handle(&test_message(&test_event(1))).await;
        assert!(matches!(result, MessageResult::Retry), "{result:?}");
        assert_eq!(
            recorder.points(RETRIES),
            vec![(
                vec![
                    label("backend", "main"),
                    label("error", "not_provisioned"),
                    label("outbox", "default"),
                    label("partition", "0"),
                ],
                1.0
            )]
        );
        assert_eq!(
            recorder.points(OLDEST_AGE),
            vec![(
                vec![label("outbox", "default"), label("partition", "0")],
                90.0
            )]
        );
    }

    /// A payload that does not decode is never dead-lettered: it stalls its
    /// outbox partition, visibly.
    #[tokio::test]
    async fn malformed_payload_is_retried() {
        let (handler, _backend, recorder, _scratch) = test_handler(true).await;
        let msg = OutboxMessage {
            partition_id: 0,
            seq: 1,
            payload: b"not json".to_vec(),
            payload_type: INGEST_PAYLOAD_TYPE.to_owned(),
            created_at: created_at(),
            attempts: 0,
        };
        let result = handler.handle(&msg).await;
        assert!(matches!(result, MessageResult::Retry), "{result:?}");
        assert_eq!(
            recorder.points(RETRIES),
            vec![(
                vec![
                    label("backend", "none"),
                    label("error", "undecodable_payload"),
                    label("outbox", "default"),
                    label("partition", "0"),
                ],
                1.0
            )]
        );
        assert_eq!(
            recorder.points(OLDEST_AGE),
            vec![(
                vec![label("outbox", "default"), label("partition", "0")],
                90.0
            )]
        );
    }

    /// A topic the registry does not hold is retried too: a deregistered topic
    /// is the operator's call.
    #[tokio::test]
    async fn unregistered_topic_is_retried() {
        let (handler, _backend, recorder, _scratch) = test_handler(true).await;
        let mut event = test_event(1);
        event.topic = toolkit_gts::GtsInstanceId::try_new(toolkit_gts::gts_id!(
            "cf.core.events.topic.v1~example.eb.ingestoutbox.unregistered.v1"
        ))
        .unwrap();
        let result = handler.handle(&test_message(&event)).await;
        assert!(matches!(result, MessageResult::Retry), "{result:?}");
        assert_eq!(
            recorder.points(RETRIES),
            vec![(
                vec![
                    label("backend", "none"),
                    label("error", "unregistered_topic"),
                    label("outbox", "default"),
                    label("partition", "0"),
                ],
                1.0
            )]
        );
        assert_eq!(
            recorder.points(OLDEST_AGE),
            vec![(
                vec![label("outbox", "default"), label("partition", "0")],
                90.0
            )]
        );
    }

    /// A [`Backend`] that records the [`Flush`] of every append and otherwise
    /// delegates to an inner backend, so a test can pin that a traced
    /// (synchronous) row is appended [`Flush::Sync`] and an untraced row
    /// [`Flush::Async`].
    struct RecordingBackend {
        inner: Arc<dyn Backend>,
        flushes: Arc<Mutex<Vec<Flush>>>,
    }

    #[async_trait]
    impl Backend for RecordingBackend {
        async fn provision(
            &self,
            topic: &TopicSpec,
            claim: &LogClaim,
        ) -> Result<Provisioning, BackendError> {
            self.inner.provision(topic, claim).await
        }

        async fn append(&self, request: &AppendRequest<'_>) -> Result<Appended, BackendError> {
            self.flushes.lock().unwrap().push(request.flush);
            self.inner.append(request).await
        }

        fn dedup(&self) -> Dedup {
            self.inner.dedup()
        }

        fn max_events_per_append(&self) -> usize {
            self.inner.max_events_per_append()
        }

        async fn read(
            &self,
            at: &TopicPartition,
            offset: Sequence,
            max_events: usize,
            wait: Wait,
        ) -> Result<Vec<event_broker_sdk::models::Event>, BackendError> {
            self.inner.read(at, offset, max_events, wait).await
        }

        async fn resolve(
            &self,
            at: &TopicPartition,
            position: Position,
        ) -> Result<Sequence, BackendError> {
            self.inner.resolve(at, position).await
        }

        fn watch(&self) -> Watch<'_> {
            self.inner.watch()
        }

        async fn query(
            &self,
            at: &TopicPartition,
            range: PartitionRange,
        ) -> Result<Vec<TopicSegment>, BackendError> {
            self.inner.query(at, range).await
        }

        async fn start(&self) -> Result<(), BackendError> {
            self.inner.start().await
        }

        async fn stop(&self, deadline: CancellationToken) {
            self.inner.stop(deadline).await;
        }
    }

    /// A handler whose backend records every append's [`Flush`], over a
    /// provisioned memory backend, plus the shared record it appends to and
    /// its gear database.
    async fn recording_handler() -> (IngestOutboxHandler, Arc<Mutex<Vec<Flush>>>, ScratchSqlite) {
        let scratch = test_db().await;
        let db = Arc::clone(scratch.db());
        let client: Arc<dyn types_registry_sdk::PlatformTypesRegistryApi> = registry_holding(
            &[serde_json::json!({
                "id": TOPIC_ID,
                "description": "a topic this test drains the outbox into",
            })],
            &[],
        );
        crate::infra::specification::bulk_load(
            &client,
            &db,
            &crate::test_support::StaticTypesRegistry::empty_config(),
        )
        .await
        .expect("bulk_load");
        let spec_manager: Arc<dyn SpecificationManager> =
            Arc::new(TypesRegistrySpecificationManager::new(Arc::clone(&db)));
        let memory = MemoryBackend::new();
        memory
            .provision(
                &TopicSpec {
                    topic: topic(),
                    uuid: TOPIC_REFERENCE,
                    partitions: 1,
                    retention: Retention::default(),
                },
                &LogClaim {
                    replacing: Replacing::Nothing,
                    new: LogId::from_uuid(Uuid::from_u128(1)),
                },
            )
            .await
            .expect("provision");
        let flushes = Arc::new(Mutex::new(Vec::new()));
        let recording = RecordingBackend {
            inner: Arc::new(memory),
            flushes: Arc::clone(&flushes),
        };
        let resolver = Arc::new(SingleBackendResolver::new(Arc::new(recording)));
        let (_recorder, metrics) = Recorder::new();
        (
            IngestOutboxHandler::new(spec_manager, resolver, OUTBOX, metrics),
            flushes,
            scratch,
        )
    }

    /// The handler's choice of [`Flush`] is driven by the payload's
    /// `stored_wait`: a traced (`Prefer: wait`) row is appended [`Flush::Sync`]
    /// so its `201` is immediately readable (feature 0007 §4.1, AC-2, S2); an
    /// untraced row keeps the cheaper [`Flush::Async`]. This pins that mapping -
    /// flipping either arm fails here even though the outcome (`Ok`) is
    /// unchanged.
    #[tokio::test]
    async fn a_traced_row_is_appended_flush_sync_and_an_untraced_row_flush_async() {
        let (handler, flushes, _scratch) = recording_handler().await;

        // Two distinct fences (seq 1 and 2) so both are genuine appends, not a
        // duplicate of the other.
        let traced = outbox_message(&test_event(1), 1, true);
        let untraced = outbox_message(&test_event(2), 2, false);

        assert!(matches!(handler.handle(&traced).await, MessageResult::Ok));
        assert!(matches!(handler.handle(&untraced).await, MessageResult::Ok));

        assert_eq!(
            *flushes.lock().unwrap(),
            vec![Flush::Sync, Flush::Async],
            "a traced row is Flush::Sync, an untraced row Flush::Async"
        );
    }

    /// A topic lookup that cannot be read is retried under a cause of its own,
    /// so an operator can tell a database fault from a deregistered topic.
    #[tokio::test]
    async fn an_outbox_append_during_a_spec_cache_fault_retries_as_specification_unavailable() {
        let (handler, _backend, recorder, scratch) = test_handler(true).await;
        let dsn = scratch.dsn().to_owned();
        crate::test_support::tables::drop_table(&dsn, "event_broker_spec_cache").await;

        let result = handler.handle(&test_message(&test_event(1))).await;
        assert!(matches!(result, MessageResult::Retry), "{result:?}");
        assert_eq!(
            recorder.points(RETRIES),
            vec![(
                vec![
                    label("backend", "none"),
                    label("error", "specification_unavailable"),
                    label("outbox", "default"),
                    label("partition", "0"),
                ],
                1.0
            )]
        );
        assert_eq!(
            recorder.points(OLDEST_AGE),
            vec![(
                vec![label("outbox", "default"), label("partition", "0")],
                90.0
            )]
        );
    }

    /// Reports each message it is handed.
    struct ReportingHandler(tokio::sync::mpsc::UnboundedSender<i64>);

    #[async_trait]
    impl LeasedMessageHandler for ReportingHandler {
        async fn handle(&self, msg: &OutboxMessage) -> MessageResult {
            self.0.send(msg.seq).unwrap();
            MessageResult::Ok
        }
    }

    /// An idle tick also ends a retry pause, so the interval is no shorter
    /// than the longest pause: a pause is then cut by at most one interval.
    #[test]
    fn the_idle_interval_is_no_shorter_than_the_longest_retry_pause() {
        let tuning = processor_tuning();
        assert!(tuning.idle_interval >= tuning.retry_max);
    }

    /// Another instance holds the partition's lease, as a row in the database
    /// says, while this instance enqueues an event. The publish wakes this
    /// instance's processor, which finds the lease held and goes idle. Once
    /// the lease is released, with nothing to wake the processor again,
    /// returns the sequence it drains within `window`, if any.
    async fn drained_after_a_held_lease(idle: Duration, window: Duration) -> Option<i64> {
        use sea_orm::ConnectionTrait;
        use toolkit_db::outbox::{Outbox, Partitions, Record};

        let scratch = test_db().await;
        let lease = sea_orm::Database::connect(scratch.dsn())
            .await
            .expect("connect");
        let processors = format!("{}_processor", crate::domain::outbox::OUTBOX_TABLE_PREFIX);
        let (reported, mut handled) = tokio::sync::mpsc::unbounded_channel();
        let instance = Outbox::builder(scratch.db().db())
            .table_prefix(crate::domain::outbox::OUTBOX_TABLE_PREFIX)
            .expect("the default group's prefix is valid")
            .processor_tuning(processor_tuning().idle_interval(idle))
            .queue(INGEST_QUEUE_NAME, Partitions::of(1))
            .leased(ReportingHandler(reported))
            .start()
            .await
            .expect("outbox start");

        lease
            .execute_unprepared(&format!(
                "UPDATE {processors} SET locked_by = 'another-instance', \
                 locked_until = datetime('now', '+1 hour')"
            ))
            .await
            .expect("hold the lease");
        let conn = scratch.db().conn().expect("connection");
        let record = Record::to(INGEST_QUEUE_NAME, 0)
            .payload(b"{}".to_vec(), INGEST_PAYLOAD_TYPE)
            .build()
            .expect("record");
        instance
            .outbox()
            .enqueue(&conn, record)
            .await
            .expect("enqueue")
            .fire();
        let held = tokio::time::timeout(Duration::from_secs(1), handled.recv()).await;
        assert!(held.is_err(), "the held lease keeps the event back");
        lease
            .execute_unprepared(&format!(
                "UPDATE {processors} SET locked_by = NULL, locked_until = NULL"
            ))
            .await
            .expect("release the lease");

        let drained = tokio::time::timeout(window, handled.recv())
            .await
            .ok()
            .flatten();
        instance.stop().await;
        drained
    }

    /// The idle interval drains an event that a publish woke this instance
    /// for while another instance held the lease. The interval is shortened so
    /// the test does not wait a minute.
    #[tokio::test]
    async fn an_event_enqueued_while_another_instance_holds_the_lease_is_drained() {
        let idle = Duration::from_secs(1);
        assert_eq!(
            drained_after_a_held_lease(idle, idle * 4).await,
            Some(1),
            "the event is stranded"
        );
    }

    /// The control of the test above: with an idle interval too long to fire,
    /// nothing drains the event. If the publish's own wake-up came after the
    /// release, this test would fail, so the test above cannot pass for that
    /// reason.
    #[tokio::test]
    async fn without_the_idle_interval_the_event_stays_stranded() {
        assert_eq!(
            drained_after_a_held_lease(Duration::from_hours(1), Duration::from_secs(4)).await,
            None,
            "only the idle interval may drain the event"
        );
    }
}
