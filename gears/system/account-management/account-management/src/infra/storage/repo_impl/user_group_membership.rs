//! `SeaORM` adapter for [`UserGroupMembershipRepo`]. Links are stored and
//! deleted one by one only here. `lifecycle.rs` deletes the links of a tenant
//! that is hard-deleted.
//!
//! Both writes run in [`with_tenant_write`], like the writes to the groups
//! themselves, and `pending_deprovision.rs` records the deletion of a user in
//! the same way. So everything that the commit of an addition reads still holds
//! when it ends, except the grant mode: no writer takes a turn for it, and it
//! changes while a process starts. An addition that has read the old mode and
//! ends after the change counts as one before the change. A role that is
//! assigned since was allowed for every member that the group has or gets.
//!
//! Each addition compares the membership revision and leaves it as it is. Each
//! removal adds one to it. So additions of different users do not disturb each
//! other, and a removal invalidates every addition that is in progress.
//!
//! The deadline of an addition is a time of the database. Replicas with
//! different clocks agree on it.

use std::borrow::Cow;
use std::sync::Arc;

use account_management_sdk::reason;
use async_trait::async_trait;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ActiveValue, ColumnTrait, Condition, DbBackend, EntityTrait, FromQueryResult, QueryFilter,
    QuerySelect,
};
use time::OffsetDateTime;
use toolkit_db::odata::sea_orm_filter::{FieldToColumn, ODataFieldMapping, paginate_odata};
use toolkit_db::outbox::Outbox;
use toolkit_db::secure::{
    DbTx, SecureDeleteExt, SecureEntityExt, SecureInsertExt, SecureUpdateExt, TxAccessMode,
    TxConfig, TxIsolationLevel,
};
use toolkit_odata::filter::FilterField;
use toolkit_odata::{ODataOrderBy, ODataQuery, Page, SortDir};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::AmDbProvider;
use super::helpers::{TxError, id_eq, map_scope_to_tx};
use super::pending_deprovision::deletion_recorded;
use super::reads::map_listing_error;
use super::user_group::{
    LIST_LIMITS, StoredRequest, find_answer, group_key, read_request, refuse_deleting,
    store_answer, visible_group, with_tenant_write,
};
use super::user_group_grant_mode::load_mode;
use crate::domain::error::DomainError;
use crate::domain::user_group::grants::GrantMode;
use crate::domain::user_group::membership::model::{
    AdmissionLimits, AdmissionSnapshot, LinkFilter, MembershipLink,
};
use crate::domain::user_group::membership::query::MembershipField;
use crate::domain::user_group::membership::repo::UserGroupMembershipRepo;
use crate::domain::user_group::model::UserGroupModel;
use crate::domain::user_group::replay::{StoredAnswer, Written};
use crate::domain::user_group::repo::ChangeRecord;
use crate::infra::storage::entity::{tenants, user_group_memberships, user_groups};
use crate::infra::user_group::outbox;

/// `SeaORM` repository adapter for [`UserGroupMembershipRepo`].
pub struct UserGroupMembershipRepoImpl {
    db: Arc<AmDbProvider>,
    outbox: Arc<Outbox>,
    limits: AdmissionLimits,
}

impl UserGroupMembershipRepoImpl {
    /// `outbox` takes the audit events, see
    /// [`crate::infra::user_group::outbox`].
    #[must_use]
    pub fn new(db: Arc<AmDbProvider>, outbox: Arc<Outbox>, limits: AdmissionLimits) -> Self {
        Self { db, outbox, limits }
    }
}

#[async_trait]
impl UserGroupMembershipRepo for UserGroupMembershipRepoImpl {
    async fn snapshot(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
        mode: GrantMode,
        record: &ChangeRecord,
    ) -> Result<Written<AdmissionSnapshot>, DomainError> {
        let db = self.db.db();
        let backend = db.backend();
        let lifetime = self.limits.lifetime;
        let link = Link {
            tenant_id,
            group_id,
            user_id,
        };
        let scope = scope.clone();
        let record = record.clone();
        // One snapshot for all statements.
        let config = TxConfig {
            isolation: Some(TxIsolationLevel::RepeatableRead),
            access_mode: Some(TxAccessMode::ReadOnly),
        };
        db.transaction_ref_mapped_with_config(config, |tx| {
            Box::pin(async move {
                if let Some(answer) = stored_answer(tx, &record).await? {
                    return Ok(Written::Replayed(answer));
                }
                let group = admissible_group(tx, &scope, link).await?;
                demand_stored_mode(tx, mode).await?;
                Ok(Written::Fresh(AdmissionSnapshot {
                    membership_revision: group.membership_revision,
                    deadline: database_time(tx, backend, tenant_id).await? + lifetime,
                }))
            })
        })
        .await
        .map_err(TxError::into_domain)
    }

