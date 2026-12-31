//! The outbox pipeline of the gear, and the moment its events start to reach the broker (P-D-288,
//! twin of pricing D-576).
//!
//! The event-broker gear registers its client in the REST phase, after the `init` of every gear,
//! and a broker may come later than that. So `init` starts the queue with a processor that holds
//! every message ([`Delivery::hold`]), and the lifecycle task looks for the broker until the
//! producer is bound ([`Delivery::bind_until_bound`]), as Orders binds its own.
//!
//! An event is a row of the queue, written in the transaction of its act, at every moment: the
//! switch changes who reads the queue and how new rows are written, never what the queue holds.
//! - One processor of this gear runs at a time: the holding one has stopped before the SDK's
//!   starts, so the two never contend for a partition's lease. A replica that is not bound yet may
//!   hold a partition for the moment of one refused pass; the lease lets one processor in at once.
//! - A transaction that began before the switch commits its row to the same queue and partition.
//!   Its wake reaches the stopped pipeline, so the running one finds the row in its next
//!   reconcile pass, a minute at most.
//! - A crash at any point leaves rows, and the next start begins here again.
use crate::infra::broker::{EventSink, TOPIC, prepare_producer};
use crate::infra::events::{OUTBOX_TABLE_PREFIX, PARTITIONS, PendingBrokerProducer, QUEUE_NAME};
use anyhow::Context;
use event_broker_sdk::OutboxSetup;
use std::{sync::Arc, time::Duration};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use toolkit_db::outbox::{Outbox, OutboxBuilder, OutboxHandle, Partitions, WorkerTuning};

/// The first pause between two attempts to bind the producer; each next one doubles.
const BIND_PAUSE: Duration = Duration::from_millis(250);
/// The longest pause: how long a broker that has come may stay unnoticed.
const BIND_PAUSE_MAX: Duration = Duration::from_secs(30);
/// How long the broker and the tenant resolver may take to answer one attempt.
const BIND_TIMEOUT: Duration = Duration::from_secs(30);
/// How often an idle partition is read again. A processor hears only of rows its own replica
/// sequenced; a row another replica sequenced and held, or left with a lease at a crash, waits for
/// this. The toolkit's default is ten minutes.
const IDLE_POLL: Duration = Duration::from_mins(1);

/// The running outbox pipeline and the sink the gear's transactions write through.
pub struct Delivery {
    db: toolkit_db::Db,
    hub: Arc<toolkit::ClientHub>,
    sink: EventSink,
    /// Taken by the switch and by [`Self::stop`].
    pipeline: Mutex<Option<OutboxHandle>>,
}

impl Delivery {
    /// Start the queue with the holding processor.
    /// # Errors
    /// An outbox that does not start.
    pub async fn hold(db: toolkit_db::Db, hub: Arc<toolkit::ClientHub>) -> anyhow::Result<Self> {
        let pipeline = start_holding(&db).await?;
        let sink = EventSink::interim(Arc::clone(pipeline.outbox()));
        Ok(Self {
            db,
            hub,
            sink,
            pipeline: Mutex::new(Some(pipeline)),
        })
    }

    /// The gear's one sink.
    #[must_use]
    pub fn sink(&self) -> EventSink {
        self.sink.clone()
    }

    /// One attempt: whether the producer is bound now. `false` is a `ClientHub` without a broker.
    /// # Errors
    /// Whatever [`prepare_producer`] refuses, its timeout, and an outbox that does not start. The
    /// queue is then held as before.
    pub async fn try_bind(&self) -> anyhow::Result<bool> {
        if self.sink.is_bound() {
            return Ok(true);
        }
        let prepared =
            tokio::time::timeout(BIND_TIMEOUT, prepare_producer(&self.hub, self.db.clone()))
                .await
                .context("bss-products: the event broker did not answer in time")??;
        let Some(setup) = prepared else {
            return Ok(false);
        };
        let mut pipeline = self.pipeline.lock().await;
        if let Some(holding) = pipeline.take() {
            holding.stop().await;
        }
        match self.start_delivering(setup).await {
            Ok(delivering) => {
                *pipeline = Some(delivering);
                Ok(true)
            }
            Err(error) => {
                // Held again, so the rows stay counted by the outbox's gauges until the next
                // attempt.
                *pipeline = Some(start_holding(&self.db).await?);
                Err(error)
            }
        }
    }

