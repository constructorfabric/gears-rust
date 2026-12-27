//! `SeaORM` adapter for [`UserGroupMembershipRepo`]. Links are stored and
//! deleted only here: one by one, all links of a deleted user for
//! `pending_deprovision.rs`, and all links of a deleted group for
//! `user_group_deletion.rs`. `lifecycle.rs` deletes the links of a tenant that
//! is hard-deleted.
//!
//! Every write takes the write row of the tenant ([`with_tenant_write`]), like
//! the writes to the groups themselves and to the record of a user deletion. So
//! everything that the commit of an addition reads still holds when it ends,
//! except the grant mode: no writer takes a turn for it, and it changes while a
//! process starts. An addition that has read the old mode and ends after the
//! change counts as one before the change. A role that is assigned since was
//! allowed for every member that the group has or gets.
//!
//! An addition is out of date when its user was removed from its group after the
//! snapshot. So each removal leaves a row in `user_group_removals`, with the
//! number of its write transaction, and the snapshot has the number of the last
//! write before it. Additions and removals of different users do not disturb each
//! other. The membership revision belongs to the state of the group, see
//! `user_group_deletion.rs`. An addition compares it too and leaves it as it is.
//!
//! Whether an addition is valid is decided in the domain, see
//! [`admission`](crate::domain::user_group::membership::admission). Here are the
//! lock, the reads and the writes.
//!
//! The deadline of an addition and the time of a removal are times of the
//! database. Replicas with different clocks agree on them. `retention.rs` deletes
//! the row of a removal when no addition from before it can commit any more.