    async fn commit_addition(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
        mode: GrantMode,
        snapshot: &AdmissionSnapshot,
        record: &ChangeRecord,
    ) -> Result<Written<()>, DomainError> {
        let backend = self.db.db().backend();
        let max = self.limits.max_groups_per_user;
        let snapshot = *snapshot;
        let link = Link {
            tenant_id,
            group_id,
            user_id,
        };
        with_tenant_write(&self.db, tenant_id, || {
            let scope = scope.clone();
            let record = record.clone();
            let outbox = Arc::clone(&self.outbox);
            Box::new(move |tx: &DbTx<'_>| {
                Box::pin(async move {
                    // The same request can have finished while this one was
                    // checked.
                    if let Some(answer) = find_answer(tx, &record).await? {
                        return Ok(Written::Replayed(answer));
                    }
                    let now = database_time(tx, backend, tenant_id).await?;
                    let group = admissible_group(tx, &scope, link).await?;
                    demand_stored_mode(tx, mode).await?;
                    if now > snapshot.deadline
                        || group.membership_revision != snapshot.membership_revision
                    {
                        return Err(out_of_date(group_id).into());
                    }
                    if !link_exists(tx, link).await? {
                        refuse_too_many_groups(tx, link, max).await?;
                        insert_link(tx, &scope, link).await?;
                        outbox::enqueue(&outbox, tx, &record.event).await?;
                    }
                    store_answer(tx, &record, group_id, || Ok(StoredAnswer::no_content())).await?;
                    Ok(Written::Fresh(()))
                })
            })
        })
        .await
    }

    async fn remove(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        group_id: Uuid,
        user_id: Uuid,
        record: &ChangeRecord,
    ) -> Result<Written<()>, DomainError> {
        let link = Link {
            tenant_id,
            group_id,
            user_id,
        };
        with_tenant_write(&self.db, tenant_id, || {
            let scope = scope.clone();
            let record = record.clone();
            let outbox = Arc::clone(&self.outbox);
            Box::new(move |tx: &DbTx<'_>| {
                Box::pin(async move {
                    if let Some(answer) = find_answer(tx, &record).await? {
                        return Ok(Written::Replayed(answer));
                    }
                    let group = visible_group(tx, &scope, tenant_id, group_id).await?;
                    let removed = delete_link(tx, &scope, link).await?;
                    // Also without a link: an addition can be about to store it.
                    advance_membership_revision(tx, &scope, &group).await?;
                    if removed {
                        outbox::enqueue(&outbox, tx, &record.event).await?;
                    }
                    store_answer(tx, &record, group_id, || Ok(StoredAnswer::no_content())).await?;
                    Ok(Written::Fresh(()))
                })
            })
        })
        .await
    }

    async fn list(
        &self,
        scope: &AccessScope,
        tenant_id: Uuid,
        filter: &LinkFilter,
        query: &ODataQuery,
    ) -> Result<Page<MembershipLink>, DomainError> {
        let conn = self.db.conn()?;
        let links = user_group_memberships::Entity::find()
            .secure()
            .scope_with(scope)
            .filter(selection(tenant_id, filter));
        // The order of a later page comes from its cursor.
        let mut query = Cow::Borrowed(query);
        if query.cursor.is_none() {
            query.to_mut().order = ODataOrderBy::empty()
                .ensure_tiebreaker(MembershipField::UserId.name(), SortDir::Asc);
        }
        paginate_odata::<MembershipField, MembershipODataMapper, _, _, _, _>(
            links,
            &conn,
            &query,
            (MembershipField::GroupId.name(), SortDir::Asc),
            LIST_LIMITS,
            |link| MembershipLink {
                user_id: link.user_id,
                group_id: link.group_id,
            },
        )
        .await
        .map_err(|err| map_listing_error("list_user_group_memberships", err.into()))
    }
}

