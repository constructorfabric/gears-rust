//! Storage: the schema, its entities, the stored form of payloads and the
//! repositories.

pub mod background_state;
pub mod background_store;
pub mod claim_store;
pub mod contention;
pub mod controls;
pub mod counters;
pub mod entity;
pub mod event_log;
pub mod finalize;
pub mod migrations;
pub mod payload;
pub mod queue_store;
pub mod reenqueue;
pub mod requeue;
mod retention;
mod search;
pub mod task_store;
pub mod timers;
pub mod tracking;
pub mod waits;
pub mod work_store;

use sea_orm::{EntityTrait, FromQueryResult, QuerySelect};
use toolkit_db::secure::{DBRunner, ScopeError, Scoped, SecureSelect};
use uuid::Uuid;

/// One identifier of a row.
#[derive(Debug, FromQueryResult)]
struct IdRow {
    id: Uuid,
}

/// The clock of the database, and a count that makes the query answer
/// with one row whatever the table holds.
#[derive(Debug, FromQueryResult)]
struct ClockRow {
    now: time::OffsetDateTime,
    #[allow(dead_code, reason = "selected so that the query is an aggregate")]
    rows: i64,
}

/// Reads one identifier column of the rows a scoped query finds, and
/// nothing else of them: a scan that only needs to know which rows are due
/// must not load their payloads.
pub(crate) async fn ids_of<E, C>(
    select: SecureSelect<E, Scoped>,
    conn: &C,
    column: E::Column,
) -> Result<Vec<Uuid>, ScopeError>
where
    E: EntityTrait,
    C: DBRunner,
{
    let rows = select
        .project_all(conn, |query| {
            query
                .select_only()
                .column_as(column, "id")
                .into_model::<IdRow>()
        })
        .await?;
    Ok(rows.into_iter().map(|row| row.id).collect())
}
