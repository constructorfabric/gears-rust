//! The writers of tenants that can be inside a database transaction at the same
//! time.
//!
//! The writers of a tenant take turns on its write row, see
//! [`super::user_group::with_tenant_write`]. A writer that waits for the row
//! holds a connection of the pool. A bulk change of one tenant could so take
//! every connection, and then all other tenants wait too. Therefore only
//! [`WRITERS_PER_TENANT`] writers of a tenant open a transaction.
//!
//! Many busy tenants together could still take the whole pool. Authorization
//! waits for a connection of the same pool on every request that it decides. So
//! all tenants together have only the [`places`] that leave some connections to
//! the reads, beside those that the audit outbox can hold.
//!
//! Whoever is over a limit waits here, without a connection, in the order in
//! which it came. Both limits belong to one [`super::AmDbProvider`], and so to
//! the pool of this process.
//!
//! A turn lasts as long as its transaction, also when the caller goes away: a
//! gateway gives up, a client hangs up, or the sweep has no time left. The
//! database goes on with the statement that it has begun, and the connection
//! comes back to the pool only after it. So [`TenantWriters::run`] gives the
//! turn to a task of its own. The wait for a lock in the database is limited
//! too, so that such a task ends.
//!
//! Every transaction that calls [`super::user_group::lock_tenant_writes`] goes
//! through [`write_in_turn`]: the writes to user groups and to the records of
//! user deletions, and the soft and the hard deletion of a tenant. No caller has
//! a turn already when it asks for one.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::Instant;
use toolkit::api::{current_request_id, with_request_id};
use toolkit_db::secure::{DbTx, TxConfig};
use tracing::instrument::WithSubscriber;
use tracing::{Instrument, warn};
use uuid::Uuid;

use super::AmDbProvider;
use super::helpers::{MAX_SERIALIZABLE_ATTEMPTS, TxError};
use crate::domain::error::DomainError;
use crate::domain::metrics::{AM_TENANT_WRITE_WAIT, emit_histogram_value};
use crate::infra::error_conv::is_lock_timeout;
use crate::infra::user_group::outbox;

/// One writer works. The next one already waits for the row, so that no time
/// is lost between them. More would not make the tenant faster.
const WRITERS_PER_TENANT: usize = 2;

/// The connections that writers leave to the reads in every pool that is large
/// enough for it. A large pool leaves a quarter.
const FEWEST_FOR_READS: u32 = 2;

/// The connections that writers leave to the delivery of the audit events.
const FOR_THE_AUDIT: u32 = outbox::CONNECTIONS;

/// How long a writer waits here, for both limits together, before the request
/// fails. By then everybody who was before it has had a turn or has failed, so
/// it is also the time after which the request can be repeated.
///
/// A writer that has its turn waits as long for a lock in the database. There it
/// waits for the other writer of this process, for one of another process, or
/// for somebody who works on the database by hand.
const LONGEST_WAIT: Duration = Duration::from_secs(10);

/// The body of one attempt of a write.
pub(super) type TenantWrite<T> = Box<
    dyn for<'a> FnOnce(
            &'a DbTx<'a>,
        ) -> Pin<Box<dyn Future<Output = Result<T, TxError>> + Send + 'a>>
        + Send,
>;

/// Run `op` in a transaction that may wait for the write row of the tenant, when
/// it is the turn of the caller.
///
/// Retryable contention starts the whole transaction again, so `op` may run more
/// than once. The end of the wait for a lock does not: the request has waited
/// long enough.
///
/// The transaction goes on without its caller, see [`TenantWriters::run`]. So a
/// caller that gives up does not know whether the change was made, as with a
/// lost answer. What must happen after a change in any case belongs into
/// `after_commit` and not behind the call: it gets the result of `op` when the
/// transaction has committed. For most changes there is nothing, because the
/// outbox has their audit event.
///
/// # Errors
///
/// * [`DomainError::ServiceUnavailable`] when too many other writers are waiting,
///   or when somebody else holds a lock for more than [`LONGEST_WAIT`].
/// * Any error of `op`, and those of the database as they are.
pub(super) async fn write_in_turn<F, T>(
    db: &AmDbProvider,
    tenant_id: Uuid,
    config: TxConfig,
    op: F,
    after_commit: impl FnOnce(&T) + Send + 'static,
) -> Result<T, TxError>
where
    F: Fn() -> TenantWrite<T> + Send + Sync + 'static,
    T: Send + 'static,
{
    let pool = db.db();
    let transaction = async move {
        pool.transaction_with_retry_max(
            config,
            MAX_SERIALIZABLE_ATTEMPTS,
            TxError::db_err,
            move |tx| {
                let write = op();
                Box::pin(async move {
                    // It ends with the transaction, so each attempt sets it.
                    tx.set_lock_timeout(LONGEST_WAIT).await?;
                    write(tx).await
                })
            },
        )
        .await
    };
    db.writers.run(tenant_id, transaction, after_commit).await
}

/// See the module docs.
pub(super) struct TenantWriters {
    per_tenant: usize,
    /// Only the writers themselves keep the semaphore of a tenant alive.
    tenants: Mutex<HashMap<Uuid, Weak<Semaphore>>>,
    /// For the writers of all tenants.
    places: Arc<Semaphore>,
    longest_wait: Duration,
}

/// The permission to open a write transaction. It ends when this is dropped.
#[derive(Debug)]
struct Turn {
    _place: OwnedSemaphorePermit,
    _in_tenant: OwnedSemaphorePermit,
}

/// What a writer waits for. The `limit` label of [`AM_TENANT_WRITE_WAIT`].
#[derive(Clone, Copy)]
enum Limit {
    Tenant,
    Pool,
}

