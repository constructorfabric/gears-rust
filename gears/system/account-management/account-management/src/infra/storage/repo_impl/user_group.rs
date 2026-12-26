//! `SeaORM` adapter for [`UserGroupRepo`]. Groups are created and renamed only
//! here. Their state with their membership revision, and their end, belongs to
//! `user_group_deletion.rs`. Two other files of the repository adapter delete
//! rows of user groups: `retention.rs` deletes expired rows from
//! `user_group_operations` and `user_group_removals`, and `lifecycle.rs` deletes
//! the rows of a tenant that is hard-deleted from all tables of user groups.
//!
//! Every write goes through [`with_tenant_write`], which makes the writers of
//! a tenant take turns. The checks of a write therefore still hold when it
//! commits, and the second of two requests with one `Idempotency-Key` finds
//! the answer of the first.
//!
//! The change, its audit event and its stored answer are one transaction. The
//! transaction can run again after contention. That is safe, because each of
//! the three is a write that the failed attempt rolls back.
//!
//! The caller's scope filters the group the caller names. The check for a
//! taken name reads by tenant only, because a group the caller cannot see
//! holds its name too.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::Arc;

use account_management_sdk::{UserGroupFilterField, reason};
use async_trait::async_trait;
use sea_orm::sea_query::{Expr, ExprTrait};
use sea_orm::{ActiveValue, ColumnTrait, Condition, DbErr, EntityTrait, QueryFilter};
use time::OffsetDateTime;
use toolkit_db::odata::sea_orm_filter::{
    FieldToColumn, LimitCfg, ODataFieldMapping, paginate_odata_try,
};
use toolkit_db::outbox::Outbox;
use toolkit_db::secure::{
    DBRunner, DbTx, ScopeError, SecureDeleteExt, SecureEntityExt, SecureInsertExt,
    SecureOnConflict, SecureUpdateExt, TxConfig, TxIsolationLevel, is_unique_violation,
};
use toolkit_odata::filter::{FilterOp, ODataValue};
use toolkit_odata::{ODataOrderBy, ODataQuery, Page, SortDir};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::AmDbProvider;
use super::helpers::{
    TxError, id_eq, map_read_err, map_retry_result, map_scope_err, map_scope_to_tx,
};
use super::reads::map_listing_error;
use super::tenant_writers::{TenantWrite, write_in_turn};
use crate::domain::error::DomainError;
use crate::domain::tenant::model::TenantStatus;
use crate::domain::user_group::model::{
    NewUserGroup, UserGroupModel, UserGroupPatch, UserGroupState, compose, group_name_key,
};
use crate::domain::user_group::replay::{ANSWER_LIFETIME, RequestIdentity, StoredAnswer, Written};
use crate::domain::user_group::repo::{ChangeRecord, UserGroupRepo};
use crate::infra::storage::entity::{
    tenants, user_group_operations, user_group_write_state, user_groups,
};
use crate::infra::user_group::outbox;

/// `SeaORM` repository adapter for [`UserGroupRepo`].
pub struct UserGroupRepoImpl {
    db: Arc<AmDbProvider>,
    outbox: Arc<Outbox>,
}

impl UserGroupRepoImpl {
    /// `outbox` takes the audit events, see
    /// [`crate::infra::user_group::outbox`].
    #[must_use]
    pub fn new(db: Arc<AmDbProvider>, outbox: Arc<Outbox>) -> Self {
        Self { db, outbox }
    }
}

