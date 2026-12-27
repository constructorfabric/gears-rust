//! The writers of tenants that can be inside a database transaction at the same
//! time.
//!
//! The writers of a tenant take turns on its write row, see [`with_tenant_write`]. A
//! writer that waits for the row holds a connection of the pool. A bulk change of one
//! tenant could so take every connection, and then all other tenants wait too.
//! Therefore only [`WRITERS_PER_TENANT`] writers of a tenant open a transaction.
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
//! turn to a task of its own. [`TenantWriters::finish`] waits for these tasks
//! when the process stops, as long as somebody waits for their answer.
//!
//! Every caller gets an answer. The wait for a lock in the database is limited to
//! [`LONGEST_WAIT`], and the whole transaction with its repetitions to
//! [`LONGEST_WRITE`]. The server knows a limit too, and ends a statement that takes
//! too long. That limit is a little below, but it counts from the beginning of each
//! statement. One that begins late, after 50 seconds for example, can go on until
//! 104. What is left of a transaction then is rolled back.
//!
//! A COMMIT has no such limit. The server lets one that waits for a synchronous
//! standby wait, and a server whose host is gone ends nothing at all.
//!
//! After [`LONGEST_WRITE`] the caller has its answer in any case, and the tenant its
//! turn in this process. Its write row is free only when the transaction is over, so
//! the next writer can still wait there for [`LONGEST_WAIT`] and give up. The
//! connection is not back before that either, and so its place in the pool is not
//! free: the next writer would take a connection that belongs to the reads. The
//! place comes back with the connection. For a host that is gone this is when the
//! operating system closes the connection, which can take many minutes, or for ever
//! when nothing was on its way.
//!
//! When a transaction ends without an answer, it matters how far it was. Before
//! its COMMIT nothing was changed. After it nobody knows, and the caller, the
//! audit line and the log say so. If the answer to the COMMIT comes later, one more
//! line in the log says what it was.
//!
//! Every transaction that calls [`lock_tenant_writes`] goes through
//! [`write_in_turn`]: the writes to user groups and to the records of user deletions,
//! and the soft and the hard deletion of a tenant. No caller has a turn already when
//! it asks for one.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveValue, DbErr, EntityTrait};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use toolkit::api::{current_request_id, with_request_id};
use toolkit_db::secure::{
    DbTx, SecureEntityExt, SecureInsertExt, SecureOnConflict, TxConfig, TxIsolationLevel,
};
use toolkit_security::AccessScope;
use tracing::instrument::WithSubscriber;
use tracing::{Instrument, error, warn};
use uuid::Uuid;

use super::AmDbProvider;
use super::helpers::{
    MAX_SERIALIZABLE_ATTEMPTS, TxError, entity_to_model, id_eq, map_retry_result, map_scope_to_tx,
};
use crate::domain::after_commit::CommitOutcome;
use crate::domain::error::{DomainError, UnfinishedChange};
use crate::domain::metrics::{AM_TENANT_WRITE_WAIT, emit_histogram_value};
use crate::domain::tenant::model::TenantStatus;
use crate::infra::error_conv::{
    DbFailure, is_lock_timeout, is_outage, is_serialization_failure, is_statement_timeout,
};
use crate::infra::storage::entity::{tenants, user_group_write_state};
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
/// fails. It is a proposal for the time after which the request can be repeated,
/// and no promise: somebody who has a turn can need up to [`LONGEST_WRITE`].
///
/// A writer that has its turn waits as long for each lock in the database. There
/// it waits for the other writer of this process, for one of another process, or
/// for somebody who works on the database by hand.
///
/// It does not limit the wait for a connection. That one happens with the turn
/// too, and the `acquire_timeout` of the pool ends it, after 30 seconds by
/// default. A writer that gave up earlier would not leave the queue of the pool,
/// and the next one would stand there beside it.
const LONGEST_WAIT: Duration = Duration::from_secs(10);

/// How long a whole write can take, from its turn to the answer to its COMMIT:
/// the waits for a connection and for locks, and every repetition. Then the caller
/// gets an answer, see the module docs for the connection.
const LONGEST_WRITE: Duration = Duration::from_mins(1);

/// When the server ends a statement, in a write that can take `longest_write`. The
/// rest of the time is for its answer and for the ROLLBACK.
fn longest_statement(longest_write: Duration) -> Duration {
    longest_write / 10 * 9
}

