//! `SeaORM` adapter for [`UserGroupRepo`]. Groups are created and changed only
//! here, except for the membership revision, which belongs to
//! `user_group_membership.rs`. Two other files of the repository adapter delete
//! rows of the same tables: `retention.rs` deletes expired answers from
//! `user_group_operations`, and `lifecycle.rs` deletes the rows of a tenant
//! that is hard-deleted from all tables of user groups.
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
use std::future::Future;
use std::pin::Pin;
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
    MAX_SERIALIZABLE_ATTEMPTS, TxError, id_eq, map_retry_result, map_scope_err, map_scope_to_tx,
};
use super::reads::map_listing_error;
use super::tenant_writers;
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
        with_tenant_write(&self.db, new.tenant_id, || {
            let scope = scope.clone();
            let new = new.clone();
            let record = record.clone();
            let outbox = Arc::clone(&self.outbox);
            Box::new(move |tx: &DbTx<'_>| {
                Box::pin(async move {
                    if let Some(answer) = find_answer(tx, &record).await? {
                        return Ok(Written::Replayed(answer));
                    }
                    let group = create_tx(tx, scope, new).await?;
                    outbox::enqueue(&outbox, tx, &record.event).await?;
                    let answer = || StoredAnswer::created(&group.clone().into());
                    store_answer(tx, &record, group.id, answer).await?;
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
        read_request(&conn, tenant_id, request)
            .await
            .and_then(StoredRequest::into_answer)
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
        with_tenant_write(&self.db, tenant_id, || {
            let scope = scope.clone();
            let patch = patch.clone();
            let record = record.clone();
            let outbox = Arc::clone(&self.outbox);
            Box::new(move |tx: &DbTx<'_>| {
                Box::pin(async move {
                    // Before the version check: a repeated request carries the
                    // version from before its own change.
                    if let Some(answer) = find_answer(tx, &record).await? {
                        return Ok(Written::Replayed(answer));
                    }
                    let group =
                        update_tx(tx, scope, tenant_id, group_id, expected_version, patch).await?;
                    // A patch that changes nothing keeps the version.
                    if group.version != expected_version {
                        outbox::enqueue(&outbox, tx, &record.event).await?;
                    }
                    let answer = || StoredAnswer::changed(&group.clone().into());
                    store_answer(tx, &record, group.id, answer).await?;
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
/// A waiting transaction holds a connection of the pool. So most writers of a
/// tenant wait in this process and before their transaction, see
/// [`tenant_writers`](super::tenant_writers).
///
/// # Errors
///
/// * [`DomainError::NotFound`] when the tenant does not exist.
/// * [`DomainError::Validation`] when the tenant is not active.
/// * [`DomainError::ServiceUnavailable`] when too many other writers of the
///   tenant are waiting.
/// * Any error of `op`, or a database error mapped as in
///   [`super::helpers::with_serializable_retry`].
pub(super) async fn with_tenant_write<F, T>(
    db: &AmDbProvider,
    tenant_id: Uuid,
    op: F,
) -> Result<T, DomainError>
where
    F: Fn() -> Box<
            dyn for<'a> FnOnce(
                    &'a DbTx<'a>,
                )
                    -> Pin<Box<dyn Future<Output = Result<T, TxError>> + Send + 'a>>
                + Send,
        > + Send
        + Sync,
    T: Send + 'static,
{
    let _turn = tenant_writers::turn(tenant_id).await?;
    let backend = db.db().backend();
    let result = db
        .db()
        .transaction_with_retry_max(
            TxConfig::with_isolation(TxIsolationLevel::ReadCommitted),
            MAX_SERIALIZABLE_ATTEMPTS,
            TxError::db_err,
            |tx| {
                let change = op();
                Box::pin(async move {
                    lock_tenant_writes(tx, tenant_id).await?;
                    require_active_tenant(tx, tenant_id).await?;
                    change(tx).await
                })
            },
        )
        .await;
    map_retry_result(backend, result)
}

/// Update the write row of the tenant, or insert it for the first write. The
/// row stays locked until the transaction ends, so the next writer of the
/// tenant waits here.
///
/// This must be the first statement of the transaction. On `SQLite` a
/// transaction that starts with a read fails at once when it wants to write
/// while another connection writes, without the busy timeout.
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

async fn require_active_tenant(tx: &DbTx<'_>, tenant_id: Uuid) -> Result<(), TxError> {
    let tenant = tenants::Entity::find()
        .secure()
        .scope_with(&AccessScope::allow_all())
        .filter(id_eq(tenant_id))
        .one(tx)
        .await
        .map_err(map_scope_to_tx)?
        .ok_or_else(|| tenant_not_found(tenant_id))?;
    let status = super::helpers::entity_to_model(tenant)?.status;
    if status != TenantStatus::Active {
        return Err(DomainError::Validation {
            detail: format!(
                "tenant {tenant_id} is not active (status={})",
                status.as_str()
            ),
        }
        .into());
    }
    Ok(())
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
    if group.version != expected_version {
        return Err(DomainError::UserGroupPreconditionFailed {
            detail: format!(
                "user group {group_id} has version {}, not {expected_version}",
                group.version
            ),
        }
        .into());
    }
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

/// `user_group_operations.state` of an operation that has its final answer.
const COMPLETED: i16 = 1;

/// What is stored under the key of a request.
#[derive(Debug, PartialEq)]
pub(super) enum StoredRequest {
    /// Nothing, or an answer that has expired: the request counts as new.
    Absent,
    /// The answer that the caller got for this request before.
    Answered(StoredAnswer),
    /// The first request has not come to its answer yet.
    Unfinished,
}

impl StoredRequest {
    /// The answer to give again. `None` for a new request.
    ///
    /// # Errors
    ///
    /// [`DomainError::Aborted`] when the first request is not finished. The
    /// caller can repeat the request later.
    pub(super) fn into_answer(self) -> Result<Option<StoredAnswer>, TxError> {
        match self {
            Self::Absent => Ok(None),
            Self::Answered(answer) => Ok(Some(answer)),
            Self::Unfinished => Err(DomainError::Aborted {
                reason: reason::aborted::SERIALIZATION_CONFLICT.to_owned(),
                detail: "the first request with this Idempotency-Key is not finished yet"
                    .to_owned(),
            }
            .into()),
        }
    }
}

/// The answer to give again, if the request of `record` is a repeated one.
/// `None` lets the write go on, and [`store_answer`] finds the key free.
///
/// # Errors
///
/// The errors of [`read_request`] and of [`StoredRequest::into_answer`].
pub(super) async fn find_answer(
    tx: &DbTx<'_>,
    record: &ChangeRecord,
) -> Result<Option<StoredAnswer>, TxError> {
    let Some(request) = &record.replay else {
        return Ok(None);
    };
    let tenant_id = record.event.tenant_id;
    let stored = read_request(tx, tenant_id, request).await?;
    if stored == StoredRequest::Absent {
        delete_expired_answer(tx, tenant_id, request).await?;
    }
    stored.into_answer()
}

/// Look up what is stored for `request`. It only reads, so a read transaction
/// can call it too: an expired answer counts as absent and stays where it is.
///
/// # Errors
///
/// [`DomainError::UserGroupConflict`] when the caller has used the key for a
/// request with another payload.
pub(super) async fn read_request(
    runner: &impl DBRunner,
    tenant_id: Uuid,
    request: &RequestIdentity,
) -> Result<StoredRequest, TxError> {
    let stored = user_group_operations::Entity::find()
        .secure()
        .scope_with(&AccessScope::for_tenant(tenant_id))
        .filter(request_key(tenant_id, request))
        .one(runner)
        .await
        .map_err(map_scope_to_tx)?;
    let now = OffsetDateTime::now_utc();
    let Some(stored) = stored.filter(|row| row.expires_at.is_none_or(|expiry| expiry > now)) else {
        return Ok(StoredRequest::Absent);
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
    if stored.state != COMPLETED {
        return Ok(StoredRequest::Unfinished);
    }
    let answer = stored.response.unwrap_or_default();
    let answer = serde_json::from_value(answer).map_err(|err| {
        DomainError::internal(format!(
            "user_group_operations.response of {} cannot be read: {err}",
            stored.operation_id
        ))
    })?;
    Ok(StoredRequest::Answered(answer))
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
fn request_key(tenant_id: Uuid, request: &RequestIdentity) -> Condition {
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
    record: &ChangeRecord,
    group_id: Uuid,
    answer: impl FnOnce() -> Result<StoredAnswer, DomainError> + Send,
) -> Result<(), TxError> {
    let Some(request) = &record.replay else {
        return Ok(());
    };
    let answer = serde_json::to_value(answer()?)
        .map_err(|err| DomainError::internal(format!("an answer cannot be written: {err}")))?;
    let RequestIdentity { caller, .. } = request;
    let tenant_id = record.event.tenant_id;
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
        replay_key: ActiveValue::Set(Some(request.key.clone())),
        payload_hash: ActiveValue::Set(Some(request.payload_hash.to_vec())),
        state: ActiveValue::Set(COMPLETED),
        outcome: ActiveValue::Set(None),
        response: ActiveValue::Set(Some(answer)),
        monitor_id: ActiveValue::Set(None),
        created_at: ActiveValue::Set(now),
        updated_at: ActiveValue::Set(now),
        expires_at: ActiveValue::Set(Some(now + ANSWER_LIFETIME)),
    };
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