    /// Start the SDK's processor on the queue and move the sink to its producer.
    async fn start_delivering(&self, setup: OutboxSetup) -> anyhow::Result<OutboxHandle> {
        let builder = outbox(&self.db)?
            .processor_tuning(WorkerTuning::processor_default().idle_interval(IDLE_POLL));
        let (queue, binder) = setup.register(builder);
        let handle = queue
            .start()
            .await
            .context("bss-products: the delivering outbox pipeline failed to start")?;
        self.sink.bind(binder.bind(&handle));
        Ok(handle)
    }

    /// Bind the producer, however late the broker comes. Returns once it is bound or `cancel`
    /// fires. A `ClientHub` without a broker is told once; a refusal is told at each attempt.
    // Safe to drop at any await: an attempt writes nothing before `start_delivering`, and the
    // outbox workers of a dropped start stop with it.
    pub async fn bind_until_bound(&self, cancel: &CancellationToken) {
        let mut pause = BIND_PAUSE;
        let mut absence_told = false;
        loop {
            let attempt = tokio::select! {
                biased;
                () = cancel.cancelled() => return,
                attempt = self.try_bind() => attempt,
            };
            if tell(&attempt, &mut absence_told) {
                return;
            }
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(full_jitter(pause)) => {}
            }
            pause = (pause * 2).min(BIND_PAUSE_MAX);
        }
    }

    /// Stop the pipeline, once; a second call finds nothing to stop. Its workers run on a token of
    /// their own (RS-12). What the queue holds stays for the next start.
    pub async fn stop(&self) {
        if let Some(pipeline) = self.pipeline.lock().await.take() {
            pipeline.stop().await;
        }
    }
}

#[cfg(test)]
impl Delivery {
    /// The delivery of a test's state, whose pipeline the test itself keeps.
    pub(crate) fn stopped(state: &crate::api::rest::ApiState) -> Self {
        Self {
            db: state.db.db(),
            hub: Arc::clone(&state.hub),
            sink: state.sink.clone(),
            pipeline: Mutex::new(None),
        }
    }
    /// Whether a pipeline runs: `stop` leaves none.
    pub(crate) async fn is_running(&self) -> bool {
        self.pipeline.lock().await.is_some()
    }
    /// Wait until the running pipeline's cold reconciler has finished its first pass: after it,
    /// only a wake moves a row.
    pub(crate) async fn first_reconcile_pass(&self) {
        if let Some(pipeline) = &*self.pipeline.lock().await {
            pipeline.first_reconcile_pass().await;
        }
    }
}

/// Log what an attempt to bind the producer came to, and answer whether it is bound. A `ClientHub`
/// without a broker is told once.
fn tell(attempt: &anyhow::Result<bool>, absence_told: &mut bool) -> bool {
    match attempt {
        Ok(true) => {
            tracing::info!(
                queue = QUEUE_NAME,
                topic = TOPIC,
                "bss-products: publishing through the event-broker SDK producer"
            );
            return true;
        }
        Ok(false) if *absence_told => {}
        Ok(false) => {
            *absence_told = true;
            tracing::warn!(
                queue = QUEUE_NAME,
                "bss-products: no event broker yet; events wait in the queue and are delivered \
                 once one is registered"
            );
        }
        Err(error) => tracing::warn!(
            queue = QUEUE_NAME,
            // Without its sources: they are the texts of other gears, such as a tenant-resolver
            // plugin, and may quote a credential.
            %error,
            "bss-products: the event-broker producer could not be bound; events wait in the \
             queue and the next attempt follows"
        ),
    }
    false
}

/// A builder of the gear's outbox.
fn outbox(db: &toolkit_db::Db) -> anyhow::Result<OutboxBuilder> {
    Outbox::builder(db.clone())
        .table_prefix(OUTBOX_TABLE_PREFIX)
        .context("bss-products: invalid outbox table prefix")
}

/// Start the queue with the processor that holds every message.
async fn start_holding(db: &toolkit_db::Db) -> anyhow::Result<OutboxHandle> {
    outbox(db)?
        .queue(QUEUE_NAME, Partitions::of(PARTITIONS))
        .leased(PendingBrokerProducer)
        .start()
        .await
        .context("bss-products: outbox pipeline failed to start")
}

/// A pause spread over `(0, max]`, so replicas that lost one broker do not ask for it in step.
fn full_jitter(max: Duration) -> Duration {
    let random = u128::from(uuid::Uuid::new_v4().as_u64_pair().0 >> 16);
    let nanos = max.as_nanos();
    let cut = (nanos * random) >> 48;
    Duration::from_nanos(u64::try_from(nanos - cut).unwrap_or(u64::MAX))
}

#[cfg(test)]
#[path = "delivery_tests.rs"]
mod delivery_tests;