const _: () = assert!(LONGEST_WAIT.as_secs() < LONGEST_WRITE.as_secs());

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
/// transaction has committed, and also when nobody knows whether it has. For most
/// changes there is nothing, because the outbox has their audit event.
///
/// # Errors
///
/// * [`DomainError::ServiceUnavailable`] when too many other writers are waiting,
///   when somebody else holds a lock for more than [`LONGEST_WAIT`], or when the
///   write is not over after [`LONGEST_WRITE`]. Nothing was changed.
/// * [`DomainError::outcome_unknown`] when the answer to the COMMIT got lost.
/// * Any error of `op`, and those of the database as they are.
pub(super) async fn write_in_turn<F, T>(
    db: &AmDbProvider,
    tenant_id: Uuid,
    config: TxConfig,
    op: F,
    after_commit: impl FnOnce(&T, CommitOutcome) + Send + 'static,
) -> Result<T, TxError>
where
    F: Fn() -> TenantWrite<T> + Send + Sync + 'static,
    T: Send + 'static,
{
    let pool = db.db();
    let longest_statement = longest_statement(db.writers.longest_write);
    let made = Made::default();
    let (of_the_attempt, until_refused) = (made.clone(), made.clone());
    let transaction = async move {
        let until = Instant::now() + longest_statement;
        pool.transaction_with_retry_max(
            config,
            MAX_SERIALIZABLE_ATTEMPTS,
            |err| until_refused.refused_by(err),
            move |tx| {
                let write = op();
                let made = of_the_attempt.clone();
                Box::pin(async move {
                    let write = async {
                        // They end with the transaction, so each attempt sets them.
                        tx.set_lock_timeout(LONGEST_WAIT).await?;
                        let left = until.saturating_duration_since(Instant::now());
                        tx.set_statement_timeout(left).await?;
                        write(tx).await
                    };
                    made.by(write).await
                })
            },
        )
        .await
    };
    db.writers
        .run(tenant_id, made, transaction, after_commit)
        .await
}

/// Run `op`, a change to the user groups of one tenant, in a transaction that
/// waits for every other such transaction of the tenant.
///
/// The transaction takes the tenant's write row first and requires the tenant
/// to be active before it calls `op`. It is `READ COMMITTED`: a writer that
/// waited for the row must read what the previous writer committed. Under
/// `SERIALIZABLE` it would abort instead, and a few parallel writers would use
/// up the attempts.
///
/// Retryable contention starts the whole transaction again, so `op` may run
/// more than once.
///
/// A waiting transaction holds a connection of the pool. So most writers wait in
/// this process and before their transaction, and a transaction that has begun
/// ends without its caller too, see the module docs.
///
/// # Errors
///
/// * [`DomainError::NotFound`] when the tenant does not exist.
/// * [`DomainError::TenantNotActive`] when the tenant is not active.
/// * [`DomainError::ServiceUnavailable`] when too many other writers are waiting,
///   in the tenant or in the process, or when the row stays locked for too long.
/// * Any error of `op`, or a database error mapped as in
///   [`super::helpers::with_serializable_retry`].
pub(super) async fn with_tenant_write<F, T>(
    db: &AmDbProvider,
    tenant_id: Uuid,
    op: F,
) -> Result<T, DomainError>
where
    F: Fn() -> TenantWrite<T> + Send + Sync + 'static,
    T: Send + 'static,
{
    let result = tenant_write(db, tenant_id, true, op, |_, _| {}).await;
    map_retry_result(db.db().backend(), result)
}

/// As [`with_tenant_write`] in a tenant of any status, for a change that ends
/// what was started while the tenant was active and gives nobody access.
///
/// # Errors
///
/// The errors of [`with_tenant_write`], except the one for a tenant that is not
/// active.
pub(super) async fn with_tenant_cleanup<F, T>(
    db: &AmDbProvider,
    tenant_id: Uuid,
    op: F,
) -> Result<T, DomainError>
where
    F: Fn() -> TenantWrite<T> + Send + Sync + 'static,
    T: Send + 'static,
{
    with_audited_tenant_cleanup(db, tenant_id, op, |_, _| {}).await
}

