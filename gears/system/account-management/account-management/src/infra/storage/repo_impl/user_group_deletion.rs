//! `SeaORM` adapter for [`GroupDeletionRepo`]. The state of a group and its
//! membership revision change only here, and a single group is deleted only here.
//!
//! A deletion is a row of `user_group_operations` without a replay key. Every
//! change of one runs under the write row of its tenant, like the writes to the
//! groups and to their links. So a group has a role, a new member and an end
//! only one after the other, and the second of two attempts to end a deletion
//! finds the outcome of the first.
//! Only its place in the queue of the sweep changes without that row.
//!
//! What a transaction does with the group is decided in the domain, see [`transition`].
//! Here are the lock, the reads and the writes.
//!
//! The times of a deletion are those of the database, so replicas with
//! different clocks agree on its turn in the sweep.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sea_orm::sea_query::{Expr, Query, SimpleExpr};
use sea_orm::{
    ActiveValue, ColumnTrait, Condition, DbBackend, EntityTrait, FromQueryResult, Order,
    QueryFilter, QueryOrder, QuerySelect,
};
use time::OffsetDateTime;
use toolkit_db::outbox::Outbox;
use toolkit_db::secure::{DBRunner, DbTx, SecureDeleteExt, SecureEntityExt, SecureUpdateExt};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::AmDbProvider;
use super::clock::{database_now, database_time, instant, is_older};
use super::helpers::{
    TxError, map_retry_result, map_scope_err, map_scope_to_tx, without_locked_rows,
};
use super::tenant_writers::{unclassified_tenant_cleanup, with_tenant_write};
use super::user_group::{group_key, load_group, visible_group};
use super::user_group_grant_mode::load_mode;
use super::user_group_membership::delete_links_of_group;
use super::user_group_replay::{
    COMPLETED, answer_to_json, find_answer, insert_operation, request_key, still_counts,
    store_answer,
};
use crate::domain::error::DomainError;
use crate::domain::user_group::audit::{AuditActor, GroupAuditEvent, RequestedBy};
use crate::domain::user_group::deletion::model::{
    Attempt, Begun, DeletionOutcome, DeletionRequest, DeletionResult, GroupDeletion,
    GroupDeletionBacklog,
};
use crate::domain::user_group::deletion::repo::GroupDeletionRepo;
use crate::domain::user_group::deletion::transition::{
    self, Beginning, Ending, EndingFacts, GroupChange,
};
use crate::domain::user_group::grants::GrantMode;
use crate::domain::user_group::model::UserGroupModel;
use crate::domain::user_group::replay::{
    ANSWER_LIFETIME, KeyedOperation, RequestIdentity, StoredAnswer,
};
use crate::infra::error_conv::{DbFailure, is_check_violation};
use crate::infra::storage::entity::user_group_operations::{ActiveModel, Column, Entity, Model};
use crate::infra::storage::entity::user_groups;
use crate::infra::user_group::outbox;

/// `user_group_operations.state` of a deletion that is not over.
const UNFINISHED: i16 = 0;

/// `SeaORM` repository adapter for [`GroupDeletionRepo`].
pub struct GroupDeletionRepoImpl {
    db: Arc<AmDbProvider>,
    outbox: Arc<Outbox>,
}