#[async_trait]
impl UserGroupRepo for UserGroupRepoImpl {
    async fn create(
        &self,
        scope: &AccessScope,
        new: &NewUserGroup,
        record: &ChangeRecord,
    ) -> Result<Written<UserGroupModel>, DomainError> {
        let tenant_id = new.tenant_id;
        let (scope, new, record) = (scope.clone(), new.clone(), record.clone());
        let outbox = Arc::clone(&self.outbox);
        with_tenant_write(&self.db, tenant_id, move || {
            let (scope, new, record) = (scope.clone(), new.clone(), record.clone());
            let outbox = Arc::clone(&outbox);
            Box::new(move |tx: &DbTx<'_>| {
                Box::pin(async move {
                    let replay = record.replay.as_ref();
                    if let Some(answer) = find_answer(tx, tenant_id, replay).await? {
                        return Ok(Written::Replayed(answer));
                    }
                    let group = create_tx(tx, scope, new).await?;
                    outbox::enqueue(&outbox, tx, &record.event).await?;
                    let answer = || StoredAnswer::created(&group.clone().into());
                    store_answer(tx, tenant_id, replay, group.id, answer).await?;
                    Ok(Written::Fresh(group))
                })
            })
        })
        .await
    }

    async fn find_answer(
        &self,
        tenant_id: Uuid,
        request: &RequestIdentity,
    ) -> Result<Option<StoredAnswer>, DomainError> {
        let conn = self.db.conn()?;
        read_answer(&conn, tenant_id, request)
            .await
            .map_err(TxError::into_domain)
    }

    async fn find(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_id: Uuid,
    ) -> Result<Option<UserGroupModel>, DomainError> {
        let conn = self.db.conn()?;
        load_group(&conn, scope, tenant_id, group_id)
            .await
            .map_err(map_scope_err)?
            .map(entity_to_model)
            .transpose()
    }

    async fn find_many(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_ids: &BTreeSet<Uuid>,
    ) -> Result<Vec<UserGroupModel>, DomainError> {
        let conn = self.db.conn()?;
        let these = Condition::all()
            .add(user_groups::Column::TenantId.eq(tenant_id))
            .add(user_groups::Column::Id.is_in(group_ids.iter().copied()));
        let groups = user_groups::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(these)
            .all(&conn)
            .await
            .map_err(map_read_err)?;
        groups.into_iter().map(entity_to_model).collect()
    }

    async fn list(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        query: &ODataQuery,
    ) -> Result<Page<UserGroupModel>, DomainError> {
        let conn = self.db.conn()?;
        let groups = user_groups::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(Condition::all().add(user_groups::Column::TenantId.eq(tenant_id)));
        // The order of a later page comes from its cursor.
        let mut query = Cow::Borrowed(query);
        if query.cursor.is_none() && query.order.is_empty() {
            let query = query.to_mut();
            query.order = ODataOrderBy::empty().ensure_tiebreaker("name", SortDir::Asc);
        }
        paginate_odata_try::<UserGroupFilterField, UserGroupODataMapper, _, _, _, _, _>(
            groups,
            &conn,
            &query,
            ("id", SortDir::Asc),
            LIST_LIMITS,
            entity_to_model,
        )
        .await
        .map_err(|err| map_listing_error("list_user_groups", err))
    }

    async fn update(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_id: Uuid,
        expected_version: i64,
        patch: &UserGroupPatch,
        record: &ChangeRecord,
    ) -> Result<Written<UserGroupModel>, DomainError> {
        let (scope, patch, record) = (scope.clone(), patch.clone(), record.clone());
        let outbox = Arc::clone(&self.outbox);
        with_tenant_write(&self.db, tenant_id, move || {
            let (scope, patch, record) = (scope.clone(), patch.clone(), record.clone());
            let outbox = Arc::clone(&outbox);
            Box::new(move |tx: &DbTx<'_>| {
                Box::pin(async move {
                    // Before the version check: a repeated request carries the
                    // version from before its own change.
                    let replay = record.replay.as_ref();
                    if let Some(answer) = find_answer(tx, tenant_id, replay).await? {
                        return Ok(Written::Replayed(answer));
                    }
                    let group =
                        update_tx(tx, scope, tenant_id, group_id, expected_version, patch).await?;
                    // A patch that changes nothing keeps the version.
                    if group.version != expected_version {
                        outbox::enqueue(&outbox, tx, &record.event).await?;
                    }
                    let answer = || StoredAnswer::changed(&group.clone().into());
                    store_answer(tx, tenant_id, replay, group.id, answer).await?;
                    Ok(Written::Fresh(group))
                })
            })
        })
        .await
    }

    async fn delete_expired_operations(&self, limit: u64) -> Result<u64, DomainError> {
        let now = OffsetDateTime::now_utc();
        super::retention::delete_expired_operations(&self.db, now, limit).await
    }
}