/// As [`with_tenant_cleanup`], for a change whose audit line does not come from
/// the outbox. `after_commit` gets the result of `op`, see [`write_in_turn`].
///
/// # Errors
///
/// The errors of [`with_tenant_cleanup`].
pub(super) async fn with_audited_tenant_cleanup<F, T>(
    db: &AmDbProvider,
    tenant_id: Uuid,
    op: F,
    after_commit: impl FnOnce(&T, CommitOutcome) + Send + 'static,
) -> Result<T, DomainError>
where
    F: Fn() -> TenantWrite<T> + Send + Sync + 'static,
    T: Send + 'static,
{
    let result = tenant_write(db, tenant_id, false, op, after_commit).await;
    map_retry_result(db.db().backend(), result)
}

/// As [`with_tenant_cleanup`], for a caller that has to tell the errors of the
/// database apart. It passes the result on to [`map_retry_result`].
///
/// # Errors
///
/// The errors of [`with_tenant_cleanup`], those of the database as they are.
pub(super) async fn unclassified_tenant_cleanup<F, T>(
    db: &AmDbProvider,
    tenant_id: Uuid,
    op: F,
) -> Result<T, TxError>
where
    F: Fn() -> TenantWrite<T> + Send + Sync + 'static,
    T: Send + 'static,
{
    tenant_write(db, tenant_id, false, op, |_, _| {}).await
}

async fn tenant_write<F, T>(
    db: &AmDbProvider,
    tenant_id: Uuid,
    needs_active_tenant: bool,
    op: F,
    after_commit: impl FnOnce(&T, CommitOutcome) + Send + 'static,
) -> Result<T, TxError>
where
    F: Fn() -> TenantWrite<T> + Send + Sync + 'static,
    T: Send + 'static,
{
    let config = TxConfig::with_isolation(TxIsolationLevel::ReadCommitted);
    let write = move || -> TenantWrite<_> {
        let change = op();
        Box::new(move |tx: &DbTx<'_>| {
            Box::pin(async move {
                lock_tenant_writes(tx, tenant_id).await?;
                let status = tenant_status(tx, tenant_id).await?;
                if needs_active_tenant && status != TenantStatus::Active {
                    return Err(DomainError::TenantNotActive { tenant_id, status }.into());
                }
                change(tx).await
            })
        })
    };
    write_in_turn(db, tenant_id, config, write, after_commit).await
}

/// Update the write row of the tenant, or insert it for the first write. The
/// row stays locked until the transaction ends, so the next writer of the
/// tenant waits here. The number in the row grows by one, see
/// [`write_revision`].
///
/// The transaction runs in [`write_in_turn`], because it holds a connection while
/// it waits.
///
/// This must be the first statement of the transaction. On `SQLite` a
/// transaction that starts with a read fails at once when it wants to write
/// while another connection writes, without the busy timeout. The hard deletion
/// of a tenant is the exception: it must read first whether there is a tenant,
/// and repeats the transaction after such a failure.
///
/// # Errors
///
/// [`DomainError::NotFound`] when the tenant does not exist.
pub(super) async fn lock_tenant_writes(tx: &DbTx<'_>, tenant_id: Uuid) -> Result<(), TxError> {
    use sea_orm::sea_query::ExprTrait;
    let stored_revision = Expr::col((
        user_group_write_state::Entity,
        user_group_write_state::Column::Revision,
    ));
    let on_conflict = SecureOnConflict::<user_group_write_state::Entity>::columns([
        user_group_write_state::Column::TenantId,
    ])
    .value(
        user_group_write_state::Column::Revision,
        stored_revision.add(1_i64),
    )
    .map_err(map_scope_to_tx)?;
    let row = user_group_write_state::ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        revision: ActiveValue::Set(1),
    };
    user_group_write_state::Entity::insert(row)
        .secure()
        .scope_unchecked(&AccessScope::for_tenant(tenant_id))
        .map_err(map_scope_to_tx)?
        .on_conflict(on_conflict)
        .exec(tx)
        .await
        .map_err(|err| {
            if err.is_foreign_key_violation() {
                tenant_not_found(tenant_id).into()
            } else {
                map_scope_to_tx(err)
            }
        })?;
    Ok(())
}

