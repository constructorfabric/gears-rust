//! The outbox of user groups. It brings committed audit events to the
//! `am.events` log target.
//!
//! [`enqueue`] writes the event in the transaction of the change, so there is
//! an event for every committed change and none for a rolled back one. The
//! pipeline that [`start`] runs delivers each event at least once.

use async_trait::async_trait;
use sea_orm_migration::MigrationTrait;
use toolkit_db::Db;
use toolkit_db::outbox::{
    LeasedMessageHandler, MessageResult, Outbox, OutboxError, OutboxHandle, OutboxMessage,
    Partitions, Record, Records, outbox_migrations_with_prefix,
};
use toolkit_db::secure::DbTx;
use uuid::Uuid;

use crate::domain::error::DomainError;
use crate::domain::user_group::audit::{AuditLine, GroupAuditEvent};
use crate::infra::storage::repo_impl::helpers::TxError;

/// The prefix of the outbox tables. It is part of the schema.
pub const OUTBOX_TABLE_PREFIX: &str = "am_user_groups_outbox";

/// The queue of the audit events.
pub const AUDIT_QUEUE: &str = "am_user_groups_audit";

/// The events of a tenant share a partition, so they arrive in order. The
/// number is fixed once the queue exists.
pub const AUDIT_PARTITIONS: u16 = 4;

const PAYLOAD_TYPE: &str = "application/json";

/// How many partitions are delivered at the same time. A handler only writes a
/// log line, so one is enough. `SQLite` has one writer at a time anyway.
const PROCESSORS: usize = 1;

/// The connections for the other work on the events: to bring them in order, and
/// to remove those that are delivered. The outbox takes no less than one that
/// only the order may use and one for both.
const MAINTENANCE: [usize; 2] = [1, 1];

/// The connections that the pipeline can hold for as long as the database lets it
/// wait. It shares the pool of the gear with the reads of authorization, so
/// `infra::storage::repo_impl::tenant_writers` counts them.
///
/// A few more of its workers have no limit in the outbox: one looks for events
/// without a wake once a minute, one reads the gauges every 30 seconds, and one
/// removes old traces. Each sends short statements and holds one connection for
/// them.
pub(crate) const CONNECTIONS: u32 = 3;

const _: () = assert!(CONNECTIONS as usize == PROCESSORS + MAINTENANCE[0] + MAINTENANCE[1]);

/// The migrations of the outbox tables.
#[must_use]
pub fn migrations() -> Vec<Box<dyn MigrationTrait>> {
    // Only an invalid prefix is an error. `start` refuses it with the reason.
    outbox_migrations_with_prefix(OUTBOX_TABLE_PREFIX).unwrap_or_default()
}

/// Start the delivery of the events in `db`. Stop the returned handle on
/// shutdown. Events that are left over are delivered after the next start.
///
/// # Errors
///
/// [`OutboxError`] when the queue cannot be registered.
pub async fn start(db: Db) -> Result<OutboxHandle, OutboxError> {
    let [for_order, shared] = MAINTENANCE;
    Outbox::builder(db)
        .table_prefix(OUTBOX_TABLE_PREFIX)?
        .processors(PROCESSORS)
        .maintenance(for_order, shared)
        .queue(AUDIT_QUEUE, Partitions::of(AUDIT_PARTITIONS))
        .leased(AuditHandler)
        .start()
        .await
}

/// Commit `event` together with the transaction `tx`.
///
/// The database error of a failed insert comes back as it is, so that
/// contention can repeat the transaction.
pub(crate) async fn enqueue(
    outbox: &Outbox,
    tx: &DbTx<'_>,
    event: GroupAuditEvent,
) -> Result<(), TxError> {
    let record = Record::to(AUDIT_QUEUE, partition(event.tenant_id))
        .payload(payload(event)?, PAYLOAD_TYPE)
        .build()
        .map_err(map_outbox_err)?;
    let wake = outbox.enqueue(tx, record).await.map_err(map_outbox_err)?;
    // The transaction keeps the wake: it fires it after its commit and drops
    // it when it rolls back. What is dropped here is only a view of it.
    drop(wake);
    Ok(())
}

/// As [`enqueue`], for many events with few statements.
pub(crate) async fn enqueue_all(
    outbox: &Outbox,
    tx: &DbTx<'_>,
    events: impl Iterator<Item = GroupAuditEvent> + Send,
) -> Result<(), TxError> {
    let mut records = Records::to(AUDIT_QUEUE).payload_type(PAYLOAD_TYPE);
    for event in events {
        records = records.push(partition(event.tenant_id), payload(event)?);
    }
    let records = records.build().map_err(map_outbox_err)?;
    let wake = outbox.enqueue_batch(tx, records).await;
    // As in `enqueue`.
    drop(wake.map_err(map_outbox_err)?);
    Ok(())
}

fn payload(event: GroupAuditEvent) -> Result<Vec<u8>, DomainError> {
    serde_json::to_vec(&AuditLine::from(event))
        .map_err(|err| DomainError::internal(format!("an audit event cannot be written: {err}")))
}

fn partition(tenant_id: Uuid) -> u32 {
    let [.., last] = tenant_id.into_bytes();
    u32::from(last) % u32::from(AUDIT_PARTITIONS)
}

fn map_outbox_err(err: OutboxError) -> TxError {
    match err {
        OutboxError::Database(err) => TxError::Db(err),
        other => {
            DomainError::internal(format!("the audit outbox refused an event: {other}")).into()
        }
    }
}

/// Writes the `am.events` line of a delivered event.
struct AuditHandler;

#[async_trait]
impl LeasedMessageHandler for AuditHandler {
    async fn handle(&self, message: &OutboxMessage) -> MessageResult {
        match serde_json::from_slice::<AuditLine>(&message.payload) {
            Ok(line) => {
                line.log();
                MessageResult::Ok
            }
            Err(err) => {
                // The text of the error can repeat a part of the payload.
                tracing::error!(
                    target: "am.events",
                    partition_id = message.partition_id,
                    seq = message.seq,
                    line = err.line(),
                    column = err.column(),
                    "a user group audit event cannot be read and becomes a dead letter"
                );
                MessageResult::Reject("not a user group audit event".to_owned())
            }
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "outbox_tests.rs"]
mod outbox_tests;
