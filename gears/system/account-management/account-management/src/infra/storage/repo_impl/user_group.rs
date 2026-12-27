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
//! the answer of the first, see [`user_group_replay`](super::user_group_replay).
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

use account_management_sdk::{UserGroup, UserGroupFilterField};
use async_trait::async_trait;
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveValue, ColumnTrait, Condition, DbErr, EntityTrait};
use time::OffsetDateTime;
use toolkit_db::odata::sea_orm_filter::{
    FieldToColumn, LimitCfg, ODataFieldMapping, paginate_odata_typed,
};
use toolkit_db::outbox::Outbox;
use toolkit_db::secure::{
    DBRunner, DbTx, ScopeError, SecureEntityExt, SecureInsertExt, SecureUpdateExt,
    is_unique_violation,
};
use toolkit_odata::filter::{FilterOp, ODataValue};
use toolkit_odata::{ODataOrderBy, ODataQuery, Page, SortDir};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::AmDbProvider;
use super::helpers::{TxError, map_scope_err, map_scope_to_tx};
use super::reads::map_listing_error;
use super::tenant_writers::with_tenant_write;
use super::user_group_replay::{find_answer, read_answer, store_answer};
use crate::domain::error::{DomainError, UserGroupConflictReason};
use crate::domain::user_group::audit::Operation;
use crate::domain::user_group::model::{
    NewUserGroup, UserGroupModel, UserGroupPatch, UserGroupState, compose,
};
use crate::domain::user_group::replay::{KeyedOperation, RequestIdentity, StoredAnswer, Written};
use crate::domain::user_group::repo::{ChangeRecord, UserGroupRepo};
use crate::infra::storage::entity::user_groups;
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
    ) -> Result<Written<UserGroup>, DomainError> {
        let tenant_id = new.tenant_id;
        let (scope, new, record) = (scope.clone(), new.clone(), record.clone());
        let outbox = Arc::clone(&self.outbox);
        with_tenant_write(&self.db, tenant_id, move || {
            let (scope, new, record) = (scope.clone(), new.clone(), record.clone());
            let outbox = Arc::clone(&outbox);
            Box::new(move |tx: &DbTx<'_>| {
                Box::pin(async move {
                    let replay = record.request(KeyedOperation::CreateGroup);
                    let replay = replay.as_ref();
                    if let Some(answer) = find_answer(tx, &scope, tenant_id, replay).await? {
                        return Ok(Written::Replayed(answer.into_group()?));
                    }
                    let group: UserGroup = create_tx(tx, scope, new).await?.into();
                    let event = record.event(Operation::CreateGroup, tenant_id, group.id);
                    outbox::enqueue(&outbox, tx, event).await?;
                    let answer = || StoredAnswer::Group(group.clone());
                    store_answer(tx, tenant_id, replay, group.id, answer).await?;
                    Ok(Written::Fresh(group))
                })
            })
        })
        .await
    }

    async fn find_answer(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        request: &RequestIdentity,
    ) -> Result<Option<StoredAnswer>, DomainError> {
        let conn = self.db.conn()?;
        read_answer(&conn, scope, tenant_id, request)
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
            .map_err(TxError::into_domain)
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
            .map_err(map_scope_err)?;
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
        paginate_odata_typed::<UserGroupFilterField, UserGroupODataMapper, _, _, _, _, _>(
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
    ) -> Result<Written<UserGroup>, DomainError> {
        let (scope, patch, record) = (scope.clone(), patch.clone(), record.clone());
        let outbox = Arc::clone(&self.outbox);
        with_tenant_write(&self.db, tenant_id, move || {
            let (scope, patch, record) = (scope.clone(), patch.clone(), record.clone());
            let outbox = Arc::clone(&outbox);
            Box::new(move |tx: &DbTx<'_>| {
                Box::pin(async move {
                    // Before the version check: a repeated request carries the
                    // version from before its own change.
                    let replay = record.request(KeyedOperation::RenameGroup(group_id));
                    let replay = replay.as_ref();
                    if let Some(answer) = find_answer(tx, &scope, tenant_id, replay).await? {
                        return Ok(Written::Replayed(answer.into_group()?));
                    }
                    let group =
                        update_tx(tx, scope, tenant_id, group_id, expected_version, patch).await?;
                    let group = UserGroup::from(group);
                    // A patch that changes nothing keeps the version.
                    if group.version != expected_version {
                        let event = record.event(Operation::RenameGroup, tenant_id, group.id);
                        outbox::enqueue(&outbox, tx, event).await?;
                    }
                    let answer = || StoredAnswer::Group(group.clone());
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
    ///
    /// `PostgreSQL` refuses every text with U+0000, so it is an error of the filter.
    fn map_value(
        _field: UserGroupFilterField,
        _op: FilterOp,
        value: &ODataValue,
    ) -> Result<ODataValue, String> {
        Ok(match value {
            ODataValue::String(text) if text.contains('\0') => {
                return Err("no name contains U+0000".to_owned());
            }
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

async fn create_tx(
    tx: &DbTx<'_>,
    scope: AccessScope,
    new: NewUserGroup,
) -> Result<UserGroupModel, TxError> {
    let name_key = new.name.key();
    refuse_taken_name(tx, new.tenant_id, new.id, &name_key).await?;
    let now = OffsetDateTime::now_utc();
    let row = user_groups::ActiveModel {
        tenant_id: ActiveValue::Set(new.tenant_id),
        id: ActiveValue::Set(new.id),
        name: ActiveValue::Set(new.name.as_str().to_owned()),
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
    group.demand_version(expected_version)?;
    group.refuse_deleting()?;

    let Some(name) = patch.name.filter(|name| name.as_str() != group.name) else {
        return Ok(group);
    };
    let name_key = name.key();
    refuse_taken_name(tx, tenant_id, group_id, &name_key).await?;

    let updated = user_groups::Entity::update_many()
        .col_expr(user_groups::Column::Name, Expr::value(name.as_str()))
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
        reason: UserGroupConflictReason::NameTaken,
        detail: "another user group of the tenant has this name".to_owned(),
    }
}

pub(super) fn group_not_found(group_id: Uuid) -> DomainError {
    DomainError::UserGroupNotFound {
        detail: format!("user group {group_id} not found"),
        resource: group_id.to_string(),
    }
}

/// A group the caller names, under the caller's scope.
pub(super) async fn visible_group(
    tx: &DbTx<'_>,
    scope: &AccessScope,
    tenant_id: Uuid,
    group_id: Uuid,
) -> Result<UserGroupModel, TxError> {
    let group = load_group(tx, scope, tenant_id, group_id).await?;
    Ok(group.ok_or_else(|| group_not_found(group_id))?)
}

pub(super) async fn load_group(
    runner: &impl DBRunner,
    scope: &AccessScope,
    tenant_id: Uuid,
    group_id: Uuid,
) -> Result<Option<UserGroupModel>, TxError> {
    let row = user_groups::Entity::find()
        .secure()
        .scope_with(scope)
        .filter(group_key(tenant_id, group_id))
        .one(runner)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(row.map(entity_to_model).transpose()?)
}

pub(super) fn group_key(tenant_id: Uuid, group_id: Uuid) -> Condition {
    Condition::all()
        .add(user_groups::Column::TenantId.eq(tenant_id))
        .add(user_groups::Column::Id.eq(group_id))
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
