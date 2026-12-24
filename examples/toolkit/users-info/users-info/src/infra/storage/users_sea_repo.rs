use async_trait::async_trait;

use crate::infra::storage::db::db_err;
use crate::infra::storage::entity::user::{ActiveModel as UserAM, Column, Entity as UserEntity};
use crate::infra::storage::odata_mapper::UserODataMapper;
use crate::{domain::error::DomainError, domain::repos::UsersRepository};
use sea_orm::ExprTrait;
use sea_orm::sea_query::Expr;
use sea_orm::{EntityTrait, QueryFilter, Set};
use toolkit_db::odata::{LimitCfg, paginate_odata};
use toolkit_db::secure::{
    DBRunner, DbTx, SecureDeleteExt, SecureEntityExt, secure_insert, secure_update_with_scope,
};
use toolkit_odata::{ODataQuery, Page, SortDir};
use toolkit_security::AccessScope;
use users_info_sdk::User;
use users_info_sdk::odata::UserFilterField;
use uuid::Uuid;

/// ORM-based implementation of the `UsersRepository` trait.
#[derive(Clone)]
pub struct OrmUsersRepository {
    limit_cfg: LimitCfg,
}

impl OrmUsersRepository {
    #[must_use]
    pub fn new(limit_cfg: LimitCfg) -> Self {
        Self { limit_cfg }
    }
}

#[async_trait]
impl UsersRepository for OrmUsersRepository {
    async fn get<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        id: Uuid,
    ) -> Result<Option<User>, DomainError> {
        let found = UserEntity::find()
            .filter(sea_orm::Condition::all().add(Expr::col(Column::Id).eq(id)))
            .secure()
            .scope_with(scope)
            .one(conn)
            .await?;
        Ok(found.map(Into::into))
    }

    async fn list_page<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        query: &ODataQuery,
    ) -> Result<Page<User>, DomainError> {
        let base_query = UserEntity::find().secure().scope_with(scope);

        let page = paginate_odata::<UserFilterField, UserODataMapper, _, _, _, _>(
            base_query,
            conn,
            query,
            ("id", SortDir::Desc),
            self.limit_cfg,
            Into::into,
        )
        .await
        .map_err(db_err)?;

        Ok(page)
    }

    async fn create<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        user: &User,
    ) -> Result<(), DomainError> {
        let m = UserAM {
            id: Set(user.id),
            tenant_id: Set(user.tenant_id),
            email: Set(user.email.clone()),
            display_name: Set(user.display_name.clone()),
            created_at: Set(user.created_at),
            updated_at: Set(user.updated_at),
        };

        let _ = secure_insert::<UserEntity>(m, scope, conn).await?;
        Ok(())
    }

    async fn update<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        user: User,
    ) -> Result<User, DomainError> {
        let m = UserAM {
            id: Set(user.id),
            tenant_id: Set(user.tenant_id),
            email: Set(user.email.clone()),
            display_name: Set(user.display_name.clone()),
            created_at: Set(user.created_at),
            updated_at: Set(user.updated_at),
        };

        let _ = secure_update_with_scope::<UserEntity>(m, scope, user.id, conn).await?;
        Ok(user)
    }

    async fn delete<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        id: Uuid,
    ) -> Result<bool, DomainError> {
        let result = UserEntity::delete_many()
            .filter(sea_orm::Condition::all().add(Expr::col(Column::Id).eq(id)))
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await?;

        Ok(result.rows_affected > 0)
    }

    async fn tenant_for_authorization<C: DBRunner>(
        &self,
        conn: &C,
        id: Uuid,
    ) -> Result<Option<Uuid>, DomainError> {
        // SAFETY(multi-tenant bypass): the PDP needs the owner to issue a scope.
        // Return only the tenant ID and re-read the user under that scope.
        let scope = AccessScope::allow_all();
        Ok(self.get(conn, &scope, id).await?.map(|user| user.tenant_id))
    }

    async fn id_in_use(&self, tx: &DbTx<'_>, id: Uuid) -> Result<bool, DomainError> {
        // SAFETY(multi-tenant bypass): IDs share a global primary key. Only
        // the conflict flag leaves the repository.
        let scope = AccessScope::allow_all();
        let count = UserEntity::find()
            .filter(Expr::col(Column::Id).eq(id))
            .secure()
            .scope_with(&scope)
            .count(tx)
            .await?;
        Ok(count > 0)
    }

    async fn email_in_use(&self, tx: &DbTx<'_>, email: &str) -> Result<bool, DomainError> {
        // SAFETY(multi-tenant bypass): the service rejects duplicate emails
        // across tenants. Only the conflict flag leaves the repository.
        let scope = AccessScope::allow_all();
        let count = UserEntity::find()
            .filter(Expr::col(Column::Email).eq(email))
            .secure()
            .scope_with(&scope)
            .count(tx)
            .await?;
        Ok(count > 0)
    }
}
