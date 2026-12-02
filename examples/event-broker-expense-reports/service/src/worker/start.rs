//! The worker's wiring once every tenant signed in: one consumer group, one
//! outbox queue and one consumer per tenant identity, on one outbox.

use std::sync::Arc;

use event_broker_sdk::consumer::ConsumerHandle;
use event_broker_sdk::{
    ConsumerBuilder, ConsumerGroupId, ConsumerGroupRef, EventBrokerError, Fallback, GtsIdPattern,
    GtsInstanceId, LocalDbOffsetManager, OutboxProducer, OutboxRegistration, OutboxSetup,
    OwnershipFilter, ProducerMode, TxUndecodable, gts_id,
};
use toolkit_db::outbox::{Outbox, OutboxHandle, Partitions};
use toolkit_db::{DBProvider, Db};
use uuid::Uuid;

use event_broker_expense_reports_events::{
    ReportCompleted, ReportReady, ReportRequested, ReportRequestedV1,
};

use super::group::{WorkerGroup, WorkerGroupError};
use super::handler::{ReportRequestHandler, SkipUndecodable};
use super::{ReplicaId, WorkerIdentity};

/// The client agent of the worker's broker calls and consumer groups, and the
/// `source` of its events.
pub(super) const WORKER_AGENT: &str = "reports-worker";

/// The outbox partitions of each tenant's queue: one, since every result of a
/// tenant has the same partition key, the tenant.
const QUEUE_PARTITIONS: Partitions = Partitions::of(1);

/// Starts the worker's consumers and producers for its signed-in tenants.
#[derive(Debug)]
pub struct WorkerStart {
    db: Db,
    replica: ReplicaId,
}

impl WorkerStart {
    /// A start-up that stores everything in `db` and names itself `replica`.
    #[must_use]
    pub fn new(db: Db, replica: ReplicaId) -> Self {
        Self { db, replica }
    }

    /// For each identity, in order: its consumer group, then its producer,
    /// whose event types it prepares; then one outbox holding every
    /// tenant's queue; then one consumer per tenant. Each broker call runs as
    /// that tenant's identity. What started before a failure is stopped
    /// again, consumers first, then the outbox.
    ///
    /// # Errors
    ///
    /// [`WorkerWiringError`] naming the step and, but for the outbox, the
    /// tenant that failed.
    pub async fn start(
        &self,
        identities: &[WorkerIdentity],
    ) -> Result<RunningWorker, WorkerWiringError> {
        let mut groups = Vec::with_capacity(identities.len());
        for identity in identities {
            let group = WorkerGroup::of(identity, &self.db)
                .get_or_create()
                .await
                .map_err(|source| WorkerWiringError::Group {
                    tenant: identity.tenant_id,
                    source: Box::new(source),
                })?;
            groups.push(group);
        }
        let mut setups = Vec::with_capacity(identities.len());
        for identity in identities {
            setups.push(self.producer_setup(identity).await?);
        }
        let mut builder = Outbox::builder(self.db.clone());
        let mut binders = Vec::with_capacity(setups.len());
        for setup in setups {
            let (queue, binder) = setup.register(builder);
            builder = queue.done();
            binders.push(binder);
        }
        let outbox = builder
            .start()
            .await
            .map_err(|source| WorkerWiringError::Outbox(Box::new(source.into())))?;
        let mut running = RunningWorker {
            consumers: Vec::with_capacity(identities.len()),
            outbox,
        };
        for ((identity, group), binder) in identities.iter().zip(groups).zip(binders) {
            match self
                .consumer(identity, group, binder.bind(&running.outbox))
                .await
            {
                Ok(consumer) => running.consumers.push(consumer),
                Err(source) => {
                    running.stop().await;
                    return Err(WorkerWiringError::Consumer {
                        tenant: identity.tenant_id,
                        source: Box::new(source),
                    });
                }
            }
        }
        Ok(running)
    }