impl GroupDeletionRepoImpl {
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

#[async_trait]
impl GroupDeletionRepo for GroupDeletionRepoImpl {
    async fn begin(
        &self,
        scope: &AccessScope,
        request: &DeletionRequest,
    ) -> Result<Begun, DomainError> {
        let backend = self.backend();
        let tenant_id = request.tenant_id;
        let (scope, request) = (scope.clone(), request.clone());
        with_tenant_write(&self.db, tenant_id, move || {
            let (scope, request) = (scope.clone(), request.clone());
            Box::new(move |tx: &DbTx<'_>| {
                Box::pin(async move {
                    let (group_id, replay) = (request.group_id, request.replay.as_ref());
                    if let Some(answer) = find_answer(tx, &scope, tenant_id, replay).await? {
                        return Ok(Begun::Repeated(answer.into_deletion()?));
                    }
                    let group = visible_group(tx, &scope, tenant_id, group_id).await?;
                    let running = running_deletion(tx, &group).await?;
                    let beginning = transition::begin(&group, request.expected_version, running)?;
                    let (operation_id, begun) = match beginning {
                        Beginning::Join(running) => (running.operation_id, Begun::Running(running)),
                        Beginning::Start(change) => {
                            change_group(tx, &scope, tenant_id, group_id, change).await?;
                            let started = insert_deletion(tx, backend, &request).await?;
                            (started.operation_id, Begun::Started(started))
                        }
                    };
                    let answer =
                        || StoredAnswer::Deletion(DeletionResult::Unfinished { operation_id });
                    store_answer(tx, tenant_id, replay, group_id, answer).await?;
                    Ok(begun)
                })
            })
        })
        .await
    }

    async fn end(
        &self,
        deletion: &GroupDeletion,
        outcome: DeletionOutcome,
        mode: GrantMode,
        replay: Option<&RequestIdentity>,
    ) -> Result<Attempt, DomainError> {
        let backend = self.backend();
        let (tenant_id, operation_id) = (deletion.tenant_id, deletion.operation_id);
        let (outbox, replay) = (Arc::clone(&self.outbox), replay.cloned());
        let ended = unclassified_tenant_cleanup(&self.db, tenant_id, move || {
            let (outbox, replay) = (Arc::clone(&outbox), replay.clone());
            Box::new(move |tx: &DbTx<'_>| {
                Box::pin(async move {
                    let deletion = stored_deletion(tx, tenant_id, operation_id).await?;
                    let (scope, group_id) = (AccessScope::for_tenant(tenant_id), deletion.group_id);
                    let facts = EndingFacts {
                        deletion,
                        stored_mode: load_mode(tx).await?.map(|stored| stored.mode),
                        group: load_group(tx, &scope, tenant_id, group_id).await?,
                    };
                    let attempt = match facts.decide(mode, outcome)? {
                        Ending::Nothing(attempt) => attempt,
                        Ending::Keep(change) => {
                            change_group(tx, &scope, tenant_id, group_id, change).await?;
                            end_deletion(tx, backend, &outbox, facts.deletion, outcome).await?
                        }
                        Ending::Delete => {
                            delete_group(tx, &scope, tenant_id, group_id).await?;
                            end_deletion(tx, backend, &outbox, facts.deletion, outcome).await?
                        }
                    };
                    if let (Attempt::Ended { outcome, .. }, Some(request)) = (attempt, &replay) {
                        correct_answer(tx, tenant_id, operation_id, request, outcome).await?;
                    }
                    Ok(attempt)
                })
            })
        })
        .await;
        map_retry_result(backend, ended.map_err(constraint_is_internal))
    }

    async fn find(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        operation_id: Uuid,
    ) -> Result<Option<GroupDeletion>, DomainError> {
        let conn = self.db.conn()?;
        load(&conn, scope, tenant_id, operation_id)
            .await
            .map_err(TxError::into_domain)
    }

    async fn unfinished(
        &self,
        idle_for: Duration,
        limit: u64,
    ) -> Result<Vec<GroupDeletion>, DomainError> {
        let conn = self.db.conn()?;
        let backend = self.backend();
        let idle = Condition::all().add(is_unfinished()).add(is_older(
            backend,
            Column::UpdatedAt,
            idle_for,
        ));
        let rows = Entity::find()
            .order_by(instant(backend, Column::UpdatedAt), Order::Asc)
            .order_by_asc(Column::OperationId)
            .secure()
            .scope_with(&AccessScope::allow_all())
            .filter(idle)
            .limit(limit)
            .all(&conn)
            .await
            .map_err(map_scope_err)?;
        rows.into_iter().map(entity_to_model).collect()
    }

    /// Without the write row of the tenant: the deletion failed because of that row
    /// often enough. The place in the queue is no part of the state of a deletion.
    /// Whoever has locked the deletion is about to end it.
    async fn postpone(&self, deletion: &GroupDeletion) -> Result<(), DomainError> {
        let (tenant_id, operation_id) = (deletion.tenant_id, deletion.operation_id);
        let unfinished = deletion_key(tenant_id, operation_id).add(is_unfinished());
        let row = Query::select()
            .column(Column::OperationId)
            .from(Entity)
            .cond_where(unfinished.clone())
            .to_owned();
        let row = Column::OperationId.in_subquery(without_locked_rows(row));
        let conn = self.db.conn()?;
        Entity::update_many()
            .col_expr(Column::UpdatedAt, database_now(self.backend()))
            .filter(unfinished.add(row))
            .secure()
            .scope_with(&AccessScope::for_tenant(tenant_id))
            .exec(&conn)
            .await
            .map_err(map_scope_err)?;
        Ok(())
    }

    async fn backlog(&self) -> Result<GroupDeletionBacklog, DomainError> {
        let conn = self.db.conn()?;
        let rows = Entity::find()
            .secure()
            .scope_with(&AccessScope::allow_all())
            .filter(Condition::all().add(is_unfinished()))
            .project_all(&conn, |rows| {
                rows.select_only()
                    .column_as(Column::OperationId.count(), "unfinished")
                    .column_as(Column::CreatedAt.min(), "oldest")
                    .into_model::<Backlog>()
            })
            .await
            .map_err(map_scope_err)?;
        let Some(Backlog { unfinished, oldest }) = rows.into_iter().next() else {
            return Ok(GroupDeletionBacklog::default());
        };
        Ok(GroupDeletionBacklog {
            unfinished: u64::try_from(unfinished).unwrap_or_default(),
            oldest,
        })
    }
}

