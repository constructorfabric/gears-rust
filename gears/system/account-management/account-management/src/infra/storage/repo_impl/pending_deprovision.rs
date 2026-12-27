//! `SeaORM` adapter for [`PendingDeprovisionRepo`] over the
//! `pending_user_deprovisions` table.
//!
//! Every statement on that table runs under `AccessScope::allow_all()`: the
//! entity is `no_tenant` (AM's own bookkeeping, see its module docs), and
//! `UserService::delete_user` has already authorized the request before it
//! touches the record. The sweep has no request.
//!
//! Every step of a deletion runs under the write row of its tenant, like the
//! writes to user groups. An addition to a group checks under the same row that
//! no deletion of the user is recorded, so either the addition sees the record
//! or the deletion starts after the link was committed.
//!
//! Two changes do without the row, and leave out a record that somebody else has
//! locked. `delete_expired` removes records of many tenants, and an addition that
//! could miss one of them is past its deadline. `postpone` changes only the place
//! in the queue of the sweep.
//!
//! The times are those of the database, so replicas with different clocks agree
//! on them.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sea_orm::sea_query::{Expr, ExprTrait, Func, Query, SelectStatement, SimpleExpr};
use sea_orm::{
    ActiveValue, ColumnTrait, Condition, DbBackend, EntityTrait, FromQueryResult, Order,
    QueryFilter, QueryOrder, QuerySelect,
};
use time::OffsetDateTime;
use toolkit_db::outbox::Outbox;
use toolkit_db::secure::{
    DBRunner, DbTx, SecureDeleteExt, SecureEntityExt, SecureInsertExt, SecureOnConflict,
    SecureUpdateExt,
};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::AmDbProvider;
use super::clock::{database_now, database_time, instant, is_older};
use super::helpers::{TxError, map_scope_err, map_scope_to_tx, without_locked_rows};
use super::tenant_writers::{
    TenantWrite, with_audited_tenant_cleanup, with_tenant_cleanup, with_tenant_write,
};
use super::user_group_membership::delete_links_of_user;
use crate::domain::after_commit::{AfterCommit, CommitOutcome};
use crate::domain::error::DomainError;
use crate::domain::tenant::model::TenantStatus;
use crate::domain::user::pending_deprovision::{
    AttemptId, Confirmation, DeletionBacklog, DeletionPhase, PendingDeletion,
    PendingDeprovisionRepo, SETTLE_AFTER,
};
use crate::domain::user_group::audit::{AuditActor, RequestedBy};
use crate::infra::storage::entity::pending_user_deprovisions::{
    ActiveModel, Column, Entity, Model,
};
use crate::infra::storage::entity::tenants;

/// `SeaORM` repository adapter for [`PendingDeprovisionRepo`].
pub struct PendingDeprovisionRepoImpl {
    db: Arc<AmDbProvider>,
    outbox: Arc<Outbox>,
}

impl PendingDeprovisionRepoImpl {
    /// `outbox` takes the audit events, see
    /// [`crate::infra::user_group::outbox`].
    #[must_use]
    pub fn new(db: Arc<AmDbProvider>, outbox: Arc<Outbox>) -> Self {
        Self { db, outbox }
    }

    fn backend(&self) -> DbBackend {
        self.db.db().backend()
    }
}

/// For a transaction whose result says whether it has changed the record.
fn if_changed(after_commit: AfterCommit) -> impl FnOnce(&bool, CommitOutcome) + Send + 'static {
    move |changed, commit| {
        if *changed {
            after_commit(commit);
        }
    }
}

