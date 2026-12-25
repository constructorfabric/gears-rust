//! `SeaORM` adapter for [`GrantModeRepo`].
//!
//! Every write is one statement that names what it expects to find, so two
//! processes that start at the same moment cannot overwrite each other.
//!
//! No caller stands behind these statements, so they run under
//! `AccessScope::allow_all()`.

use std::sync::Arc;

use async_trait::async_trait;
use sea_orm::sea_query::Expr;
use sea_orm::{ActiveValue, ColumnTrait, Condition, DbErr, EntityTrait, Order, QueryFilter};
use time::OffsetDateTime;
use toolkit_db::secure::{
    ScopeError, SecureEntityExt, SecureInsertExt, SecureOnConflict, SecureUpdateExt,
};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::AmDbProvider;
use super::helpers::map_scope_err;
use crate::domain::error::DomainError;
use crate::domain::user_group::grants::{GrantMode, GrantModeRepo, GroupRef};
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

#[async_trait]
impl GrantModeRepo for GrantModeRepoImpl {
    async fn load(&self) -> Result<Option<GrantMode>, DomainError> {
        let conn = self.db.conn()?;
        user_group_grant_mode::Entity::find()
            .secure()
            .scope_with(&AccessScope::allow_all())
            .one(&conn)
            .await
            .map_err(map_scope_err)?
            .map(|row| {
                GrantMode::from_smallint(row.mode).ok_or_else(|| {
                    DomainError::internal(format!(
                        "user_group_grant_mode.mode out-of-domain value: {}",
                        row.mode
                    ))
                })
            })
            .transpose()
    }

    async fn store_first(&self, mode: GrantMode) -> Result<GrantMode, DomainError> {
        let row = user_group_grant_mode::ActiveModel {
            id: ActiveValue::Set(ROW_ID),
            mode: ActiveValue::Set(mode.as_smallint()),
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

    async fn change(&self, from: GrantMode, to: GrantMode) -> Result<bool, DomainError> {
        let conn = self.db.conn()?;
        let updated = user_group_grant_mode::Entity::update_many()
            .col_expr(
                user_group_grant_mode::Column::Mode,
                Expr::value(to.as_smallint()),
            )
            .col_expr(
                user_group_grant_mode::Column::UpdatedAt,
                Expr::value(OffsetDateTime::now_utc()),
            )
            .filter(
                Condition::all()
                    .add(user_group_grant_mode::Column::Id.eq(ROW_ID))
                    .add(user_group_grant_mode::Column::Mode.eq(from.as_smallint())),
            )
            .secure()
            .scope_with(&AccessScope::allow_all())
            .exec(&conn)
            .await
            .map_err(map_scope_err)?;
        Ok(updated.rows_affected == 1)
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