    /// The tenant's outbox producer: queue `report-results-<tenant>`,
    /// registration key `reports-<tenant>`, the ready and completed types
    /// prepared at the broker.
    async fn producer_setup(
        &self,
        identity: &WorkerIdentity,
    ) -> Result<OutboxSetup, WorkerWiringError> {
        let types = [ReportReady::EVENT_TYPE_ID, ReportCompleted::EVENT_TYPE_ID];
        let setup = OutboxSetup::builder()
            .broker(Arc::clone(&identity.broker))
            .db(self.db.clone())
            .security_context(identity.context.clone())
            .source(WORKER_AGENT)
            .client_agent(WORKER_AGENT)
            .registration(OutboxRegistration::managed(
                ProducerMode::Chained,
                format!("reports-{}", identity.tenant_id),
            ))
            .topics([Self::topic().to_string()])
            .event_type_patterns(types)
            .queue(
                format!("report-results-{}", identity.tenant_id),
                QUEUE_PARTITIONS,
            )
            .build()
            .await
            .map_err(|source| WorkerWiringError::Producer {
                tenant: identity.tenant_id,
                source: Box::new(source),
            })?;
        tracing::info!(
            tenant = %identity.tenant_id,
            types = %types.join(", "),
            replica = %self.replica,
            "event types prepared"
        );
        Ok(setup)
    }

    /// The tenant's consumer: every request of the tenant, in its stored
    /// group, resuming from the offsets stored in the reports database.
    async fn consumer(
        &self,
        identity: &WorkerIdentity,
        group: ConsumerGroupId,
        outbox: OutboxProducer,
    ) -> Result<ConsumerHandle, EventBrokerError> {
        let requested = GtsIdPattern::try_new(ReportRequested::EVENT_TYPE_ID).map_err(|error| {
            EventBrokerError::InvalidConsumerOptions {
                detail: format!("the requested type is no GTS pattern: {error}"),
            }
        })?;
        let db = DBProvider::new(self.db.clone());
        let skip = SkipUndecodable::new(db.clone());
        let handler =
            ReportRequestHandler::new(db, identity.tenant_id, outbox, self.replica.clone());
        ConsumerBuilder::new(Arc::clone(&identity.broker))
            .group(ConsumerGroupRef::existing(group))
            .security_context(identity.context.clone())
            .client_agent(WORKER_AGENT)
            .topics([Self::topic()])
            .event_type_patterns([requested])
            .subject_tenant(identity.tenant_id)
            .ownership_filter(OwnershipFilter::EntireTenant)
            .offset_manager(LocalDbOffsetManager::new(
                self.db.clone(),
                Fallback::Earliest,
            ))
            .default_handler(skip.clone())
            .route()
            .topic(Self::topic())
            .event::<ReportRequestedV1>(TxUndecodable::Fallback(Arc::new(skip)))
            .handler(handler)
            .start()
            .await
    }

    /// The example's topic.
    fn topic() -> GtsInstanceId {
        GtsInstanceId::new(
            gts_id!("cf.core.events.topic.v1~"),
            "fabrikam.finance.reports.events.v1",
        )
    }
}

/// The worker's running consumers and their outbox.
pub struct RunningWorker {
    consumers: Vec<ConsumerHandle>,
    outbox: OutboxHandle,
}

impl std::fmt::Debug for RunningWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunningWorker")
            .field("consumers", &self.consumers.len())
            .finish_non_exhaustive()
    }
}

impl RunningWorker {
    /// Stops every consumer, then the outbox.
    pub async fn stop(self) {
        for consumer in self.consumers {
            // `ConsumerHandle::stop` returns no error.
            consumer.stop().await.ok();
        }
        self.outbox.stop().await;
    }
}

/// The step of the worker's start-up that failed.
#[derive(Debug, thiserror::Error)]
pub enum WorkerWiringError {
    #[error("the consumer group of tenant {tenant} was not found or created: {source}")]
    Group {
        tenant: Uuid,
        #[source]
        source: Box<WorkerGroupError>,
    },
    #[error("the producer of tenant {tenant} did not start: {source}")]
    Producer {
        tenant: Uuid,
        #[source]
        source: Box<EventBrokerError>,
    },
    #[error("the worker's outbox did not start: {0}")]
    Outbox(#[source] Box<EventBrokerError>),
    #[error("the consumer of tenant {tenant} did not start: {source}")]
    Consumer {
        tenant: Uuid,
        #[source]
        source: Box<EventBrokerError>,
    },
}