#[async_trait]
impl PendingDeprovisionRepo for PendingDeprovisionRepoImpl {
    async fn begin(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        attempt: AttemptId,
        requested_by: &RequestedBy,
    ) -> Result<(), DomainError> {
        let backend = self.backend();
        let requested_by = requested_by.clone();
        with_tenant_write(&self.db, tenant_id, move || {
            let requested_by = requested_by.clone();
            Box::new(move |tx: &DbTx<'_>| {
                Box::pin(async move {
                    let now = database_time(tx, backend, tenant_id).await?;
                    let requested_by = Some(requested_by);
                    let row = ActiveModel {
                        attempt_id: ActiveValue::Set(Some(attempt.0)),
                        ..new_row(
                            tenant_id,
                            user_id,
                            DeletionPhase::Pending,
                            requested_by,
                            now,
                        )
                    };
                    // Without the time of an earlier confirmation: the same id can
                    // come back, and this deletion is confirmed on its own.
                    let on_conflict = on_key()
                        .update_columns([
                            Column::State,
                            Column::AttemptId,
                            Column::ActorId,
                            Column::ActorType,
                            Column::ActorTenantId,
                            Column::CorrelationId,
                            Column::UpdatedAt,
                            Column::ConfirmedAt,
                        ])
                        .map_err(map_scope_to_tx)?;
                    upsert(tx, row, on_conflict).await
                })
            })
        })
        .await
    }

    async fn find(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
    ) -> Result<Option<PendingDeletion>, DomainError> {
        let conn = self.db.conn()?;
        load(&conn, tenant_id, user_id)
            .await
            .map_err(TxError::into_domain)
    }

    async fn refused(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        attempt: AttemptId,
    ) -> Result<bool, DomainError> {
        with_tenant_cleanup(&self.db, tenant_id, move || {
            Box::new(move |tx: &DbTx<'_>| {
                Box::pin(async move {
                    let refused = key(tenant_id, user_id)
                        .add(in_phase(DeletionPhase::Pending))
                        .add(Column::AttemptId.eq(attempt.0));
                    delete(tx, refused).await
                })
            })
        })
        .await
    }

    async fn confirmed(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        requested_by: Option<RequestedBy>,
        after_commit: AfterCommit,
    ) -> Result<Confirmation, DomainError> {
        let backend = self.backend();
        let outbox = Arc::clone(&self.outbox);
        // The confirmation, and whether it is the first one of this deletion.
        let confirm = move || -> TenantWrite<_> {
            let (outbox, requested_by) = (Arc::clone(&outbox), requested_by.clone());
            Box::new(move |tx: &DbTx<'_>| {
                Box::pin(async move {
                    let by = requested_by.as_ref();
                    delete_links_of_user(tx, &outbox, tenant_id, user_id, by).await?;
                    let recorded = load(tx, tenant_id, user_id).await?.map(|row| row.phase);
                    if recorded == Some(DeletionPhase::Completed) {
                        return Ok((Confirmation::CompletedBefore, false));
                    }
                    let now = database_time(tx, backend, tenant_id).await?;
                    let row = ActiveModel {
                        confirmed_at: ActiveValue::Set(Some(now)),
                        ..new_row(
                            tenant_id,
                            user_id,
                            DeletionPhase::Confirmed,
                            requested_by,
                            now,
                        )
                    };
                    let first_confirmation = Expr::col((Entity, Column::ConfirmedAt)).if_null(now);
                    let on_conflict = on_key()
                        .update_columns([Column::State, Column::UpdatedAt])
                        .and_then(|set| set.value(Column::ConfirmedAt, first_confirmation))
                        .map_err(map_scope_to_tx)?;
                    upsert(tx, row, on_conflict).await?;
                    let is_first = recorded != Some(DeletionPhase::Confirmed);
                    Ok((Confirmation::CleanupFollows, is_first))
                })
            })
        };
        let audit = if_changed(after_commit);
        let audit = move |(_, first): &(Confirmation, bool), commit| audit(first, commit);
        let confirmed = with_audited_tenant_cleanup(&self.db, tenant_id, confirm, audit).await?;
        Ok(confirmed.0)
    }

    async fn completed(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        after_commit: AfterCommit,
    ) -> Result<bool, DomainError> {
        let backend = self.backend();
        let complete = move || -> TenantWrite<_> {
            Box::new(move |tx: &DbTx<'_>| {
                Box::pin(async move {
                    let now = database_time(tx, backend, tenant_id).await?;
                    let completed = DeletionPhase::Completed.as_smallint();
                    let updated = Entity::update_many()
                        .col_expr(Column::State, Expr::value(completed))
                        .col_expr(Column::UpdatedAt, Expr::value(now))
                        .filter(key(tenant_id, user_id).add(in_phase(DeletionPhase::Confirmed)))
                        .secure()
                        .scope_with(&AccessScope::allow_all())
                        .exec(tx)
                        .await
                        .map_err(map_scope_to_tx)?;
                    Ok(updated.rows_affected > 0)
                })
            })
        };
        let audit = if_changed(after_commit);
        with_audited_tenant_cleanup(&self.db, tenant_id, complete, audit).await
    }

    async fn unfinished(
        &self,
        phase: DeletionPhase,
        idle_for: Duration,
        limit: u64,
    ) -> Result<Vec<PendingDeletion>, DomainError> {
        let conn = self.db.conn()?;
        let backend = self.backend();
        let idle = Condition::all()
            .add(in_phase(phase))
            .add(is_older(backend, Column::UpdatedAt, idle_for))
            .add(of_existing_tenants());
        let rows = Entity::find()
            .order_by(instant(backend, Column::UpdatedAt), Order::Asc)
            .order_by_asc(Column::TenantId)
            .order_by_asc(Column::UserId)
            .secure()
            .scope_with(&AccessScope::allow_all())
            .filter(idle)
            .limit(limit)
            .all(&conn)
            .await
            .map_err(map_scope_err)?;
        rows.iter().map(entity_to_model).collect()
    }

    async fn not_deleted(
        &self,
        row: &PendingDeletion,
        after_commit: AfterCommit,
    ) -> Result<bool, DomainError> {
        let row = row.clone();
        let tenant_id = row.tenant_id;
        let forget = move || -> TenantWrite<_> {
            let row = row.clone();
            Box::new(move |tx: &DbTx<'_>| {
                Box::pin(async move {
                    if load(tx, row.tenant_id, row.user_id).await?.as_ref() != Some(&row) {
                        return Ok(false);
                    }
                    delete(tx, key(row.tenant_id, row.user_id)).await
                })
            })
        };
        let audit = if_changed(after_commit);
        with_audited_tenant_cleanup(&self.db, tenant_id, forget, audit).await
    }

    /// Without the write row of the tenant: the sweep failed because of that row
    /// often enough.
    async fn postpone(&self, row: &PendingDeletion) -> Result<(), DomainError> {
        let backend = self.backend();
        let unchanged = unchanged(backend, row);
        let free = Query::select()
            .column(Column::UserId)
            .from(Entity)
            .cond_where(unchanged.clone())
            .to_owned();
        let free = Column::UserId.in_subquery(without_locked_rows(free));
        let conn = self.db.conn()?;
        Entity::update_many()
            .col_expr(Column::UpdatedAt, database_now(backend))
            .filter(unchanged.add(free))
            .secure()
            .scope_with(&AccessScope::allow_all())
            .exec(&conn)
            .await
            .map_err(map_scope_err)?;
        Ok(())
    }

    async fn delete_expired(&self, limit: u64) -> Result<u64, DomainError> {
        let backend = self.backend();
        let expired = Condition::all()
            .add(in_phase(DeletionPhase::Completed))
            .add(is_older(backend, Column::ConfirmedAt, SETTLE_AFTER));
        let batch = Query::select()
            .columns([Column::TenantId, Column::UserId])
            .from(Entity)
            .cond_where(expired.clone())
            .order_by_expr(instant(backend, Column::ConfirmedAt), Order::Asc)
            .limit(limit)
            .to_owned();
        let batch = without_locked_rows(batch);
        let key = Expr::tuple([Expr::col(Column::TenantId), Expr::col(Column::UserId)]);
        let conn = self.db.conn()?;
        let deleted = Entity::delete_many()
            // The condition is there twice, so that both parts find the rows
            // through the index. Postgres checks it again for a row that another
            // transaction has changed meanwhile, and that can be a new attempt to
            // delete the user.
            .filter(expired.add(key.in_subquery(batch)))
            .secure()
            .scope_with(&AccessScope::allow_all())
            .exec(&conn)
            .await
            .map_err(map_scope_err)?;
        Ok(deleted.rows_affected)
    }

    async fn backlog(&self) -> Result<DeletionBacklog, DomainError> {
        let conn = self.db.conn()?;
        let phases = Entity::find()
            .secure()
            .scope_with(&AccessScope::allow_all())
            .filter(Condition::all().add(of_existing_tenants()))
            .project_all(&conn, |rows| {
                rows.select_only()
                    .column(Column::State)
                    .column_as(Column::UserId.count(), "deletions")
                    .column_as(Column::CreatedAt.min(), "oldest")
                    .group_by(Column::State)
                    .into_model::<PhaseBacklog>()
            })
            .await
            .map_err(map_scope_err)?;
        let mut backlog = DeletionBacklog::default();
        for PhaseBacklog {
            state,
            deletions,
            oldest,
        } in phases
        {
            let deletions = u64::try_from(deletions).unwrap_or_default();
            match decode_phase(state)? {
                DeletionPhase::Pending => backlog.pending = deletions,
                DeletionPhase::Confirmed => backlog.confirmed = deletions,
                DeletionPhase::Completed => {
                    backlog.completed = deletions;
                    continue;
                }
            }
            let earlier = backlog.oldest_unfinished.is_none_or(|known| oldest < known);
            if earlier {
                backlog.oldest_unfinished = Some(oldest);
            }
        }
        Ok(backlog)
    }
}

