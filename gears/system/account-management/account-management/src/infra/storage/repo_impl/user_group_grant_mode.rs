//! `SeaORM` adapter for [`GrantModeRepo`].
//!
//! Every write is one statement that names what it expects to find, so two
//! processes that start at the same moment cannot overwrite each other. A change
//! names the revision that was read, so it fails also when the mode has changed
//! and come back since.
//!
//! No caller stands behind these statements, so they run under
//! `AccessScope::allow_all()`.

use std::sync::Arc;

use async_trait::async_trait;
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveValue, ColumnTrait, Condition, DbErr, EntityTrait, Order, QueryFilter};
use time::OffsetDateTime;
use toolkit_db::secure::{
    DBRunner, ScopeError, SecureEntityExt, SecureInsertExt, SecureOnConflict, SecureUpdateExt,
};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::AmDbProvider;
use super::helpers::{TxError, map_scope_err, map_scope_to_tx};
use crate::domain::error::DomainError;
use crate::domain::user_group::grants::{
    GrantModeRecord, GrantModeRepo, GroupRef, StoredGrantMode,
};
use crate::infra::storage::entity::user_group_grant_mode::ROW_ID;
use crate::infra::storage::entity::{user_group_grant_mode, user_groups};

/// The size of the pages of [`GrantModeRepo::groups_after`].
const GROUP_PAGE: u64 = 500;

/// `SeaORM` repository adapter for [`GrantModeRepo`].
pub struct GrantModeRepoImpl {
    db: Arc<AmDbProvider>,
}

impl GrantModeRepoImpl {
    #[must_use]
    pub fn new(db: Arc<AmDbProvider>) -> Self {
        Self { db }
    }
}

/// The stored mode, `None` before the first start. A transaction can call it
/// too: the mode of another process counts only together with what else the
/// transaction reads.
pub(super) async fn load_mode(runner: &impl DBRunner) -> Result<Option<GrantModeRecord>, TxError> {
    let row = user_group_grant_mode::Entity::find()
        .secure()
        .scope_with(&AccessScope::allow_all())
        .one(runner)
        .await
        .map_err(map_scope_to_tx)?;
    let Some(row) = row else {
        return Ok(None);
    };
    Ok(Some(GrantModeRecord {
        mode: decode_mode(row.mode)?,
        revision: row.revision,
    }))
}

pub(super) fn decode_mode(value: i16) -> Result<StoredGrantMode, DomainError> {
    StoredGrantMode::from_smallint(value).ok_or_else(|| {
        DomainError::internal(format!(
            "user_group_grant_mode.mode out-of-domain value: {value}"
        ))
    })
}

#[async_trait]
impl GrantModeRepo for GrantModeRepoImpl {
    async fn load(&self) -> Result<Option<GrantModeRecord>, DomainError> {
        let conn = self.db.conn()?;
        load_mode(&conn).await.map_err(TxError::into_domain)
    }

    async fn store_first(&self, mode: StoredGrantMode) -> Result<GrantModeRecord, DomainError> {
        let row = user_group_grant_mode::ActiveModel {
            id: ActiveValue::Set(ROW_ID),
            mode: ActiveValue::Set(mode.as_smallint()),
            revision: ActiveValue::Set(1),
            updated_at: ActiveValue::Set(OffsetDateTime::now_utc()),
        };
        let mut keep_the_other = SecureOnConflict::<user_group_grant_mode::Entity>::columns([
            user_group_grant_mode::Column::Id,
        ]);
        keep_the_other.inner_mut().do_nothing();
        let inserted = {
            let conn = self.db.conn()?;
            user_group_grant_mode::Entity::insert(row)
                .secure()
                .scope_unchecked(&AccessScope::allow_all())
                .map_err(map_scope_err)?
                .on_conflict(keep_the_other)
                .exec(&conn)
                .await
        };
        match inserted {
            // `RecordNotInserted` is the `DO NOTHING` arm.
            Ok(_) | Err(ScopeError::Db(DbErr::RecordNotInserted)) => {}
            Err(err) => return Err(map_scope_err(err)),
        }
        self.load().await?.ok_or_else(|| {
            DomainError::internal("user_group_grant_mode has no row after its insert")
        })
    }

    async fn change(
        &self,
        from: GrantModeRecord,
        to: StoredGrantMode,
    ) -> Result<Option<GrantModeRecord>, DomainError> {
        let changed = GrantModeRecord {
            mode: to,
            revision: from.revision + 1,
        };
        let conn = self.db.conn()?;
        let updated = user_group_grant_mode::Entity::update_many()
            .col_expr(
                user_group_grant_mode::Column::Mode,
                Expr::value(changed.mode.as_smallint()),
            )
            .col_expr(
                user_group_grant_mode::Column::Revision,
                Expr::value(changed.revision),
            )
            .col_expr(
                user_group_grant_mode::Column::UpdatedAt,
                Expr::value(OffsetDateTime::now_utc()),
            )
            .filter(
                Condition::all()
                    .add(user_group_grant_mode::Column::Id.eq(ROW_ID))
                    .add(user_group_grant_mode::Column::Mode.eq(from.mode.as_smallint()))
                    .add(user_group_grant_mode::Column::Revision.eq(from.revision)),
            )
            .secure()
            .scope_with(&AccessScope::allow_all())
            .exec(&conn)
            .await
            .map_err(map_scope_err)?;
        Ok((updated.rows_affected == 1).then_some(changed))
    }

    async fn groups_after(&self, after: Option<Uuid>) -> Result<Vec<GroupRef>, DomainError> {
        let conn = self.db.conn()?;
        // The id of a group is unique across tenants, so it is enough to order
        // all of them.
        let next = after.map(|id| user_groups::Column::Id.gt(id));
        let groups = user_groups::Entity::find()
            .secure()
            .scope_with(&AccessScope::allow_all())
            .filter(Condition::all().add_option(next))
            .order_by(user_groups::Column::Id, Order::Asc)
            .limit(GROUP_PAGE)
            .all(&conn)
            .await
            .map_err(map_scope_err)?;
        Ok(groups
            .into_iter()
            .map(|group| GroupRef {
                tenant_id: group.tenant_id,
                group_id: group.id,
            })
            .collect())
    }
}
