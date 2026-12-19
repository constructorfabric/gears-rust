//! The worker's wiring once every tenant signed in: one consumer group, one
//! outbox queue and one supervised consumer per tenant identity, on one
//! outbox.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use event_broker_sdk::consumer::ConsumerHandle;
use event_broker_sdk::{
    ConsumerBuilder, ConsumerGroupId, ConsumerGroupRef, EventBrokerError, Fallback, GtsIdPattern,
    GtsInstanceId, LocalDbOffsetManager, OutboxProducer, OutboxRegistration, OutboxSetup,
    OwnershipFilter, ProducerMode, TxUndecodable, gts_id,
};
use tokio_util::sync::CancellationToken;
use toolkit_db::outbox::{Outbox, OutboxHandle, Partitions, WorkerTuning};
use toolkit_db::{DBProvider, Db};
use toolkit_taskward::TaskSet;
use uuid::Uuid;

use reports_sdk::{ReportCompleted, ReportReady, ReportRequested, ReportRequestedV1};

use super::group::{WorkerGroup, WorkerGroupError};
use super::handler::{ReportRequestHandler, SkipUndecodable};
use super::supervisor::{ConsumerSupervisor, HeldConsumer, TenantConsumerStart};
use super::{ReplicaId, TenantWatch, WorkerIdentity, WorkerReadiness};

/// The client agent of the worker's broker calls and consumer groups, and the
/// `source` of its events.
pub(super) const WORKER_AGENT: &str = "reports-worker";

/// The outbox partitions of each tenant's queue: one, since every result of a
/// tenant has the same partition key, the tenant.
const QUEUE_PARTITIONS: Partitions = Partitions::of(1);

/// How often the worker's results processor wakes on a partition with no new
/// result: the safety net of its results outbox, not a latency target. A
/// result enqueued in this process still wakes the processor at once.
///
/// Why a timer: a pass that finds the partition's lease held by another
/// processor (another pod's, or a killed pod's) ends with nothing
/// (`libs/toolkit-db/src/outbox/strategy.rs:555-558`; the lease is taken only
/// when `locked_by IS NULL OR locked_until < datetime('now')`,
/// `libs/toolkit-db/src/outbox/statements.rs:917-923`), and the lease running
/// out notifies nobody. Without this, such a result waits for the next result
/// of this process or the outbox's default 10 min
/// (`libs/toolkit-db/src/outbox/types.rs:451`).
///
/// Bound: a result committed while another processor holds the lease reaches
/// the broker at most the lease left (up to 30 s, `LeaseConfig`'s default,
/// `libs/toolkit-db/src/outbox/types.rs:198`, `builder.rs:268`), plus 1 s for
/// the whole-second compare, plus this interval, after its commit.
///
/// Cost: each wake of an idle partition is one pass: the lease `UPDATE` and the
/// read of the queue in one transaction, then the lease release `UPDATE`
/// (`libs/toolkit-db/src/outbox/strategy.rs:536-585`). One processor per queue
/// partition, one partition per tenant ([`QUEUE_PARTITIONS`]): with 2 tenants
/// and 2 worker pods, 0.8 passes/s, 2.4 statements/s on the reports database.
const RESULTS_SAFETY_NET: Duration = Duration::from_secs(5);

/// Starts the worker's consumers and producers for its signed-in tenants.
#[derive(Debug, Clone)]
pub struct WorkerStart {
    db: Db,
    replica: ReplicaId,
    readiness: Arc<WorkerReadiness>,
}

impl WorkerStart {
    /// A start-up that stores everything in `db`, names itself `replica` and
    /// reports each consumer's joins to `readiness`.
    #[must_use]
    pub fn new(db: Db, replica: ReplicaId, readiness: Arc<WorkerReadiness>) -> Self {
        Self {
            db,
            replica,
            readiness,
        }
    }