/// A violated constraint means that the stored data contradict each other. It is
/// there at every later attempt too, and somebody has to look at it. So it is an
/// internal error here, and its diagnostic names the constraint. For another
/// change it would be a conflict with the request.
fn constraint_is_internal(err: TxError) -> TxError {
    match err {
        TxError::Db(err) if err.sql_err().is_some() || is_check_violation(&err) => {
            let failure = DbFailure::of(&err);
            DomainError::internal(format!(
                "the deletion of a user group violates a constraint: {failure}"
            ))
            .into()
        }
        other => other,
    }
}

#[derive(FromQueryResult)]
struct Backlog {
    unfinished: i64,
    oldest: Option<OffsetDateTime>,
}

/// The rows of `ux_user_group_operations_unfinished`. The value is part of the
/// text and no parameter: with a parameter the database could not tell that the
/// index has every row that is asked for.
fn is_unfinished() -> SimpleExpr {
    use sea_orm::sea_query::ExprTrait;
    Expr::col(Column::State).eq(Expr::Constant(UNFINISHED.into()))
}

/// The deletion with this id. A stored answer has an id too, and is none.
fn deletion_key(tenant_id: Uuid, operation_id: Uuid) -> Condition {
    Condition::all()
        .add(Column::TenantId.eq(tenant_id))
        .add(Column::OperationId.eq(operation_id))
        .add(Column::ReplayKey.is_null())
}

async fn load(
    runner: &impl DBRunner,
    scope: &AccessScope,
    tenant_id: Uuid,
    operation_id: Uuid,
) -> Result<Option<GroupDeletion>, TxError> {
    let row = Entity::find()
        .secure()
        .scope_with(scope)
        .filter(deletion_key(tenant_id, operation_id))
        .one(runner)
        .await
        .map_err(map_scope_to_tx)?;
    let deletion = row.filter(still_counts).map(entity_to_model).transpose()?;
    Ok(deletion)
}

/// A deletion that an attempt to end it has read before.
async fn stored_deletion(
    tx: &DbTx<'_>,
    tenant_id: Uuid,
    operation_id: Uuid,
) -> Result<GroupDeletion, TxError> {
    let scope = AccessScope::for_tenant(tenant_id);
    let stored = load(tx, &scope, tenant_id, operation_id).await?;
    let stored = stored.ok_or_else(|| {
        DomainError::internal(format!(
            "the deletion {operation_id} of a user group is not stored any more"
        ))
    })?;
    Ok(stored)
}

