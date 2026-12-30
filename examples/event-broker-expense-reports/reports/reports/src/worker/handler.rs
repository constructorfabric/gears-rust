//! What the worker does with one report request of one tenant.

use async_trait::async_trait;
use event_broker_sdk::{
    ConsumerError, Delivery, EventBrokerError, EventV1, GtsTypeId, HandlerOutcome,
    LocalDbOffsetManager, Sequence, TxCommitHandle, TxEventHandler, TxProducer, gts_id,
};
use toolkit_db::{DbError, legacy::DBProvider};
use uuid::Uuid;

use reports_sdk::{
    ReportCompleted, ReportCompletedV1, ReportReady, ReportReadyV1, ReportRequested,
    ReportRequestedV1,
};

use super::ReplicaId;
use super::reports::{NewReport, ReportOf, ReportWriteError};

/// Handles one report request of one tenant. The report row, the consumed
/// offset and both result events commit in one database transaction, or none
/// of them does.
pub struct ReportRequestHandler {
    db: DBProvider<ReportTransactionError>,
    /// The tenant whose requests this handler takes.
    tenant: Uuid,
    /// This tenant's producer, enqueuing to its outbox queue.
    producer: TxProducer,
    replica: ReplicaId,
    /// Commits the offset of a request that can never become a report.
    skip: SkipUndecodable,
}

impl ReportRequestHandler {
    /// A handler of `tenant`'s requests that writes to `db` and enqueues its
    /// results to `producer`, naming itself `replica`.
    #[must_use]
    pub fn new(
        db: DBProvider<ReportTransactionError>,
        tenant: Uuid,
        producer: TxProducer,
        replica: ReplicaId,
    ) -> Self {
        let skip = SkipUndecodable::new(db.clone());
        Self {
            db,
            tenant,
            producer,
            replica,
            skip,
        }
    }

    /// Commits `sequence` alone, in its own transaction, for a request that
    /// can never become a report because `missing` is absent or names another
    /// tenant, and logs it.
    async fn skip_permanently(
        &self,
        tenant: Uuid,
        sequence: Sequence,
        missing: &'static str,
        commit: TxCommitHandle<LocalDbOffsetManager>,
    ) -> Result<HandlerOutcome, ConsumerError> {
        self.skip.commit_alone(sequence, commit).await?;
        tracing::warn!(
            tenant = %tenant,
            sequence = sequence.as_i64(),
            missing,
            "report request cannot become a report; skipped"
        );
        Ok(HandlerOutcome::Success)
    }
}