    /// For each identity, in order: its consumer group, then its producer,
    /// whose event types it prepares; then one outbox holding every
    /// tenant's queue. Each broker call runs as that tenant's identity. Once
    /// all of them started, it spawns one [`ConsumerSupervisor`] worker per
    /// tenant, in the same order, into the [`RunningWorker`]'s task set, and
    /// returns; each supervisor starts its tenant's consumer in the group
    /// found here. A consumer that does not join its group within 20 s, or
    /// that joined and then fails 8 re-join attempts in a row, is stopped and
    /// started again, its group checked first; a consumer start that fails
    /// is tried again after a wait of 1 s, doubling up to 30 s.
    /// `/readyz` answers 503 until every tenant's consumer joined.
    ///
    /// # Errors
    ///
    /// [`WorkerWiringError`] naming the step and, but for the outbox, the
    /// tenant that failed. A failure starts no consumer.
    pub async fn start(
        &self,
        identities: &[Arc<WorkerIdentity>],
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
        let mut builder = Outbox::builder(self.db.clone())
            .processor_tuning(WorkerTuning::processor_default().idle_interval(RESULTS_SAFETY_NET));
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
        let cancel = CancellationToken::new();
        let mut supervisors = TaskSet::new(cancel.clone());
        let mut held = Vec::with_capacity(identities.len());
        for ((identity, group), binder) in identities.iter().zip(groups).zip(binders) {
            let starter = TenantConsumer {
                wiring: self.clone(),
                identity: Arc::clone(identity),
                outbox: binder.bind(&outbox),
                first_group: Mutex::new(Some(group)),
            };
            let supervisor = ConsumerSupervisor::new(
                Arc::new(starter),
                Arc::clone(&self.readiness),
                identity.tenant_id,
            );
            held.push(supervisor.spawn(&mut supervisors, cancel.child_token()));
        }
        Ok(RunningWorker {
            supervisors,
            held,
            outbox,
        })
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
            .topics([gts_id!(
                "gts.cf.core.events.topic.v1~fabrikam.finance.reports.events.v1"
            )])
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
    /// group, resuming from the offsets stored in the reports database. Its
    /// joins, partition changes and resume positions go to the tenant's
    /// [`WorkerReadiness::listener`], and its re-join attempts to `watch`.
    async fn consumer(
        &self,
        identity: &WorkerIdentity,
        group: ConsumerGroupId,
        outbox: OutboxProducer,
        watch: &Arc<TenantWatch>,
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
            .topics([GtsInstanceId::new(
                gts_id!("cf.core.events.topic.v1~"),
                "fabrikam.finance.reports.events.v1",
            )])
            .event_type_patterns([requested])
            .subject_tenant(identity.tenant_id)
            .register_listener(self.readiness.listener(identity.tenant_id, group))
            .register_listener(watch.listener())
            .ownership_filter(OwnershipFilter::EntireTenant)
            .offset_manager(LocalDbOffsetManager::new(
                self.db.clone(),
                Fallback::Earliest,
            ))
            .default_handler(skip.clone())
            .route()
            .topic(GtsInstanceId::new(
                gts_id!("cf.core.events.topic.v1~"),
                "fabrikam.finance.reports.events.v1",
            ))
            .event::<ReportRequestedV1>(TxUndecodable::Fallback(Arc::new(skip)))
            .handler(handler)
            .start()
            .await
    }
}

/// One tenant's consumer as its [`ConsumerSupervisor`] starts it: in the
/// group the wiring start found the first time, and in the group checked
/// again before each later start.
struct TenantConsumer {
    wiring: WorkerStart,
    identity: Arc<WorkerIdentity>,
    outbox: OutboxProducer,
    /// The group the wiring start found; taken by the first start.
    first_group: Mutex<Option<ConsumerGroupId>>,
}

#[async_trait]
impl TenantConsumerStart for TenantConsumer {
    type Running = ConsumerHandle;

    async fn start(&self, watch: Arc<TenantWatch>) -> Result<ConsumerHandle, WorkerWiringError> {
        let first_group = self
            .first_group
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let group = match first_group {
            Some(group) => group,
            None => WorkerGroup::of(&self.identity, &self.wiring.db)
                .get_or_create()
                .await
                .map_err(|source| WorkerWiringError::Group {
                    tenant: self.identity.tenant_id,
                    source: Box::new(source),
                })?,
        };
        self.wiring
            .consumer(&self.identity, group, self.outbox.clone(), &watch)
            .await
            .map_err(|source| WorkerWiringError::Consumer {
                tenant: self.identity.tenant_id,
                source: Box::new(source),
            })
    }

    async fn stop(&self, running: ConsumerHandle) {
        // `ConsumerHandle::stop` returns no error.
        running.stop().await.ok();
    }
}

/// The worker's consumer supervisors, the consumers they hold, and their
/// outbox.
pub struct RunningWorker {
    /// One supervisor worker per tenant, in configuration order, all under
    /// one cancellation token.
    supervisors: TaskSet,
    /// The consumer each supervisor holds, in the same order.
    held: Vec<HeldConsumer<TenantConsumer>>,
    outbox: OutboxHandle,
}

impl std::fmt::Debug for RunningWorker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunningWorker")
            .field("supervisors", &self.supervisors.len())
            .finish_non_exhaustive()
    }
}

impl RunningWorker {
    /// Stops every supervisor worker and waits until each ended, then stops
    /// the consumer each held, in configuration order, then the outbox.
    ///
    /// A supervisor waiting for its consumer's join or between starts ends at
    /// once, and one starting a consumer drops the start; one stopping a
    /// consumer to restart it (one that did not join in time, or one that
    /// cannot re-join its group) is given 10 s to finish that stop and is
    /// dropped then. The supervisors stop together, so this part takes at most
    /// 10 s.
    ///
    /// A consumer stops once each of its slots sees the cancel, which a slot
    /// does not watch during a broker request it has in flight (a JOIN, a
    /// SEEK or a LEAVE). With the broker answering or refusing connections
    /// such a request ends at once and the stop takes milliseconds. With a
    /// broker that accepts connections and never answers, each such request
    /// waits up to the broker client's 35 s request timeout
    /// (`gears/system/event-broker/event-broker-sdk/src/rest/client.rs:54-56`,
    /// `:132`), and a slot can meet two in a row (a SEEK, then its LEAVE), so
    /// the stop can outlast the gear's 30 s stop timeout.
    ///
    /// While the broker answers, the worker's whole stop, from the gear's
    /// cancel, is at most the start-up's 10 s stop grace (a wiring start
    /// under way), plus these 10 s, plus the consumers' and the outbox's
    /// stops: 20 s and a few broker round trips, within the gear's 30 s stop
    /// timeout.
    pub async fn stop(self) {
        self.supervisors.shutdown().await;
        for held in self.held {
            held.stop().await;
        }
        self.outbox.stop().await;
    }
}

/// The step of the worker's start-up, or of a tenant consumer's start by its
/// supervisor, that failed.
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
