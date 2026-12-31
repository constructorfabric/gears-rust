//! Services: one call of the engine from authorization to the answer.

pub mod background;
pub mod claim;
pub mod queues;
pub mod tasks;
pub mod work;

pub use background::{BackgroundService, TickReport};
pub use claim::ClaimService;
pub use queues::QueueService;
pub use tasks::TaskService;
pub use work::{ProgressFlush, WorkService};

/// The database handle of the services. A transaction that ends in a
/// [`DomainError`](crate::domain::error::DomainError) is rolled back.
pub type DbProvider = toolkit_db::DBProvider<crate::domain::error::DomainError>;

/// How many times a write runs when the database rolls its transaction
/// back for another writer, the first run included.
pub(crate) const CONTENTION_ATTEMPTS: u32 = 3;

/// Runs a write of the engine. When the database gave its transaction up
/// for another writer (a deadlock the lock order does not cover, a
/// serialization failure, a busy `SQLite`), the whole write runs again
/// after a short pause of its own length, at most [`CONTENTION_ATTEMPTS`]
/// times in all (DESIGN §3.7 Lock ordering, "Safety net"; ADR-0008 step 6).
///
/// `write` opens the transaction itself and is called once per run: it
/// must build each run from the same values, and nothing of a run that
/// failed is kept, because its transaction was rolled back.
///
/// # Errors
///
/// What `write` gave last: [`DomainError::Contention`] when every run was
/// given up by the database.
///
/// [`DomainError::Contention`]: crate::domain::error::DomainError::Contention
pub(crate) async fn retried<T, W, Run>(mut write: W) -> Result<T, crate::domain::error::DomainError>
where
    W: FnMut() -> Run,
    Run: std::future::Future<Output = Result<T, crate::domain::error::DomainError>>,
{
    use crate::domain::error::DomainError;

    let mut attempt = 1;
    loop {
        match write().await {
            Err(DomainError::Contention) if attempt < CONTENTION_ATTEMPTS => {
                crate::telemetry::contention_retry();
                tokio::time::sleep(contention_pause(attempt)).await;
                attempt += 1;
            }
            other => return other,
        }
    }
}

/// How long a write waits before it runs again: up to 2 ms after the first
/// run, up to 8 ms after the second, and different for every write of the
/// node, so that two writes that met do not meet again at once.
fn contention_pause(attempt: u32) -> std::time::Duration {
    use std::sync::atomic::{AtomicU64, Ordering};

    static TURN: AtomicU64 = AtomicU64::new(0);
    let most_micros = 2_000_u64 << attempt.saturating_sub(1).saturating_mul(2).min(6);
    let turn = TURN.fetch_add(1, Ordering::Relaxed);
    std::time::Duration::from_micros(turn.wrapping_mul(7_919) % (most_micros + 1))
}

/// The names of a task type and a queue, by their registry references. A
/// type or queue that was removed, or that the caller cannot see, is named
/// by its reference.
pub(crate) async fn names(
    catalog: &dyn crate::domain::catalog::Catalog,
    ctx: &toolkit_security::SecurityContext,
    type_id: uuid::Uuid,
    queue_id: uuid::Uuid,
) -> Result<(String, String), crate::domain::error::DomainError> {
    use crate::domain::catalog::CatalogError;
    use crate::domain::error::DomainError;

    let name = |found: Result<String, CatalogError>, uuid: uuid::Uuid| match found {
        Ok(name) => Ok(name),
        Err(CatalogError::Unavailable(_)) => {
            Err(DomainError::Unavailable("the types registry".to_owned()))
        }
        Err(_) => Ok(uuid.to_string()),
    };
    let task_type = name(catalog.task_type_name(ctx, type_id).await, type_id)?;
    let queue = name(catalog.queue_name(ctx, queue_id).await, queue_id)?;
    Ok((task_type, queue))
}

/// The scopes of a call about many tasks, from the answer of the decision
/// point: each type and queue the answer names is read from the registry,
/// as the caller sees it. A name the registry does not give matches no
/// task.
pub(crate) async fn bound(
    catalog: &dyn crate::domain::catalog::Catalog,
    ctx: &toolkit_security::SecurityContext,
    answer: crate::domain::authz::ManyTasks,
) -> Result<crate::domain::authz::TaskScopes, crate::domain::error::DomainError> {
    use crate::domain::authz::Named;
    use crate::domain::catalog::CatalogError;
    use crate::domain::error::DomainError;

    let mut references = std::collections::HashMap::new();
    for (named, name) in answer.names() {
        let found = match named {
            Named::TaskType => catalog.task_type(ctx, &name).await.map(|ty| ty.uuid),
            Named::Queue => catalog.queue(ctx, &name).await.map(|queue| queue.uuid),
        };
        match found {
            Ok(uuid) => {
                references.insert((named, name), uuid);
            }
            Err(CatalogError::Unavailable(_)) => {
                return Err(DomainError::Unavailable("the types registry".to_owned()));
            }
            Err(_) => {}
        }
    }
    Ok(answer.bound(&references)?)
}

/// A task that a write of this call changed, with the names of its type
/// and queue.
///
/// The write is committed, so the call answers with the task whatever the
/// registry does now. A caller that got an error here could not tell a
/// call that was refused from one that was done, and a worker would be
/// given back a lease that has ended. When the registry cannot give a name,
/// the registry reference stands in for it, as it does for a type or queue
/// that was removed.
pub(crate) async fn show_written(
    catalog: &dyn crate::domain::catalog::Catalog,
    ctx: &toolkit_security::SecurityContext,
    record: crate::domain::tasks::model::TaskRecord,
) -> task_engine_sdk::Task {
    use crate::domain::catalog::CatalogError;

    let task_id = record.id;
    let name = |found: Result<String, CatalogError>, reference: uuid::Uuid| {
        found.unwrap_or_else(|error| {
            if let CatalogError::Unavailable(cause) = &error {
                tracing::warn!(
                    %task_id,
                    %reference,
                    %cause,
                    "the types registry gave no name for a task that was written; \
                     it is shown by its reference"
                );
            }
            reference.to_string()
        })
    };
    let task_type = name(
        catalog.task_type_name(ctx, record.type_id).await,
        record.type_id,
    );
    let queue = name(
        catalog.queue_name(ctx, record.queue_id).await,
        record.queue_id,
    );
    record.into_task(task_type, queue)
}

/// A stored task with the names of its type and queue, for a call that
/// only reads. A type or queue that was removed, or that the reader cannot
/// see, is shown by its registry reference: the task itself stays readable.
///
/// # Errors
///
/// [`DomainError::Unavailable`] when the registry does not answer. After a
/// write, [`show_written`] is used instead.
///
/// [`DomainError::Unavailable`]: crate::domain::error::DomainError::Unavailable
pub(crate) async fn show_task(
    catalog: &dyn crate::domain::catalog::Catalog,
    ctx: &toolkit_security::SecurityContext,
    record: crate::domain::tasks::model::TaskRecord,
) -> Result<task_engine_sdk::Task, crate::domain::error::DomainError> {
    let (task_type, queue) = names(catalog, ctx, record.type_id, record.queue_id).await?;
    Ok(record.into_task(task_type, queue))
}

#[cfg(test)]
#[path = "contention_tests.rs"]
mod contention_tests;

#[cfg(test)]
#[path = "written_tests.rs"]
mod written_tests;