/// The number of the last write to the user groups of the tenant, 0 before the
/// first one. After [`lock_tenant_writes`] it is the number of this transaction.
///
/// The writers of a tenant take turns. So whoever reads a number sees everything
/// that was written up to it, and nothing with a higher one.
pub(super) async fn write_revision(tx: &DbTx<'_>, tenant_id: Uuid) -> Result<i64, TxError> {
    let row = user_group_write_state::Entity::find()
        .secure()
        .scope_with(&AccessScope::for_tenant(tenant_id))
        .one(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(row.map_or(0, |row| row.revision))
}

async fn tenant_status(tx: &DbTx<'_>, tenant_id: Uuid) -> Result<TenantStatus, TxError> {
    let tenant = tenants::Entity::find()
        .secure()
        .scope_with(&AccessScope::allow_all())
        .filter(id_eq(tenant_id))
        .one(tx)
        .await
        .map_err(map_scope_to_tx)?
        .ok_or_else(|| tenant_not_found(tenant_id))?;
    Ok(entity_to_model(tenant)?.status)
}

fn tenant_not_found(tenant_id: Uuid) -> DomainError {
    DomainError::NotFound {
        detail: format!("tenant {tenant_id} not found"),
        resource: tenant_id.to_string(),
    }
}

/// What the body of a transaction has made. It is there from the end of the body
/// until somebody has taken it, or the database has refused the COMMIT. So when
/// it is there and the transaction has no answer, the COMMIT may have arrived.
struct Made<T> {
    made: Arc<Mutex<Option<T>>>,
    /// The caller has its answer. No body may make anything any more.
    given_up: CancellationToken,
}

impl<T> Default for Made<T> {
    fn default() -> Self {
        Self {
            made: Arc::default(),
            given_up: CancellationToken::new(),
        }
    }
}

impl<T> Clone for Made<T> {
    fn clone(&self) -> Self {
        Self {
            made: Arc::clone(&self.made),
            given_up: self.given_up.clone(),
        }
    }
}

impl<T> Made<T> {
    /// Run the body of a transaction and keep what it has made. It ends with an
    /// error, and the transaction with a ROLLBACK, when the write is given up.
    async fn by(&self, body: impl Future<Output = Result<T, TxError>>) -> Result<(), TxError> {
        let made = self.given_up.run_until_cancelled(body).await;
        // The body goes first, and can end in the moment in which it is given up.
        let Some(made) = made.filter(|_| !self.given_up.is_cancelled()) else {
            return Err(time_is_up().into());
        };
        self.put(made?);
        Ok(())
    }

    fn put(&self, made: T) {
        *self.made.lock() = Some(made);
    }

    fn take(&self) -> Option<T> {
        self.made.lock().take()
    }

    /// Stop the body. When it has come to its end already, this is what it has
    /// made, and the COMMIT is on its way.
    fn give_up(&self) -> Option<T> {
        self.given_up.cancel();
        self.take()
    }

    /// The error of the database in `err`, for the decision whether to repeat the
    /// transaction. When the database has answered, nothing of this attempt is
    /// left. A write that was given up is not repeated.
    fn refused_by<'a>(&self, err: &'a TxError) -> Option<&'a DbErr> {
        let err = err.db_err().filter(|_| !self.given_up.is_cancelled());
        if err.is_some_and(|err| !is_outage(err)) {
            self.take();
        }
        err
    }
}

/// See the module docs.
pub(super) struct TenantWriters {
    per_tenant: usize,
    /// Only the writers themselves keep the semaphore of a tenant alive.
    tenants: Mutex<HashMap<Uuid, Weak<Semaphore>>>,
    /// For the writers of all tenants.
    places: Arc<Semaphore>,
    longest_wait: Duration,
    longest_write: Duration,
    /// The writes that have begun and have not told how they ended.
    unanswered: TaskTracker,
}