#[derive(FromQueryResult)]
struct PhaseBacklog {
    state: i16,
    deletions: i64,
    oldest: OffsetDateTime,
}

/// `tenant_id = $1 AND user_id = $2` — the primary key.
fn key(tenant_id: Uuid, user_id: Uuid) -> Condition {
    Condition::all()
        .add(Column::TenantId.eq(tenant_id))
        .add(Column::UserId.eq(user_id))
}

/// The record if nothing has happened to it since it was read as `row`. Every step
/// of the deletion changes one of these.
fn unchanged(backend: DbBackend, row: &PendingDeletion) -> Condition {
    let attempt = match row.attempt_id {
        Some(AttemptId(attempt)) => Column::AttemptId.eq(attempt),
        None => Column::AttemptId.is_null(),
    };
    let updated_at = Expr::value(row.updated_at);
    let updated_at = match backend {
        DbBackend::Sqlite => Func::cust("julianday").arg(updated_at).into(),
        _ => updated_at,
    };
    key(row.tenant_id, row.user_id)
        .add(in_phase(row.phase))
        .add(attempt)
        .add(instant(backend, Column::UpdatedAt).eq(updated_at))
}

fn in_phase(phase: DeletionPhase) -> SimpleExpr {
    Column::State.eq(phase.as_smallint())
}