use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use sea_orm::{
    ActiveValue, ColumnTrait, Condition, DbBackend, EntityTrait, QueryFilter, QueryOrder,
};
use toolkit_db::odata::sea_orm_filter::{FieldToColumn, ODataFieldMapping, paginate_odata_typed};
use toolkit_db::outbox::Outbox;
use toolkit_db::secure::{
    DbTx, SecureDeleteExt, SecureEntityExt, SecureInsertExt, SecureOnConflict, TxAccessMode,
    TxConfig, TxIsolationLevel,
};
use toolkit_odata::filter::FilterField;
use toolkit_odata::{ODataOrderBy, ODataQuery, Page, SortDir};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::AmDbProvider;
use super::clock::database_time;
use super::helpers::{TxError, map_scope_to_tx};
use super::pending_deprovision::deletion_recorded;
use super::reads::map_listing_error;
use super::tenant_writers::{with_tenant_write, write_revision};
use super::user_group::{LIST_LIMITS, visible_group};
use super::user_group_grant_mode::load_mode;
use super::user_group_replay::{find_answer, read_answer, store_answer};
use crate::domain::error::DomainError;
use crate::domain::user_group::audit::{GroupAuditEvent, Operation, RequestedBy};
use crate::domain::user_group::grants::{GrantMode, refuse_other_mode};
use crate::domain::user_group::membership::admission::{
    Addition, AdditionFacts, Eligibility, Refusal, Standing,
};
use crate::domain::user_group::membership::model::{
    AdmissionLimits, AdmissionSnapshot, LinkFilter, MembershipLink,
};
use crate::domain::user_group::membership::query::MembershipField;
use crate::domain::user_group::membership::repo::UserGroupMembershipRepo;
use crate::domain::user_group::replay::{KeyedOperation, RequestIdentity, StoredAnswer, Written};
use crate::domain::user_group::repo::ChangeRecord;
use crate::infra::storage::entity::{user_group_memberships, user_group_removals};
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
        replay: Option<&RequestIdentity>,
    ) -> Result<Option<AdmissionSnapshot>, DomainError> {
        let db = self.db.db();
        let backend = db.backend();
        let lifetime = self.limits.lifetime;
        let link = Link {
            tenant_id,
            group_id,
            user_id,
        };
        let (scope, replay) = (scope.clone(), replay.cloned());
        // One snapshot for all statements.
        let config = TxConfig {
            isolation: Some(TxIsolationLevel::RepeatableRead),
            access_mode: Some(TxAccessMode::ReadOnly),
        };
        db.transaction_ref_mapped_with_config(config, |tx| {
            Box::pin(async move {
                if let Some(request) = &replay
                    && let Some(answer) = read_answer(tx, &scope, tenant_id, request).await?
                {
                    answer.into_member()?;
                    return Ok(None);
                }
                let eligibility = eligibility(tx, &scope, link).await?;
                let admitted = eligibility.demand(mode);
                admitted.map_err(|refusal| refused(refusal, mode, tenant_id))?;
                Ok(Some(AdmissionSnapshot {
                    membership_revision: eligibility.group.membership_revision,
                    write_revision: write_revision(tx, tenant_id).await?,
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
        let (scope, record) = (scope.clone(), record.clone());
        let outbox = Arc::clone(&self.outbox);
        with_tenant_write(&self.db, tenant_id, move || {
            let (scope, record) = (scope.clone(), record.clone());
            let outbox = Arc::clone(&outbox);
            Box::new(move |tx: &DbTx<'_>| {
                Box::pin(async move {
                    // The same request can have finished while this one was
                    // checked.
                    let operation = KeyedOperation::AddMember { group_id, user_id };
                    let replay = record.request(operation);
                    let replay = replay.as_ref();
                    if let Some(answer) = find_answer(tx, &scope, tenant_id, replay).await? {
                        return Ok(Written::Replayed(answer.into_member()?));
                    }
                    let facts = AdditionFacts {
                        eligibility: eligibility(tx, &scope, link).await?,
                        removed_since: removed_after(tx, link, snapshot.write_revision).await?,
                        // Not before the two above, see `AdditionFacts::now`.
                        now: database_time(tx, backend, tenant_id).await?,
                        standing: standing(tx, link).await?,
                    };
                    let decided = facts.decide(mode, &snapshot, max);
                    let addition = decided.map_err(|refusal| refused(refusal, mode, tenant_id))?;
                    if addition == Addition::StoreLink {
                        insert_link(tx, &scope, link).await?;
                        let event = record.event(Operation::AddMember, tenant_id, group_id);
                        outbox::enqueue(&outbox, tx, event.with_user(user_id)).await?;
                    }
                    store_answer(tx, tenant_id, replay, group_id, || StoredAnswer::Member).await?;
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
        let backend = self.db.db().backend();
        let link = Link {
            tenant_id,
            group_id,
            user_id,
        };
        let (scope, record) = (scope.clone(), record.clone());
        let outbox = Arc::clone(&self.outbox);
        with_tenant_write(&self.db, tenant_id, move || {
            let (scope, record) = (scope.clone(), record.clone());
            let outbox = Arc::clone(&outbox);
            Box::new(move |tx: &DbTx<'_>| {
                Box::pin(async move {
                    let operation = KeyedOperation::RemoveMember { group_id, user_id };
                    let replay = record.request(operation);
                    let replay = replay.as_ref();
                    if let Some(answer) = find_answer(tx, &scope, tenant_id, replay).await? {
                        return Ok(Written::Replayed(answer.into_member()?));
                    }
                    visible_group(tx, &scope, tenant_id, group_id).await?;
                    let removed = delete_link(tx, &scope, link).await?;
                    // Also without a link: an addition can be about to store it.
                    remember_removal(tx, backend, link).await?;
                    if removed {
                        let event = record.event(Operation::RemoveMember, tenant_id, group_id);
                        outbox::enqueue(&outbox, tx, event.with_user(user_id)).await?;
                    }
                    store_answer(tx, tenant_id, replay, group_id, || StoredAnswer::Member).await?;
                    Ok(Written::Fresh(()))
                })
            })
        })
        .await
    }

    async fn delete_old_removals(&self, limit: u64) -> Result<u64, DomainError> {
        super::retention::delete_old_removals(&self.db, limit).await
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
        paginate_odata_typed::<MembershipField, MembershipODataMapper, _, _, _, _, _>(
            links,
            &conn,
            &query,
            (MembershipField::GroupId.name(), SortDir::Asc),
            LIST_LIMITS,
            |link| {
                Ok(MembershipLink {
                    user_id: link.user_id,
                    group_id: link.group_id,
                })
            },
        )
        .await
        .map_err(|err| map_listing_error("list_user_group_memberships", err))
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

/// The error of a refusal. Another grant mode leaves a line for the operator.
fn refused(refusal: Refusal, process: GrantMode, tenant_id: Uuid) -> DomainError {
    match refusal {
        Refusal::Error(err) => err,
        Refusal::OtherMode(stored) => refuse_other_mode(process, stored, tenant_id),
    }
}

/// What decides whether the link can be stored at all. The caller must see the group.
async fn eligibility(
    tx: &DbTx<'_>,
    scope: &AccessScope,
    link: Link,
) -> Result<Eligibility, TxError> {
    Ok(Eligibility {
        group: visible_group(tx, scope, link.tenant_id, link.group_id).await?,
        user_is_being_deleted: deletion_recorded(tx, link.tenant_id, link.user_id).await?,
        stored_mode: load_mode(tx).await?.map(|stored| stored.mode),
    })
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

/// Whether the user is in the group, and else in how many others. The scope of the
/// caller plays no part: a group that the caller cannot see counts too.
async fn standing(tx: &DbTx<'_>, link: Link) -> Result<Standing, TxError> {
    if link_exists(tx, link).await? {
        return Ok(Standing::Member);
    }
    let groups = user_group_memberships::Entity::find()
        .secure()
        .scope_with(&AccessScope::for_tenant(link.tenant_id))
        .filter(Condition::all().add(user_group_memberships::Column::UserId.eq(link.user_id)))
        .count(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(Standing::NoMember { groups })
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

/// Whether the user was removed from the group by a write with a higher number.
async fn removed_after(tx: &DbTx<'_>, link: Link, write_revision: i64) -> Result<bool, TxError> {
    use user_group_removals::{Column, Entity};
    let later = Condition::all()
        .add(Column::GroupId.eq(link.group_id))
        .add(Column::UserId.eq(link.user_id))
        .add(Column::Revision.gt(write_revision));
    let removal = Entity::find()
        .secure()
        .scope_with(&AccessScope::for_tenant(link.tenant_id))
        .filter(later)
        .one(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(removal.is_some())
}

/// Store that this transaction removes the user from the group, in the place of
/// an earlier removal. It ends the additions that have a snapshot from before.
async fn remember_removal(tx: &DbTx<'_>, backend: DbBackend, link: Link) -> Result<(), TxError> {
    use user_group_removals::{ActiveModel, Column, Entity};
    let Link {
        tenant_id,
        group_id,
        user_id,
    } = link;
    let row = ActiveModel {
        tenant_id: ActiveValue::Set(tenant_id),
        group_id: ActiveValue::Set(group_id),
        user_id: ActiveValue::Set(user_id),
        revision: ActiveValue::Set(write_revision(tx, tenant_id).await?),
        removed_at: ActiveValue::Set(database_time(tx, backend, tenant_id).await?),
    };
    let key = [Column::TenantId, Column::GroupId, Column::UserId];
    let on_conflict = SecureOnConflict::<Entity>::columns(key)
        .update_columns([Column::Revision, Column::RemovedAt])
        .map_err(map_scope_to_tx)?;
    Entity::insert(row)
        .secure()
        .scope_unchecked(&AccessScope::for_tenant(tenant_id))
        .map_err(map_scope_to_tx)?
        .on_conflict(on_conflict)
        .exec(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(())
}

/// Delete every link of a user who is gone. The caller holds the write row of the
/// tenant and stores the record of the deletion. The record stops the additions
/// of this user, so nothing has to be remembered here.
pub(super) async fn delete_links_of_user(
    tx: &DbTx<'_>,
    outbox: &Outbox,
    tenant_id: Uuid,
    user_id: Uuid,
    requested_by: Option<&RequestedBy>,
) -> Result<(), TxError> {
    let scope = AccessScope::for_tenant(tenant_id);
    let of_user = Condition::all()
        .add(user_group_memberships::Column::TenantId.eq(tenant_id))
        .add(user_group_memberships::Column::UserId.eq(user_id));
    let links = user_group_memberships::Entity::find()
        .order_by_asc(user_group_memberships::Column::GroupId)
        .secure()
        .scope_with(&scope)
        .filter(of_user.clone())
        .all(tx)
        .await
        .map_err(map_scope_to_tx)?;
    if links.is_empty() {
        return Ok(());
    }
    user_group_memberships::Entity::delete_many()
        .filter(of_user)
        .secure()
        .scope_with(&scope)
        .exec(tx)
        .await
        .map_err(map_scope_to_tx)?;
    let events = links.iter().map(|link| {
        GroupAuditEvent::left_by_deletion(requested_by.cloned(), tenant_id, link.group_id, user_id)
    });
    outbox::enqueue_all(outbox, tx, events).await
}

/// Delete every link of a group that is about to go. The caller holds the write
/// row of the tenant, so nobody adds another one.
pub(super) async fn delete_links_of_group(
    tx: &DbTx<'_>,
    tenant_id: Uuid,
    group_id: Uuid,
) -> Result<(), TxError> {
    let of_group = Condition::all()
        .add(user_group_memberships::Column::TenantId.eq(tenant_id))
        .add(user_group_memberships::Column::GroupId.eq(group_id));
    user_group_memberships::Entity::delete_many()
        .filter(of_group)
        .secure()
        .scope_with(&AccessScope::for_tenant(tenant_id))
        .exec(tx)
        .await
        .map_err(map_scope_to_tx)?;
    Ok(())
}