/// The links of one tenant that `filter` selects.
fn selection(tenant_id: Uuid, filter: &LinkFilter) -> Condition {
    let in_tenant = Condition::all().add(user_group_memberships::Column::TenantId.eq(tenant_id));
    in_tenant.add(match filter {
        LinkFilter::Users(users) => {
            user_group_memberships::Column::UserId.is_in(users.iter().copied())
        }
        LinkFilter::Group(group_id) => user_group_memberships::Column::GroupId.eq(*group_id),
    })
}

/// The columns behind the order of the pages.
struct MembershipODataMapper;

impl FieldToColumn<MembershipField> for MembershipODataMapper {
    type Column = user_group_memberships::Column;

    fn map_field(field: MembershipField) -> user_group_memberships::Column {
        match field {
            MembershipField::UserId => user_group_memberships::Column::UserId,
            MembershipField::GroupId => user_group_memberships::Column::GroupId,
        }
    }
}

impl ODataFieldMapping<MembershipField> for MembershipODataMapper {
    type Entity = user_group_memberships::Entity;

    fn extract_cursor_value(
        link: &user_group_memberships::Model,
        field: MembershipField,
    ) -> sea_orm::Value {
        match field {
            MembershipField::UserId => link.user_id.into(),
            MembershipField::GroupId => link.group_id.into(),
        }
    }
}

/// A user in a group of the same tenant.
#[derive(Clone, Copy)]
#[allow(
    clippy::struct_field_names,
    reason = "the names of the columns, and a link consists of ids only"
)]
struct Link {
    tenant_id: Uuid,
    group_id: Uuid,
    user_id: Uuid,
}

impl Link {
    /// The primary key of `user_group_memberships`.
    fn key(self) -> Condition {
        Condition::all()
            .add(user_group_memberships::Column::TenantId.eq(self.tenant_id))
            .add(user_group_memberships::Column::GroupId.eq(self.group_id))
            .add(user_group_memberships::Column::UserId.eq(self.user_id))
    }
}

/// The answer to give again, read without a write.
async fn stored_answer(
    tx: &DbTx<'_>,
    record: &ChangeRecord,
) -> Result<Option<StoredAnswer>, TxError> {
    match &record.replay {
        Some(request) => read_request(tx, record.event.tenant_id, request).await?,
        None => StoredRequest::Absent,
    }
    .into_answer()
}

/// The group of the link, if the caller can see it and neither the group nor
/// the user is being deleted.
async fn admissible_group(
    tx: &DbTx<'_>,
    scope: &AccessScope,
    link: Link,
) -> Result<UserGroupModel, TxError> {
    let group = visible_group(tx, scope, link.tenant_id, link.group_id).await?;
    refuse_deleting(&group)?;
    if deletion_recorded(tx, link.tenant_id, link.user_id).await? {
        return Err(DomainError::UserGroupConflict {
            reason: reason::aborted::USER_DELETION_PENDING,
            detail: format!("user {} is being deleted", link.user_id),
        }
        .into());
    }
    Ok(group)
}

/// Refuse an addition while another mode is stored than the one of this
/// process, or none. AM cannot tell which of the two is right, and a wrong one
/// would hand out roles without a check.
///
/// It is no conflict: the same request would fail here until the operator has
/// started every process with the same mode. The log has both modes, the client
/// does not get them.
async fn demand_stored_mode(tx: &DbTx<'_>, mode: GrantMode) -> Result<(), TxError> {
    let stored = load_mode(tx).await?.map(|stored| stored.mode);
    if stored == Some(mode.into()) {
        return Ok(());
    }
    tracing::error!(
        process = %mode,
        stored = %stored.map_or_else(|| "none".to_owned(), |stored| stored.to_string()),
        "the stored grant mode is not the one of this process; no member can be added. Restart \
         one replica with the wanted `user_groups.grants.mode` to settle it, also when all \
         replicas have that setting already"
    );
    Err(DomainError::service_unavailable("the user group grant mode is being changed").into())
}