/// The records of a deleted tenant wait for its hard deletion.
fn of_existing_tenants() -> SimpleExpr {
    let existing: SelectStatement = Query::select()
        .column(tenants::Column::Id)
        .from(tenants::Entity)
        .and_where(tenants::Column::Status.ne(TenantStatus::Deleted.as_smallint()))
        .to_owned();
    Column::TenantId.in_subquery(existing)
}

/// Whether a deletion of the user is recorded, in any phase. Under the write
/// row of the tenant the answer holds until the transaction ends.
pub(super) async fn deletion_recorded(
    runner: &impl DBRunner,
    tenant_id: Uuid,
    user_id: Uuid,
) -> Result<bool, TxError> {
    Ok(load(runner, tenant_id, user_id).await?.is_some())
}

async fn load(
    runner: &impl DBRunner,
    tenant_id: Uuid,
    user_id: Uuid,
) -> Result<Option<PendingDeletion>, TxError> {
    let row = Entity::find()
        .filter(key(tenant_id, user_id))
        .secure()
        .scope_with(&AccessScope::allow_all())
        .one(runner)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(row.as_ref().map(entity_to_model).transpose()?)
}

/// The first record of a deletion.
fn new_row(
    tenant_id: Uuid,
    user_id: Uuid,
    phase: DeletionPhase,
    requested_by: Option<RequestedBy>,
    now: OffsetDateTime,
) -> ActiveModel {
    let (actor, correlation_id) = match requested_by {
        Some(by) => (Some(by.actor), by.correlation_id),
        None => (None, None),
    };
    let actor_id = actor.as_ref().map(|actor| actor.subject_id);
    let actor_tenant_id = actor.as_ref().map(|actor| actor.subject_tenant_id);
    ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        user_id: ActiveValue::Set(user_id),
        created_at: ActiveValue::Set(now),
        state: ActiveValue::Set(phase.as_smallint()),
        attempt_id: ActiveValue::Set(None),
        actor_id: ActiveValue::Set(actor_id),
        actor_type: ActiveValue::Set(actor.and_then(|actor| actor.subject_type)),
        actor_tenant_id: ActiveValue::Set(actor_tenant_id),
        correlation_id: ActiveValue::Set(correlation_id),
        updated_at: ActiveValue::Set(now),
        confirmed_at: ActiveValue::Set(None),
    }
}

/// What to do when the user has a record already.
fn on_key() -> SecureOnConflict<Entity> {
    SecureOnConflict::columns([Column::TenantId, Column::UserId])
}

async fn upsert(
    tx: &DbTx<'_>,
    row: ActiveModel,
    on_conflict: SecureOnConflict<Entity>,
) -> Result<(), TxError> {
    Entity::insert(row)
        .secure()
        .scope_unchecked(&AccessScope::allow_all())
        .map_err(map_scope_to_tx)?
        .on_conflict(on_conflict)
        .exec(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(())
}

/// Delete the record that `filter` selects. `false` when there is none.
async fn delete(tx: &DbTx<'_>, filter: Condition) -> Result<bool, TxError> {
    let deleted = Entity::delete_many()
        .filter(filter)
        .secure()
        .scope_with(&AccessScope::allow_all())
        .exec(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(deleted.rows_affected > 0)
}

fn decode_phase(state: i16) -> Result<DeletionPhase, DomainError> {
    DeletionPhase::from_smallint(state).ok_or_else(|| {
        DomainError::internal(format!(
            "pending_user_deprovisions.state out-of-domain value: {state}"
        ))
    })
}

/// `None` for a row of a release without these columns. The table has both ids or none.
fn requested_by(row: &Model) -> Option<RequestedBy> {
    Some(RequestedBy {
        actor: AuditActor {
            subject_id: row.actor_id?,
            subject_type: row.actor_type.clone(),
            subject_tenant_id: row.actor_tenant_id?,
        },
        correlation_id: row.correlation_id.clone(),
    })
}

fn entity_to_model(row: &Model) -> Result<PendingDeletion, DomainError> {
    Ok(PendingDeletion {
        tenant_id: row.tenant_id,
        user_id: row.user_id,
        phase: decode_phase(row.state)?,
        attempt_id: row.attempt_id.map(AttemptId),
        requested_by: requested_by(row),
        created_at: row.created_at,
        updated_at: row.updated_at,
        confirmed_at: row.confirmed_at,
    })
}