/// The permission to open a write transaction. Each part of it ends when it is
/// dropped.
#[derive(Debug)]
struct Turn {
    /// For a connection of the pool.
    place: OwnedSemaphorePermit,
    in_tenant: OwnedSemaphorePermit,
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
        let cause = match self {
            Self::Tenant => Some(Box::new(UnfinishedChange::TenantBusy) as _),
            Self::Pool => None,
        };
        DomainError::ServiceUnavailable {
            detail: detail.to_owned(),
            retry_after: Some(longest_wait),
            cause,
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
            longest_write: LONGEST_WRITE,
            unanswered: TaskTracker::new(),
        }
    }

    /// The same limits, and this one instead of [`LONGEST_WRITE`].
    pub(super) fn with_longest_write(self, longest_write: Duration) -> Self {
        Self {
            longest_write,
            ..self
        }
    }

    /// Run `transaction`, a write of the tenant, when it is its turn. `made` is
    /// what it leaves there, see [`Made`].
    ///
    /// The transaction has a task of its own, and the turn ends with it. When the
    /// caller goes away, the transaction goes on, and its error goes to the log. A
    /// caller that goes away while it still waits for its turn leaves the queue,
    /// and the transaction never begins.
    ///
    /// When the time is over, the caller gets its answer and the tenant its turn.
    /// The transaction is not dropped: it knows when its connection is back, and
    /// keeps its place until then.
    ///
    /// `after_commit` belongs to the same task and has the turn too. It is called
    /// when the transaction has succeeded, and when nobody knows whether it has.
    ///
    /// The task has the span, the subscriber and the request ID of the caller:
    /// the audit events of a deleted user are made inside the transaction. A
    /// panic of the transaction is resumed in the caller.
    ///
    /// # Errors
    ///
    /// * [`DomainError::ServiceUnavailable`] without a turn in time, when the
    ///   database has ended the wait for a lock, and when the time of the
    ///   transaction was over before its COMMIT.
    /// * [`DomainError::outcome_unknown`] when the answer to the COMMIT got lost,
    ///   and when the process has ended the task.
    /// * Any other error of `transaction`, as it is.
    async fn run<T: Send + 'static>(
        &self,
        tenant_id: Uuid,
        made: Made<T>,
        transaction: impl Future<Output = Result<(), TxError>> + Send + 'static,
        after_commit: impl FnOnce(&T, CommitOutcome) + Send + 'static,
    ) -> Result<T, TxError> {
        let Turn { place, in_tenant } = self.turn(tenant_id).await?;
        let (longest_wait, longest_write) = (self.longest_wait, self.longest_write);
        let (tell, told) = oneshot::channel();
        let unanswered = self.unanswered.token();
        let task = async move {
            let mut transaction = std::pin::pin!(transaction);
            let begin = Instant::now();
            let ended = tokio::time::timeout(longest_write, &mut transaction).await;
            let hangs = ended.is_err();
            let made = if hangs { made.give_up() } else { made.take() };
            let commit_hangs = hangs && made.is_some();
            let result = match conclude(tenant_id, longest_wait, begin.elapsed(), ended.ok(), made)
            {
                Ok((made, outcome)) => {
                    after_commit(&made, outcome);
                    match outcome {
                        CommitOutcome::Done => Ok(made),
                        CommitOutcome::Unknown => Err(DomainError::outcome_unknown().into()),
                    }
                }
                Err(err) => Err(err),
            };
            drop(in_tenant);
            let taken = hangs.then_some(place);
            if let Err(Err(unheard)) = tell.send(result) {
                report_unheard(tenant_id, &unheard);
            }
            // From here on nobody waits for this task, a stop neither.
            drop(unanswered);
            if let Some(_place) = taken {
                let ended = transaction.await;
                if commit_hangs {
                    report_late_answer(tenant_id, begin.elapsed(), &ended);
                }
            }
        };
        let task = with_request_id(current_request_id(), task);
        let task = task.in_current_span().with_current_subscriber();
        let task = tokio::spawn(task);
        if let Ok(result) = told.await {
            return result;
        }
        // The task has ended on the way: it panicked, or the runtime is stopping.
        match task.await.map_err(tokio::task::JoinError::try_into_panic) {
            Err(Ok(panic)) => std::panic::resume_unwind(panic),
            _ => Err(DomainError::outcome_unknown().into()),
        }
    }

    /// Wait until every write that has begun has told how it ended. `false` when some
    /// have not at `until`.
    ///
    /// A write that was given up counts as told, although its COMMIT can still hang:
    /// the caller has its answer, and the log says that nobody knows more.
    pub(super) async fn finish(&self, until: Instant) -> bool {
        self.unanswered.close();
        tokio::time::timeout_at(until, self.unanswered.wait())
            .await
            .is_ok()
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
        Ok(Turn { place, in_tenant })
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

/// The answer for a write that was given up before its COMMIT.
fn time_is_up() -> DomainError {
    DomainError::ServiceUnavailable {
        detail: "the database did not carry out the change in time; nothing was changed".to_owned(),
        retry_after: Some(LONGEST_WAIT),
        cause: Some(Box::new(UnfinishedChange::TimeIsUp)),
    }
}

/// What has become of a transaction `after` this time. `ended` is `None` when its
/// time was over, and `made` is what its body has made, if nobody can say that it
/// is gone.
fn conclude<T>(
    tenant_id: Uuid,
    longest_wait: Duration,
    after: Duration,
    ended: Option<Result<(), TxError>>,
    made: Option<T>,
) -> Result<(T, CommitOutcome), TxError> {
    let Some(made) = made else {
        return Err(match ended {
            Some(Err(TxError::Db(err))) if is_lock_timeout(&err) => {
                warn!(
                    target: "am.db",
                    %tenant_id,
                    "a change waited too long for a lock in the database; another change of this \
                     process or of another one is slow, or a session by hand holds it"
                );
                Limit::Tenant.exceeded(longest_wait).into()
            }
            // The server gives up first, if it is there.
            Some(Err(TxError::Db(err))) if !is_statement_timeout(&err) => TxError::Db(err),
            Some(Err(TxError::Domain(err))) => err.into(),
            Some(Ok(())) => DomainError::internal("a committed change has made nothing").into(),
            Some(Err(TxError::Db(_))) | None => {
                warn!(
                    target: "am.db",
                    %tenant_id,
                    after_secs = after.as_secs(),
                    "a change was given up, because the database did not carry it out in time; \
                     nothing was changed"
                );
                time_is_up().into()
            }
        });
    };
    let failure = match &ended {
        Some(Ok(())) => return Ok((made, CommitOutcome::Done)),
        Some(Err(TxError::Db(err))) => DbFailure::of(err).to_string(),
        Some(Err(TxError::Domain(err))) => err.for_log().to_string(),
        None => "timeout".to_owned(),
    };
    error!(
        target: "am.db",
        %tenant_id,
        failure,
        "the answer of the database to a COMMIT got lost, and nobody knows whether the change was \
         made"
    );
    Ok((made, CommitOutcome::Unknown))
}

/// Leave one line about the end of a COMMIT that was given up. The line of
/// [`conclude`] has said that nobody knows what becomes of it.
fn report_late_answer(tenant_id: Uuid, after: Duration, ended: &Result<(), TxError>) {
    let (what, failure) = match ended {
        Ok(()) => ("has succeeded, and the change was made", None),
        Err(TxError::Db(err)) if is_outage(err) => (
            "has lost its connection, and nobody knows whether the change was made",
            Some(DbFailure::of(err).to_string()),
        ),
        Err(TxError::Db(err)) => (
            "has failed, and nothing was changed",
            Some(DbFailure::of(err).to_string()),
        ),
        Err(TxError::Domain(err)) => (
            "has failed, and nothing was changed",
            Some(err.for_log().to_string()),
        ),
    };
    warn!(
        target: "am.db",
        %tenant_id,
        after_secs = after.as_secs(),
        failure,
        "a COMMIT without an answer in time {what}"
    );
}

/// Leave one line about the error of a write whose caller has gone. A write
/// without an end has one with the tenant already.
fn report_unheard(tenant_id: Uuid, err: &TxError) {
    let (reason, is_broken) = match err {
        // Not as a domain error: the translation writes a line too, without the
        // tenant.
        TxError::Db(err) => (
            DbFailure::of(err).to_string(),
            !is_outage(err) && !is_serialization_failure(err),
        ),
        TxError::Domain(err) if err.unfinished_change().is_some() => return,
        TxError::Domain(err) => (
            err.for_log().to_string(),
            matches!(err, DomainError::Internal { .. }),
        ),
    };
    if is_broken {
        error!(
            target: "am.db",
            %tenant_id,
            error = reason,
            "a change has failed after its caller had gone; nothing was changed"
        );
    } else {
        warn!(
            target: "am.db",
            %tenant_id,
            error = reason,
            "a change has failed after its caller had gone; nothing was changed"
        );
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