/// The snapshot of an addition is not true any more.
fn out_of_date(group_id: Uuid) -> DomainError {
    DomainError::UserGroupConflict {
        reason: reason::aborted::GROUP_CHANGED,
        detail: format!(
            "user group {group_id} changed while the new member was checked, or the checks took \
             too long. Nothing was changed, and the request can be sent again with the same \
             `Idempotency-Key`"
        ),
    }
}

#[derive(FromQueryResult)]
struct DatabaseTime {
    now: OffsetDateTime,
}

/// The time of the database at this statement, and not at the start of the
/// transaction, which can have waited for its turn since. The row of the tenant
/// is read only to have something to select from.
async fn database_time(
    tx: &DbTx<'_>,
    backend: DbBackend,
    tenant_id: Uuid,
) -> Result<OffsetDateTime, TxError> {
    let now = Expr::cust(match backend {
        DbBackend::Sqlite => "strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
        _ => "clock_timestamp()",
    });
    let rows = tenants::Entity::find()
        .secure()
        .scope_with(&AccessScope::allow_all())
        .filter(id_eq(tenant_id))
        .project_all(tx, |tenant| {
            tenant
                .select_only()
                .column_as(now, "now")
                .into_model::<DatabaseTime>()
        })
        .await
        .map_err(map_scope_to_tx)?;
    let time = rows
        .first()
        .ok_or_else(|| DomainError::internal(format!("tenant {tenant_id} has no row")))?;
    Ok(time.now)
}

async fn link_exists(tx: &DbTx<'_>, link: Link) -> Result<bool, TxError> {
    let row = user_group_memberships::Entity::find()
        .secure()
        .scope_with(&AccessScope::for_tenant(link.tenant_id))
        .filter(link.key())
        .one(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(row.is_some())
}

/// Refuse another group for a user who is in `max` groups of the tenant. The
/// scope of the caller plays no part: a group that the caller cannot see counts
/// too.
async fn refuse_too_many_groups(tx: &DbTx<'_>, link: Link, max: u32) -> Result<(), TxError> {
    let groups = user_group_memberships::Entity::find()
        .secure()
        .scope_with(&AccessScope::for_tenant(link.tenant_id))
        .filter(Condition::all().add(user_group_memberships::Column::UserId.eq(link.user_id)))
        .count(tx)
        .await
        .map_err(map_scope_to_tx)?;
    if groups >= u64::from(max) {
        return Err(DomainError::UserGroupMembershipQuotaExceeded { max }.into());
    }
    Ok(())
}

async fn insert_link(tx: &DbTx<'_>, scope: &AccessScope, link: Link) -> Result<(), TxError> {
    let row = user_group_memberships::ActiveModel {
        tenant_id: ActiveValue::Set(link.tenant_id),
        group_id: ActiveValue::Set(link.group_id),
        user_id: ActiveValue::Set(link.user_id),
    };
    user_group_memberships::Entity::insert(row)
        .secure()
        .scope_unchecked(scope)
        .map_err(map_scope_to_tx)?
        .exec(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(())
}

/// Delete the link. `false` when there was none.
async fn delete_link(tx: &DbTx<'_>, scope: &AccessScope, link: Link) -> Result<bool, TxError> {
    let deleted = user_group_memberships::Entity::delete_many()
        .filter(link.key())
        .secure()
        .scope_with(scope)
        .exec(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(deleted.rows_affected > 0)
}

/// Add one to the membership revision of the group. The version stays, because
/// it belongs to what a client sees of the group.
async fn advance_membership_revision(
    tx: &DbTx<'_>,
    scope: &AccessScope,
    group: &UserGroupModel,
) -> Result<(), TxError> {
    let updated = user_groups::Entity::update_many()
        .col_expr(
            user_groups::Column::MembershipRevision,
            Expr::value(group.membership_revision + 1),
        )
        .secure()
        .filter(group_key(group.tenant_id, group.id))
        .scope_with(scope)
        .exec(tx)
        .await
        .map_err(map_scope_to_tx)?;
    if updated.rows_affected != 1 {
        return Err(DomainError::internal(format!(
            "the update of user group {} changed {} rows",
            group.id, updated.rows_affected
        ))
        .into());
    }
    Ok(())
}