/// The deletion of the group that is not over.
async fn running_deletion(
    tx: &DbTx<'_>,
    group: &UserGroupModel,
) -> Result<Option<GroupDeletion>, TxError> {
    let of_group = Condition::all()
        .add(Column::TenantId.eq(group.tenant_id))
        .add(Column::GroupId.eq(group.id))
        .add(is_unfinished());
    let row = Entity::find()
        .secure()
        .scope_with(&AccessScope::for_tenant(group.tenant_id))
        .filter(of_group)
        .one(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(row.map(entity_to_model).transpose()?)
}

async fn insert_deletion(
    tx: &DbTx<'_>,
    backend: DbBackend,
    request: &DeletionRequest,
) -> Result<GroupDeletion, TxError> {
    let (tenant_id, group_id) = (request.tenant_id, request.group_id);
    let now = database_time(tx, backend, tenant_id).await?;
    let deletion = GroupDeletion {
        operation_id: Uuid::new_v4(),
        tenant_id,
        group_id,
        actor: request.actor.clone(),
        correlation_id: request.correlation_id.clone(),
        outcome: None,
    };
    let operation = KeyedOperation::DeleteGroup(group_id);
    let row = ActiveModel {
        operation_id: ActiveValue::Set(deletion.operation_id),
        tenant_id: ActiveValue::Set(tenant_id),
        group_id: ActiveValue::Set(group_id),
        operation: ActiveValue::Set(operation.name().to_owned()),
        target: ActiveValue::Set(operation.target()),
        actor_id: ActiveValue::Set(request.actor.subject_id),
        actor_type: ActiveValue::Set(request.actor.subject_type.clone()),
        actor_tenant_id: ActiveValue::Set(request.actor.subject_tenant_id),
        correlation_id: ActiveValue::Set(request.correlation_id.clone()),
        replay_key: ActiveValue::Set(None),
        payload_hash: ActiveValue::Set(None),
        state: ActiveValue::Set(UNFINISHED),
        outcome: ActiveValue::Set(None),
        response: ActiveValue::Set(None),
        monitor_id: ActiveValue::Set(None),
        created_at: ActiveValue::Set(now),
        updated_at: ActiveValue::Set(now),
        expires_at: ActiveValue::Set(None),
    };
    insert_operation(tx, tenant_id, row).await?;
    Ok(deletion)
}

/// Store that the deletion is over, with its audit event.
async fn end_deletion(
    tx: &DbTx<'_>,
    backend: DbBackend,
    outbox: &Outbox,
    deletion: GroupDeletion,
    outcome: DeletionOutcome,
) -> Result<Attempt, TxError> {
    let tenant_id = deletion.tenant_id;
    let now = database_time(tx, backend, tenant_id).await?;
    Entity::update_many()
        .col_expr(Column::State, Expr::value(COMPLETED))
        .col_expr(Column::Outcome, Expr::value(outcome.as_smallint()))
        .col_expr(Column::UpdatedAt, Expr::value(now))
        .col_expr(Column::ExpiresAt, Expr::value(now + ANSWER_LIFETIME))
        .filter(deletion_key(tenant_id, deletion.operation_id))
        .secure()
        .scope_with(&AccessScope::for_tenant(tenant_id))
        .exec(tx)
        .await
        .map_err(map_scope_to_tx)?;
    outbox::enqueue(outbox, tx, audit_event(deletion, outcome)).await?;
    Ok(Attempt::Ended {
        outcome,
        by_this_attempt: true,
    })
}

/// Delete the group with its links.
async fn delete_group(
    tx: &DbTx<'_>,
    scope: &AccessScope,
    tenant_id: Uuid,
    group_id: Uuid,
) -> Result<(), TxError> {
    delete_links_of_group(tx, tenant_id, group_id).await?;
    user_groups::Entity::delete_many()
        .filter(group_key(tenant_id, group_id))
        .secure()
        .scope_with(scope)
        .exec(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(())
}

/// Write what a step of the deletion changes in the group.
async fn change_group(
    tx: &DbTx<'_>,
    scope: &AccessScope,
    tenant_id: Uuid,
    group_id: Uuid,
    change: GroupChange,
) -> Result<(), TxError> {
    let GroupChange {
        state,
        version,
        membership_revision,
    } = change;
    let updated = user_groups::Entity::update_many()
        .col_expr(user_groups::Column::State, Expr::value(state.as_smallint()))
        .col_expr(user_groups::Column::Version, Expr::value(version))
        .col_expr(
            user_groups::Column::MembershipRevision,
            Expr::value(membership_revision),
        )
        .col_expr(
            user_groups::Column::UpdatedAt,
            Expr::value(OffsetDateTime::now_utc()),
        )
        .secure()
        .filter(group_key(tenant_id, group_id))
        .scope_with(scope)
        .exec(tx)
        .await
        .map_err(map_scope_to_tx)?;
    if updated.rows_affected != 1 {
        return Err(DomainError::internal(format!(
            "the change of the state of user group {group_id} changed {} rows",
            updated.rows_affected
        ))
        .into());
    }
    Ok(())
}

/// The request with a key has waited for the outcome of the deletion. That it is
/// unfinished, which is stored for the request since the beginning, is not its answer
/// any more.
async fn correct_answer(
    tx: &DbTx<'_>,
    tenant_id: Uuid,
    operation_id: Uuid,
    request: &RequestIdentity,
    outcome: DeletionOutcome,
) -> Result<(), TxError> {
    let scope = AccessScope::for_tenant(tenant_id);
    let answer = request_key(tenant_id, request).add(Column::MonitorId.eq(operation_id));
    match outcome {
        DeletionOutcome::Deleted => {
            let deleted = StoredAnswer::Deletion(DeletionResult::Deleted { operation_id });
            let deleted = answer_to_json(&deleted)?;
            Entity::update_many()
                .col_expr(Column::Response, Expr::value(deleted))
                .col_expr(Column::UpdatedAt, Expr::value(OffsetDateTime::now_utc()))
                .filter(answer)
                .secure()
                .scope_with(&scope)
                .exec(tx)
                .await
                .map_err(map_scope_to_tx)?;
        }
        DeletionOutcome::Blocked => {
            Entity::delete_many()
                .filter(answer)
                .secure()
                .scope_with(&scope)
                .exec(tx)
                .await
                .map_err(map_scope_to_tx)?;
        }
    }
    Ok(())
}

fn audit_event(deletion: GroupDeletion, outcome: DeletionOutcome) -> GroupAuditEvent {
    let requested_by = RequestedBy {
        actor: deletion.actor,
        correlation_id: deletion.correlation_id,
    };
    let event = GroupAuditEvent::group_deleted(requested_by, deletion.tenant_id, deletion.group_id);
    match outcome.public_reason() {
        Some(reason) => event.denied(reason),
        None => event,
    }
}

fn entity_to_model(row: Model) -> Result<GroupDeletion, DomainError> {
    let broken = |what: &str| {
        DomainError::internal(format!(
            "user_group_operations.{what} of the deletion {} cannot be read",
            row.operation_id
        ))
    };
    let outcome = match row.outcome {
        None => None,
        Some(outcome) => {
            Some(DeletionOutcome::from_smallint(outcome).ok_or_else(|| broken("outcome"))?)
        }
    };
    if outcome.is_some() != (row.state == COMPLETED) {
        return Err(broken("state"));
    }
    Ok(GroupDeletion {
        operation_id: row.operation_id,
        tenant_id: row.tenant_id,
        group_id: row.group_id,
        actor: AuditActor {
            subject_id: row.actor_id,
            subject_type: row.actor_type,
            subject_tenant_id: row.actor_tenant_id,
        },
        correlation_id: row.correlation_id,
        outcome,
    })
}