impl Limit {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Tenant => "tenant",
            Self::Pool => "pool",
        }
    }

    /// The answer for a writer that has waited for so long.
    fn exceeded(self, longest_wait: Duration) -> DomainError {
        let detail = match self {
            Self::Tenant => "too many changes in this tenant are waiting",
            Self::Pool => "too many changes are waiting for the database",
        };
        DomainError::ServiceUnavailable {
            detail: detail.to_owned(),
            retry_after: Some(longest_wait),
            cause: None,
        }
    }
}

impl TenantWriters {
    /// The limits for a pool of this size.
    pub(super) fn of_pool(connections: u32) -> Self {
        Self::new(WRITERS_PER_TENANT, places(connections), LONGEST_WAIT)
    }

    fn new(per_tenant: usize, places: usize, longest_wait: Duration) -> Self {
        Self {
            per_tenant,
            tenants: Mutex::default(),
            places: Arc::new(Semaphore::new(places)),
            longest_wait,
        }
    }

    /// Run `work`, a write transaction of the tenant, when it is its turn.
    ///
    /// The work has a task of its own, and the turn ends with it. When the caller
    /// goes away, the work goes on. A caller that goes away while it still waits
    /// for its turn leaves the queue, and the work never begins.
    ///
    /// `after_commit` belongs to the same task and has the turn too. It is called
    /// only when the work has succeeded.
    ///
    /// The task has the span, the subscriber and the request ID of the caller:
    /// the audit events of a deleted user are made inside the transaction. A
    /// panic of the work is resumed in the caller.
    ///
    /// # Errors
    ///
    /// * [`DomainError::ServiceUnavailable`] without a turn in time, when the
    ///   database has ended the wait for a lock, and when the process is stopping.
    /// * Any other error of `work`, as it is.
    async fn run<T: Send + 'static>(
        &self,
        tenant_id: Uuid,
        work: impl Future<Output = Result<T, TxError>> + Send + 'static,
        after_commit: impl FnOnce(&T) + Send + 'static,
    ) -> Result<T, TxError> {
        let turn = self.turn(tenant_id).await?;
        let longest_wait = self.longest_wait;
        let work = async move {
            let _turn = turn;
            let result = work.await;
            if let Ok(done) = &result {
                after_commit(done);
            }
            result.map_err(|err| match err {
                TxError::Db(err) if is_lock_timeout(&err) => {
                    warn!(
                        target: "am.db",
                        %tenant_id,
                        "a change waited too long for a lock in the database; another process or \
                         a session by hand holds it"
                    );
                    Limit::Tenant.exceeded(longest_wait).into()
                }
                other => other,
            })
        };
        let work = with_request_id(current_request_id(), work);
        let task = tokio::spawn(work.in_current_span().with_current_subscriber());
        match task.await {
            Ok(result) => result,
            Err(err) => match err.try_into_panic() {
                Ok(panic) => std::panic::resume_unwind(panic),
                Err(_cancelled) => {
                    Err(DomainError::service_unavailable("the process is stopping").into())
                }
            },
        }
    }

    /// Wait until the caller may open a write transaction for the tenant.
    ///
    /// The turn in the tenant comes first. In the other order the writers of a
    /// busy tenant would hold places while they wait for each other.
    ///
    /// # Errors
    ///
    /// [`DomainError::ServiceUnavailable`] after [`LONGEST_WAIT`].
    async fn turn(&self, tenant_id: Uuid) -> Result<Turn, DomainError> {
        let until = Instant::now() + self.longest_wait;
        let in_tenant = self.semaphore(tenant_id);
        let in_tenant = self.permit(Limit::Tenant, in_tenant, until).await?;
        let places = Arc::clone(&self.places);
        let place = self.permit(Limit::Pool, places, until).await?;
        Ok(Turn {
            _place: place,
            _in_tenant: in_tenant,
        })
    }

    async fn permit(
        &self,
        limit: Limit,
        semaphore: Arc<Semaphore>,
        until: Instant,
    ) -> Result<OwnedSemaphorePermit, DomainError> {
        let begin = Instant::now();
        let permit = tokio::time::timeout_at(until, semaphore.acquire_owned()).await;
        let outcome = if permit.is_ok() {
            "admitted"
        } else {
            "timeout"
        };
        emit_histogram_value(
            AM_TENANT_WRITE_WAIT,
            begin.elapsed().as_secs_f64() * 1_000.0,
            &[("limit", limit.as_str()), ("outcome", outcome)],
        );
        match permit {
            Ok(Ok(permit)) => Ok(permit),
            // Nobody closes the semaphore.
            Ok(Err(closed)) => Err(DomainError::internal(closed.to_string())),
            Err(_elapsed) => Err(limit.exceeded(self.longest_wait)),
        }
    }

    fn semaphore(&self, tenant_id: Uuid) -> Arc<Semaphore> {
        let mut tenants = self.tenants.lock();
        if let Some(semaphore) = tenants.get(&tenant_id).and_then(Weak::upgrade) {
            return semaphore;
        }
        tenants.retain(|_, semaphore| semaphore.strong_count() > 0);
        let semaphore = Arc::new(Semaphore::new(self.per_tenant));
        tenants.insert(tenant_id, Arc::downgrade(&semaphore));
        semaphore
    }
}

/// How many connections of a pool can be used by writers at the same time. In a
/// pool that is too small to leave any to the others, one writer works at a time.
fn places(connections: u32) -> usize {
    let for_reads = connections.div_ceil(4).max(FEWEST_FOR_READS);
    let for_others = for_reads + FOR_THE_AUDIT;
    connections.saturating_sub(for_others).max(1) as usize
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "tenant_writers_tests.rs"]
mod tenant_writers_tests;