/// The page sizes of the contract. The service checks the limit of the caller,
/// so they only bound a query that did not go through it.
pub(super) const LIST_LIMITS: LimitCfg = LimitCfg {
    default: 50,
    max: 100,
};

/// The columns behind the fields that `$filter` and `$orderby` accept.
struct UserGroupODataMapper;

impl FieldToColumn<UserGroupFilterField> for UserGroupODataMapper {
    type Column = user_groups::Column;

    fn map_field(field: UserGroupFilterField) -> user_groups::Column {
        match field {
            UserGroupFilterField::Id => user_groups::Column::Id,
            UserGroupFilterField::Name => user_groups::Column::Name,
        }
    }

    /// Bring the text that a name is compared with into the form of the stored
    /// names, for every operator. It is not trimmed: a part of a name can start
    /// or end with a space.
    fn map_value(
        _field: UserGroupFilterField,
        _op: FilterOp,
        value: &ODataValue,
    ) -> Result<ODataValue, String> {
        Ok(match value {
            ODataValue::String(text) => ODataValue::String(compose(text)),
            other => other.clone(),
        })
    }
}

impl ODataFieldMapping<UserGroupFilterField> for UserGroupODataMapper {
    type Entity = user_groups::Entity;

    fn extract_cursor_value(
        group: &user_groups::Model,
        field: UserGroupFilterField,
    ) -> sea_orm::Value {
        match field {
            UserGroupFilterField::Id => group.id.into(),
            UserGroupFilterField::Name => group.name.clone().into(),
        }
    }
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
/// ends without its caller too, see [`tenant_writers`](super::tenant_writers).
///
/// # Errors
///
/// * [`DomainError::NotFound`] when the tenant does not exist.
/// * [`DomainError::Validation`] when the tenant is not active.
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
    let result = tenant_write(db, tenant_id, true, op, |_| {}).await;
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
    with_audited_tenant_cleanup(db, tenant_id, op, |_| {}).await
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
    after_commit: impl FnOnce(&T) + Send + 'static,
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
    tenant_write(db, tenant_id, false, op, |_| {}).await
}

