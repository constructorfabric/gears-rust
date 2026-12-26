//! `SeaORM` adapter for [`MembershipReadRepo`].
//!
//! Authorization waits for these reads on every request that it decides, so
//! each one is a single statement and reads only what the answer needs.
//!
//! No caller stands behind them, and so no scope of a caller limits them. The
//! tenant is part of the question.

use std::sync::Arc;

use async_trait::async_trait;
use sea_orm::sea_query::{Expr, Query};
use sea_orm::{
    ColumnTrait, Condition, DbErr, EntityTrait, FromQueryResult, Order, QuerySelect, RuntimeErr,
    SqlxError,
};
use toolkit_db::secure::{ScopeError, SecureEntityExt};
use toolkit_security::AccessScope;
use uuid::Uuid;

use super::AmDbProvider;
use super::helpers::map_scope_err;
use super::user_group::{decode_state, group_key};
use super::user_group_grant_mode::decode_mode;
use crate::domain::error::DomainError;
use crate::domain::user_group::grants::StoredGrantMode;
use crate::domain::user_group::model::UserGroupState;
use crate::domain::user_group::reader::MembershipReadRepo;
use crate::infra::storage::entity::{user_group_grant_mode, user_group_memberships, user_groups};

/// `SeaORM` repository adapter for [`MembershipReadRepo`].
pub struct MembershipReadRepoImpl {
    db: Arc<AmDbProvider>,
}

impl MembershipReadRepoImpl {
    #[must_use]
    pub fn new(db: Arc<AmDbProvider>) -> Self {
        Self { db }
    }
}

#[derive(FromQueryResult)]
struct LinkedGroup {
    group_id: Uuid,
}

#[derive(FromQueryResult)]
struct Principal {
    mode: i16,
    state: Option<i16>,
}

/// A statement without an answer is an outage for authorization: a later one can
/// succeed. The driver reports a value that cannot be decoded in the same way,
/// and that one stays an internal error, because it is there again next time.
fn map_read_err(err: ScopeError) -> DomainError {
    map_scope_err(match err {
        ScopeError::Db(DbErr::Query(err) | DbErr::Exec(err)) if !is_decoding(&err) => {
            ScopeError::Db(DbErr::Conn(err))
        }
        other => other,
    })
}

fn is_decoding(err: &RuntimeErr) -> bool {
    use SqlxError::{ColumnDecode, Decode};
    matches!(err, RuntimeErr::SqlxError(err) if matches!(**err, Decode(_) | ColumnDecode { .. }))
}

#[async_trait]
impl MembershipReadRepo for MembershipReadRepoImpl {
    async fn group_ids(
        &self,
        tenant_id: Uuid,
        user_id: Uuid,
        limit: u64,
    ) -> Result<Vec<Uuid>, DomainError> {
        let conn = self.db.conn()?;
        // Everything is in `idx_user_group_memberships_user`, in this order.
        let links = user_group_memberships::Entity::find()
            .secure()
            .scope_with(&AccessScope::for_tenant(tenant_id))
            .filter(Condition::all().add(user_group_memberships::Column::UserId.eq(user_id)))
            .order_by(user_group_memberships::Column::GroupId, Order::Asc)
            .limit(limit)
            .project_all(&conn, |links| {
                links
                    .select_only()
                    .column(user_group_memberships::Column::GroupId)
                    .into_model::<LinkedGroup>()
            })
            .await
            .map_err(map_read_err)?;
        Ok(links.into_iter().map(|link| link.group_id).collect())
    }

    async fn principal(
        &self,
        tenant_id: Uuid,
        group_id: Uuid,
    ) -> Result<(Option<StoredGrantMode>, Option<UserGroupState>), DomainError> {
        let conn = self.db.conn()?;
        let state = Query::select()
            .column(user_groups::Column::State)
            .from(user_groups::Entity)
            .cond_where(group_key(tenant_id, group_id))
            .to_owned();
        let rows = user_group_grant_mode::Entity::find()
            .secure()
            .scope_with(&AccessScope::allow_all())
            .project_all(&conn, |modes| {
                modes
                    .select_only()
                    .column(user_group_grant_mode::Column::Mode)
                    .column_as(Expr::SubQuery(None, Box::new(state.into())), "state")
                    .into_model::<Principal>()
            })
            .await
            .map_err(map_read_err)?;
        let Some(found) = rows.first() else {
            return Ok((None, None));
        };
        let state = found.state.map(decode_state).transpose()?;
        Ok((Some(decode_mode(found.mode)?), state))
    }
}
