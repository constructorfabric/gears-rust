//! `SeaORM` adapter for [`LinkedUserRepo`].
//!
//! The report runs all the time beside the reads of authorization, on a table
//! with a row for each user in each group. So it walks along
//! `idx_user_group_memberships_user` from its place and stops after a few users.

use std::sync::Arc;

use async_trait::async_trait;
use sea_orm::sea_query::{Expr, ExprTrait, Query, SimpleExpr};
use sea_orm::{Condition, EntityTrait, FromQueryResult, Order, QuerySelect};
use toolkit_db::secure::{DbConn, SecureEntityExt};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::AmDbProvider;
use super::helpers::map_scope_err;
use crate::domain::error::DomainError;
use crate::domain::user_group::orphans::{LinkedUser, LinkedUserRepo};
use crate::infra::storage::entity::pending_user_deprovisions as deletions;
use crate::infra::storage::entity::user_group_memberships::{Column, Entity};

/// `SeaORM` repository adapter for [`LinkedUserRepo`].
pub struct LinkedUserRepoImpl {
    db: Arc<AmDbProvider>,
}

impl LinkedUserRepoImpl {
    #[must_use]
    pub fn new(db: Arc<AmDbProvider>) -> Self {
        Self { db }
    }
}

#[async_trait]
impl LinkedUserRepo for LinkedUserRepoImpl {
    async fn linked_users(
        &self,
        after: LinkedUser,
        limit: u64,
    ) -> Result<Vec<LinkedUser>, DomainError> {
        // As one value, so that both databases find the place in the index.
        let user = || Expr::tuple([Column::UserId, Column::TenantId].map(Expr::col));
        let last = || Expr::tuple([after.user_id, after.tenant_id].map(Expr::value));
        let conn = self.db.conn()?;
        let mut users = read(&conn, user().gt(last()), limit).await?;
        let left = limit.saturating_sub(users.len() as u64);
        if left > 0 {
            users.extend(read(&conn, user().lte(last()), left).await?);
        }
        Ok(users)
    }
}

#[derive(FromQueryResult)]
struct Row {
    tenant_id: Uuid,
    user_id: Uuid,
}

/// The first users in this part of the index.
async fn read(
    conn: &DbConn<'_>,
    part: SimpleExpr,
    limit: u64,
) -> Result<Vec<LinkedUser>, DomainError> {
    let users = Entity::find()
        .secure()
        .scope_with(&AccessScope::allow_all())
        .filter(Condition::all().add(part).add(deletion_recorded().not()))
        .order_by(Column::UserId, Order::Asc)
        .order_by(Column::TenantId, Order::Asc)
        .limit(limit)
        .project_all(conn, |links| {
            links
                .select_only()
                .column(Column::UserId)
                .column(Column::TenantId)
                .distinct()
                .into_model::<Row>()
        })
        .await
        .map_err(map_scope_err)?;
    let users = users
        .into_iter()
        .map(|Row { tenant_id, user_id }| LinkedUser { tenant_id, user_id });
    Ok(users.collect())
}

/// Whether there is a deletion of the user of this link, in any phase.
fn deletion_recorded() -> SimpleExpr {
    let same = |deletion, link| Expr::col((deletions::Entity, deletion)).equals((Entity, link));
    let deletion = Query::select()
        .column(deletions::Column::UserId)
        .from(deletions::Entity)
        .and_where(same(deletions::Column::TenantId, Column::TenantId))
        .and_where(same(deletions::Column::UserId, Column::UserId))
        .to_owned();
    Expr::exists(deletion)
}