#[async_trait]
impl TxEventHandler<ReportRequestedV1, LocalDbOffsetManager> for ReportRequestHandler {
    async fn handle(
        &self,
        event: ReportRequested,
        _delivery: &Delivery,
        commit: TxCommitHandle<LocalDbOffsetManager>,
    ) -> Result<HandlerOutcome, ConsumerError> {
        // Where the event sits on its partition. A delivered event always
        // carries it; without it there is no offset to commit, so its absence
        // is an internal error, not a skip.
        let sequence = event.sequence().ok_or_else(|| {
            EventBrokerError::Internal("delivered event without a sequence".to_owned())
        })?;
        // What the envelope says about this request: which tenant, which user
        // asked, the report id the api role minted, and what the user
        // submitted.
        let tenant = event.subject_tenant();
        // A second guard of the tenant boundary, kept untested: the consumer's
        // interest names this tenant (`WorkerStart::consumer`,
        // `.subject_tenant(..)`), so the broker never delivers another
        // tenant's request and this branch is unreachable through it.
        if tenant != self.tenant {
            return self
                .skip_permanently(tenant, sequence, "subject_tenant", commit)
                .await;
        }
        let Some(owner) = event.subject_owner() else {
            return self
                .skip_permanently(tenant, sequence, "subject_owner", commit)
                .await;
        };
        let Ok(report_id) = Uuid::parse_str(event.subject()) else {
            return self
                .skip_permanently(tenant, sequence, "subject", commit)
                .await;
        };
        let Some(amounts) = event.data() else {
            return self
                .skip_permanently(tenant, sequence, "data", commit)
                .await;
        };
        tracing::info!(
            tenant = %tenant,
            owner = %owner,
            event_type = %event.event_type(),
            sequence = sequence.as_i64(),
            replica = %self.replica,
            "report request received"
        );

        // Both results are built before the transaction: CPU only, nothing
        // remote inside it. Ready is owned by the requester, so only that
        // user reads it, and carries only the report's id.
        let ready = ReportReady::builder(ReportReadyV1 { report_id })
            .subject_tenant(tenant)
            .subject_owner(owner)
            .subject(report_id.to_string())
            .subject_type_of(GtsTypeId::new(gts_id!(
                "fabrikam.finance.reports.report.v1~"
            )))
            .build()?;
        // Completed has no owner, so every user of the tenant reads it, and
        // its payload has no fields.
        let completed = ReportCompleted::builder(ReportCompletedV1)
            .subject_tenant(tenant)
            .subject(tenant.to_string())
            .subject_type_of(GtsTypeId::new(gts_id!(
                "fabrikam.finance.reports.activity.v1~"
            )))
            .build()?;
        let report = NewReport::compute(
            ReportOf {
                tenant,
                owner,
                report: report_id,
            },
            amounts,
            &self.replica,
        );

        // One transaction; `DBProvider::transaction` commits when the closure
        // returns `Ok`.
        let producer = self.producer.clone();
        let committed = self
            .db
            .transaction(move |tx| {
                Box::pin(async move {
                    // 1. The report row, the state the reports API serves. A
                    //    redelivered request finds it and adds nothing.
                    let first_time = report.insert_if_absent(tx).await?;
                    // 2. The consumed offset, where the consumer resumes.
                    commit.commit_offset_in_tx(tx, sequence).await?;
                    if !first_time {
                        return Ok(None);
                    }
                    // 3. The two results, as outbox rows; no broker call.
                    //    Enqueued last, so no earlier failure leaves a wake
                    //    behind; the first wake is discarded if the second
                    //    enqueue fails.
                    let mut wake = producer.enqueue(tx, ready).await?;
                    match producer.enqueue(tx, completed).await {
                        Ok(second) => wake += second,
                        Err(error) => {
                            wake.discard();
                            return Err(error.into());
                        }
                    }
                    Ok(Some(wake))
                })
            })
            .await;

        let wake = match committed {
            Ok(wake) => wake,
            Err(error) => {
                // Rolled back: no row, no event, no offset. The broker
                // delivers the request again. A rollback cannot tell a
                // database outage from a request that never commits, and
                // skipping on an outage would lose the user's request, so
                // every rollback retries. A request that always rolls back
                // holds the tenant's partition; only a bug can cause one, as
                // the broker checks the amounts against the bounds of the
                // table's CHECKs and the producer checks each result at
                // enqueue.
                tracing::warn!(
                    tenant = %tenant,
                    owner = %owner,
                    sequence = sequence.as_i64(),
                    error = %error,
                    "report transaction rolled back; the request will be delivered again"
                );
                return Ok(HandlerOutcome::Retry {
                    reason: "report transaction rolled back".to_owned(),
                });
            }
        };

        // Logged only after the commit. The row commits before the outbox can
        // drain, so a reader who has the ready event always finds the report.
        if let Some(wake) = wake {
            tracing::info!(
                tenant = %tenant,
                owner = %owner,
                event_type = ReportReady::EVENT_TYPE_ID,
                sequence = sequence.as_i64(),
                report_id = %report_id,
                replica = %self.replica,
                "report ready committed"
            );
            // The outbox drain wakes only once the rows are committed.
            wake.fire();
        } else {
            tracing::info!(
                tenant = %tenant,
                owner = %owner,
                sequence = sequence.as_i64(),
                report_id = %report_id,
                replica = %self.replica,
                "report request was already processed; offset committed, nothing published again"
            );
        }
        Ok(HandlerOutcome::Success)
    }
}

/// The route's handler for a request whose data does not decode as
/// [`ReportRequestedV1`], and the consumer's default handler: such an event
/// can never become a report, so its offset is committed alone and the
/// tenant's partition moves on. The default handler takes only an event no
/// route matches, and none arrives: the consumer's interest names only the
/// requested type, which the route takes.
#[derive(Clone)]
pub struct SkipUndecodable {
    db: DBProvider<ReportTransactionError>,
}

impl SkipUndecodable {
    /// A handler that commits skipped offsets in `db`.
    #[must_use]
    pub fn new(db: DBProvider<ReportTransactionError>) -> Self {
        Self { db }
    }

    /// Commits `sequence` in a transaction that holds nothing else.
    async fn commit_alone(
        &self,
        sequence: Sequence,
        commit: TxCommitHandle<LocalDbOffsetManager>,
    ) -> Result<(), ConsumerError> {
        self.db
            .transaction(move |tx| {
                Box::pin(async move {
                    commit.commit_offset_in_tx(tx, sequence).await?;
                    Ok(())
                })
            })
            .await
            .map_err(|error| {
                EventBrokerError::Internal(format!("commit a skipped offset: {error}"))
            })
    }
}

#[async_trait]
impl TxEventHandler<serde_json::Value, LocalDbOffsetManager> for SkipUndecodable {
    async fn handle(
        &self,
        event: EventV1,
        _delivery: &Delivery,
        commit: TxCommitHandle<LocalDbOffsetManager>,
    ) -> Result<HandlerOutcome, ConsumerError> {
        let sequence = event.sequence().ok_or_else(|| {
            EventBrokerError::Internal("delivered event without a sequence".to_owned())
        })?;
        self.commit_alone(sequence, commit).await?;
        tracing::warn!(
            tenant = %event.subject_tenant(),
            sequence = sequence.as_i64(),
            event_type = %event.event_type(),
            "report request cannot be decoded; skipped"
        );
        Ok(HandlerOutcome::Success)
    }
}

/// Why the handler's transaction rolled back.
#[derive(Debug, thiserror::Error)]
pub enum ReportTransactionError {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Report(#[from] ReportWriteError),
    #[error(transparent)]
    Broker(#[from] EventBrokerError),
}