async fn tenant_write<F, T>(
    db: &AmDbProvider,
    tenant_id: Uuid,
    needs_active_tenant: bool,
    op: F,
    after_commit: impl FnOnce(&T) + Send + 'static,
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
                    return Err(tenant_not_active(tenant_id, status).into());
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

/// Whether the tenant has a user group in any state. The answer holds until
/// the transaction ends if it called [`lock_tenant_writes`] first.
pub(super) async fn tenant_has_group(tx: &DbTx<'_>, tenant_id: Uuid) -> Result<bool, TxError> {
    let group = user_groups::Entity::find()
        .secure()
        .scope_with(&AccessScope::for_tenant(tenant_id))
        .one(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(group.is_some())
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
    Ok(super::helpers::entity_to_model(tenant)?.status)
}

async fn create_tx(
    tx: &DbTx<'_>,
    scope: AccessScope,
    new: NewUserGroup,
) -> Result<UserGroupModel, TxError> {
    let name_key = group_name_key(&new.name);
    refuse_taken_name(tx, new.tenant_id, new.id, &name_key).await?;
    let now = OffsetDateTime::now_utc();
    let row = user_groups::ActiveModel {
        tenant_id: ActiveValue::Set(new.tenant_id),
        id: ActiveValue::Set(new.id),
        name: ActiveValue::Set(new.name),
        name_key: ActiveValue::Set(name_key),
        state: ActiveValue::Set(UserGroupState::Active.as_smallint()),
        version: ActiveValue::Set(1),
        membership_revision: ActiveValue::Set(0),
        created_at: ActiveValue::Set(now),
        updated_at: ActiveValue::Set(now),
    };
    let stored = user_groups::Entity::insert(row)
        .secure()
        .scope_unchecked(&scope)
        .map_err(map_scope_to_tx)?
        .exec_with_returning(tx)
        .await
        .map_err(map_group_write_err)?;
    Ok(entity_to_model(stored)?)
}

async fn update_tx(
    tx: &DbTx<'_>,
    scope: AccessScope,
    tenant_id: Uuid,
    group_id: Uuid,
    expected_version: i64,
    patch: UserGroupPatch,
) -> Result<UserGroupModel, TxError> {
    let group = visible_group(tx, &scope, tenant_id, group_id).await?;
    refuse_other_version(&group, expected_version)?;
    refuse_deleting(&group)?;

    let Some(name) = patch.name.filter(|name| *name != group.name) else {
        return Ok(group);
    };
    let name_key = group_name_key(&name);
    refuse_taken_name(tx, tenant_id, group_id, &name_key).await?;

    let updated = user_groups::Entity::update_many()
        .col_expr(user_groups::Column::Name, Expr::value(name))
        .col_expr(user_groups::Column::NameKey, Expr::value(name_key))
        .col_expr(user_groups::Column::Version, Expr::value(group.version + 1))
        .col_expr(
            user_groups::Column::UpdatedAt,
            Expr::value(OffsetDateTime::now_utc()),
        )
        .secure()
        .filter(group_key(tenant_id, group_id))
        .scope_with(&scope)
        .exec(tx)
        .await
        .map_err(map_group_write_err)?;
    if updated.rows_affected != 1 {
        return Err(DomainError::internal(format!(
            "the update of user group {group_id} changed {} rows",
            updated.rows_affected
        ))
        .into());
    }
    visible_group(tx, &scope, tenant_id, group_id).await
}

/// Refuse a group that has changed since the caller read it.
pub(super) fn refuse_other_version(
    group: &UserGroupModel,
    expected_version: i64,
) -> Result<(), DomainError> {
    if group.version != expected_version {
        return Err(DomainError::UserGroupPreconditionFailed {
            detail: format!(
                "user group {} has version {}, not {expected_version}",
                group.id, group.version
            ),
        });
    }
    Ok(())
}

/// Refuse a group that is being deleted.
pub(super) fn refuse_deleting(group: &UserGroupModel) -> Result<(), DomainError> {
    if group.state == UserGroupState::Deleting {
        return Err(DomainError::UserGroupConflict {
            reason: reason::aborted::GROUP_DELETING,
            detail: format!("user group {} is being deleted", group.id),
        });
    }
    Ok(())
}

/// `user_group_operations.state` of a stored answer and of a deletion that is
/// over.
pub(super) const COMPLETED: i16 = 1;

/// The answer to give again, if the request is a repeated one. `None` lets the
/// write go on, and [`store_answer`] finds the key free.
///
/// # Errors
///
/// The errors of [`read_answer`].
pub(super) async fn find_answer(
    tx: &DbTx<'_>,
    tenant_id: Uuid,
    replay: Option<&RequestIdentity>,
) -> Result<Option<StoredAnswer>, TxError> {
    let Some(request) = replay else {
        return Ok(None);
    };
    let answer = read_answer(tx, tenant_id, request).await?;
    if answer.is_none() {
        delete_expired_answer(tx, tenant_id, request).await?;
    }
    Ok(answer)
}

/// Look up the answer to `request`. It only reads, so a read transaction can
/// call it too: an expired answer counts as absent and stays where it is.
///
/// # Errors
///
/// [`DomainError::UserGroupConflict`] when the caller has used the key for a
/// request with another payload.
pub(super) async fn read_answer(
    runner: &impl DBRunner,
    tenant_id: Uuid,
    request: &RequestIdentity,
) -> Result<Option<StoredAnswer>, TxError> {
    let stored = user_group_operations::Entity::find()
        .secure()
        .scope_with(&AccessScope::for_tenant(tenant_id))
        .filter(request_key(tenant_id, request))
        .one(runner)
        .await
        .map_err(map_scope_to_tx)?;
    let Some(stored) = stored.filter(still_counts) else {
        return Ok(None);
    };
    if stored.payload_hash.as_deref() != Some(request.payload_hash.as_slice()) {
        return Err(DomainError::UserGroupConflict {
            reason: reason::aborted::IDEMPOTENCY_KEY_REUSED,
            detail: "the Idempotency-Key belongs to a request with another body or another \
                     expected version"
                .to_owned(),
        }
        .into());
    }
    let answer = stored.response.unwrap_or_default();
    let answer: StoredAnswer = serde_json::from_value(answer).map_err(|err| {
        DomainError::internal(format!(
            "user_group_operations.response of {} cannot be read: {err}",
            stored.operation_id
        ))
    })?;
    Ok(Some(StoredAnswer {
        deletion: stored.monitor_id,
        ..answer
    }))
}

/// Whether the row has not expired. The sweep may not have come to it yet.
pub(super) fn still_counts(row: &user_group_operations::Model) -> bool {
    let now = OffsetDateTime::now_utc();
    row.expires_at.is_none_or(|expiry| expiry > now)
}

/// Delete the answer to `request` if it has expired. Its row holds the key, so
/// a new answer could not be stored beside it.
async fn delete_expired_answer(
    tx: &DbTx<'_>,
    tenant_id: Uuid,
    request: &RequestIdentity,
) -> Result<(), TxError> {
    let expired = user_group_operations::Column::ExpiresAt.lte(OffsetDateTime::now_utc());
    user_group_operations::Entity::delete_many()
        .filter(request_key(tenant_id, request).add(expired))
        .secure()
        .scope_with(&AccessScope::for_tenant(tenant_id))
        .exec(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(())
}

/// The columns of `ux_user_group_operations_replay`.
pub(super) fn request_key(tenant_id: Uuid, request: &RequestIdentity) -> Condition {
    let RequestIdentity { caller, .. } = request;
    Condition::all()
        .add(user_group_operations::Column::TenantId.eq(tenant_id))
        .add(user_group_operations::Column::ActorId.eq(caller.subject_id))
        .add(user_group_operations::Column::ActorTenantId.eq(caller.subject_tenant_id))
        .add(user_group_operations::Column::Method.eq(request.method))
        .add(user_group_operations::Column::TargetPath.eq(&request.target_path))
        .add(user_group_operations::Column::ReplayKey.eq(&request.key))
}

/// Store the answer to a request about the group. `answer` is made only if the
/// request has a key.
pub(super) async fn store_answer(
    tx: &DbTx<'_>,
    tenant_id: Uuid,
    replay: Option<&RequestIdentity>,
    group_id: Uuid,
    answer: impl FnOnce() -> Result<StoredAnswer, DomainError> + Send,
) -> Result<(), TxError> {
    let Some(request) = replay else {
        return Ok(());
    };
    let answer = answer()?;
    let RequestIdentity { caller, .. } = request;
    let now = OffsetDateTime::now_utc();
    let row = user_group_operations::ActiveModel {
        operation_id: ActiveValue::Set(Uuid::new_v4()),
        tenant_id: ActiveValue::Set(tenant_id),
        group_id: ActiveValue::Set(Some(group_id)),
        target_path: ActiveValue::Set(request.target_path.clone()),
        actor_id: ActiveValue::Set(caller.subject_id),
        actor_type: ActiveValue::Set(caller.subject_type.clone()),
        actor_tenant_id: ActiveValue::Set(caller.subject_tenant_id),
        method: ActiveValue::Set(request.method.to_owned()),
        correlation_id: ActiveValue::Set(None),
        replay_key: ActiveValue::Set(Some(request.key.clone())),
        payload_hash: ActiveValue::Set(Some(request.payload_hash.to_vec())),
        state: ActiveValue::Set(COMPLETED),
        outcome: ActiveValue::Set(None),
        response: ActiveValue::Set(Some(answer_to_json(&answer)?)),
        monitor_id: ActiveValue::Set(answer.deletion),
        created_at: ActiveValue::Set(now),
        updated_at: ActiveValue::Set(now),
        expires_at: ActiveValue::Set(Some(now + ANSWER_LIFETIME)),
    };
    insert_operation(tx, tenant_id, row).await
}

pub(super) fn answer_to_json(answer: &StoredAnswer) -> Result<serde_json::Value, DomainError> {
    serde_json::to_value(answer)
        .map_err(|err| DomainError::internal(format!("an answer cannot be written: {err}")))
}

/// Store a row of `user_group_operations` that belongs to this tenant.
pub(super) async fn insert_operation(
    tx: &DbTx<'_>,
    tenant_id: Uuid,
    row: user_group_operations::ActiveModel,
) -> Result<(), TxError> {
    user_group_operations::Entity::insert(row)
        .secure()
        .scope_unchecked(&AccessScope::for_tenant(tenant_id))
        .map_err(map_scope_to_tx)?
        .exec(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(())
}

/// Refuse a name key that another group of the tenant holds, in any state and
/// whether or not the caller can see that group. `group_id` is the group that
/// wants the name.
async fn refuse_taken_name(
    tx: &DbTx<'_>,
    tenant_id: Uuid,
    group_id: Uuid,
    name_key: &str,
) -> Result<(), TxError> {
    let holder = user_groups::Entity::find()
        .secure()
        .scope_with(&AccessScope::for_tenant(tenant_id))
        .filter(
            Condition::all()
                .add(user_groups::Column::NameKey.eq(name_key))
                .add(user_groups::Column::Id.ne(group_id)),
        )
        .one(tx)
        .await
        .map_err(map_scope_to_tx)?;
    if holder.is_some() {
        return Err(name_taken().into());
    }
    Ok(())
}

/// Map a failed insert or update of a group. The unique index on the name key
/// backs up [`refuse_taken_name`], so its violation is the same refusal.
fn map_group_write_err(err: ScopeError) -> TxError {
    match err {
        ScopeError::Db(db_err) if is_name_key_violation(&db_err) => name_taken().into(),
        other => map_scope_to_tx(other),
    }
}

/// Postgres names the violated index and `SQLite` its columns. Both contain
/// `name_key`, and no other unique key of the table does.
fn is_name_key_violation(err: &DbErr) -> bool {
    is_unique_violation(err) && err.to_string().contains("name_key")
}

fn name_taken() -> DomainError {
    DomainError::UserGroupConflict {
        reason: reason::aborted::GROUP_NAME_TAKEN,
        detail: "another user group of the tenant has this name".to_owned(),
    }
}

/// A group the caller names, under the caller's scope.
pub(super) async fn visible_group(
    tx: &DbTx<'_>,
    scope: &AccessScope,
    tenant_id: Uuid,
    group_id: Uuid,
) -> Result<UserGroupModel, TxError> {
    let row = load_group(tx, scope, tenant_id, group_id)
        .await
        .map_err(map_scope_to_tx)?
        .ok_or_else(|| DomainError::UserGroupNotFound {
            detail: format!("user group {group_id} not found"),
            resource: group_id.to_string(),
        })?;
    Ok(entity_to_model(row)?)
}

async fn load_group(
    runner: &impl DBRunner,
    scope: &AccessScope,
    tenant_id: Uuid,
    group_id: Uuid,
) -> Result<Option<user_groups::Model>, ScopeError> {
    user_groups::Entity::find()
        .secure()
        .scope_with(scope)
        .filter(group_key(tenant_id, group_id))
        .one(runner)
        .await
}

pub(super) fn group_key(tenant_id: Uuid, group_id: Uuid) -> Condition {
    Condition::all()
        .add(user_groups::Column::TenantId.eq(tenant_id))
        .add(user_groups::Column::Id.eq(group_id))
}

fn tenant_not_active(tenant_id: Uuid, status: TenantStatus) -> DomainError {
    DomainError::Validation {
        detail: format!(
            "tenant {tenant_id} is not active (status={})",
            status.as_str()
        ),
    }
}

fn tenant_not_found(tenant_id: Uuid) -> DomainError {
    DomainError::NotFound {
        detail: format!("tenant {tenant_id} not found"),
        resource: tenant_id.to_string(),
    }
}

pub(super) fn decode_state(value: i16) -> Result<UserGroupState, DomainError> {
    UserGroupState::from_smallint(value).ok_or_else(|| {
        DomainError::internal(format!("user_groups.state out-of-domain value: {value}"))
    })
}

fn entity_to_model(row: user_groups::Model) -> Result<UserGroupModel, DomainError> {
    let state = decode_state(row.state)?;
    Ok(UserGroupModel {
        tenant_id: row.tenant_id,
        id: row.id,
        name: row.name,
        state,
        version: row.version,
        membership_revision: row.membership_revision,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
#[path = "user_group_tests.rs"]
mod user_group_tests;
