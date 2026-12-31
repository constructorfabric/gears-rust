//! Repository for the `files` table (logical file identity + content pointer).

use sea_orm::ExprTrait;
use sea_orm::sea_query::{Expr, LockType};
use sea_orm::{ColumnTrait, Condition, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set};
use time::OffsetDateTime;
use toolkit_db::secure::{
    DBRunner, SecureDeleteExt, SecureEntityExt, SecureUpdateExt, secure_insert,
};
use toolkit_security::AccessScope;
use uuid::Uuid;

use file_storage_sdk::{File, NewFile, OwnerFilter};

use crate::domain::error::DomainError;
use crate::infra::storage::entity::file::{ActiveModel, Column, Entity};

/// Repository over the `files` table.
#[derive(Clone, Default)]
pub struct FileRepo;

impl FileRepo {
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    /// Build the insert directly from the request. Only the ORM row owns the strings.
    pub(crate) async fn create_new<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        new: &NewFile,
        file_id: Uuid,
        tenant_id: Uuid,
        now: OffsetDateTime,
    ) -> Result<(), DomainError> {
        let row = ActiveModel {
            file_id: Set(file_id),
            tenant_id: Set(tenant_id),
            owner_kind: Set(new.owner_kind.as_str().to_owned()),
            owner_id: Set(new.owner_id),
            name: Set(new.name.clone()),
            gts_file_type: Set(new.gts_file_type.clone()),
            content_id: Set(None),
            meta_version: Set(0),
            created_at: Set(now),
            last_modified_at: Set(now),
        };
        secure_insert::<Entity>(row, scope, conn).await?;
        Ok(())
    }

    /// Insert a brand-new file row (no content bound yet).
    pub async fn create<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file: &File,
    ) -> Result<(), DomainError> {
        let am = ActiveModel {
            file_id: Set(file.file_id),
            tenant_id: Set(file.tenant_id),
            owner_kind: Set(file.owner_kind.as_str().to_owned()),
            owner_id: Set(file.owner_id),
            name: Set(file.name.clone()),
            gts_file_type: Set(file.gts_file_type.clone()),
            content_id: Set(file.content_id),
            meta_version: Set(file.meta_version),
            created_at: Set(file.created_at),
            last_modified_at: Set(file.last_modified_at),
        };
        secure_insert::<Entity>(am, scope, conn)
            .await
            .map_err(DomainError::from)?;
        Ok(())
    }

    /// Fetch a file by id, tenant-scoped.
    pub async fn get<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
    ) -> Result<Option<File>, DomainError> {
        let found = Entity::find()
            .filter(Column::FileId.eq(file_id))
            .secure()
            .scope_with(scope)
            .one(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(found.map(Into::into))
    }

    /// Fetch a file by id and lock its row until the transaction ends (`SELECT ... FOR UPDATE`).
    ///
    /// Call it before reading the file's versions: inserting a version takes `FOR KEY SHARE` on
    /// this row, so a concurrent insert either committed before the lock was granted (and is
    /// visible to the following read) or waits and then fails its foreign key once the file is
    /// deleted. `SQLite` renders no row lock; its single writer serializes the transactions.
    pub async fn lock_for_update<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
    ) -> Result<Option<File>, DomainError> {
        let found = Entity::find()
            .filter(Column::FileId.eq(file_id))
            .lock(LockType::Update)
            .secure()
            .scope_with(scope)
            .one(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(found.map(Into::into))
    }

    /// List files for a mandatory owner filter, newest first, keyset-paginated in either
    /// direction.
    ///
    /// Ordered `(created_at, file_id)` descending: `created_at` alone is not unique, so
    /// `file_id` (the primary key) is the tie-breaker that makes page boundaries deterministic.
    ///
    /// `after`, when `Some`, restricts the result to rows strictly past that position (`None`
    /// starts from the newest row). `Seek::direction` picks the predicate and query order:
    /// - `Forward`: `(created_at, file_id) < after`, canonical order, rows returned as-is.
    /// - `Backward`: mirrored predicate and ascending order, so `LIMIT` keeps the rows closest
    ///   to the cursor; `domain::pagination::finish_page` reverses them back.
    ///
    /// Callers fetch `limit + 1` rows to detect a further page; this method runs whatever
    /// `limit` it gets.
    pub(crate) async fn list_page<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        owner: OwnerFilter,
        limit: u64,
        after: Option<crate::domain::pagination::Seek>,
    ) -> Result<Vec<File>, DomainError> {
        use crate::domain::pagination::Direction;

        let mut filter = Condition::all()
            .add(Column::OwnerKind.eq(owner.owner_kind.as_str()))
            .add(Column::OwnerId.eq(owner.owner_id));
        let direction = after.map_or(Direction::Forward, |s| s.direction);
        if let Some(seek) = after {
            let pred = match direction {
                Direction::Forward => super::tuple_lt(
                    (Entity, Column::CreatedAt),
                    (Entity, Column::FileId),
                    seek.created_at,
                    seek.id,
                ),
                Direction::Backward => super::tuple_gt(
                    (Entity, Column::CreatedAt),
                    (Entity, Column::FileId),
                    seek.created_at,
                    seek.id,
                ),
            };
            filter = filter.add(pred);
        }
        let mut query = Entity::find().filter(filter);
        query = match direction {
            Direction::Forward => query
                .order_by_desc(Column::CreatedAt)
                .order_by_desc(Column::FileId),
            Direction::Backward => query
                .order_by_asc(Column::CreatedAt)
                .order_by_asc(Column::FileId),
        };
        let rows = query
            .limit(limit)
            .secure()
            .scope_with(scope)
            .all(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// Compare-and-swap of the content pointer: sets `content_id` only if it equals
    /// `expected` (NULL for the first bind). Returns `false` on an `If-Match` conflict.
    pub async fn bind_content_cas<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
        expected: Option<Uuid>,
        new_content: Uuid,
        now: OffsetDateTime,
    ) -> Result<bool, DomainError> {
        let mut predicate = Condition::all().add(Column::FileId.eq(file_id));
        predicate = match expected {
            Some(v) => predicate.add(Column::ContentId.eq(v)),
            None => predicate.add(Column::ContentId.is_null()),
        };

        let res = Entity::update_many()
            .col_expr(Column::ContentId, Expr::value(new_content))
            .col_expr(Column::LastModifiedAt, Expr::value(now))
            .filter(predicate)
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(res.rows_affected > 0)
    }

    /// Bump `meta_version` and `last_modified_at`, optionally guarded by an
    /// `If-Match-Metadata` check on the current `meta_version`; `false` if it failed.
    pub async fn touch_meta<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
        expected_meta_version: Option<i64>,
        now: OffsetDateTime,
    ) -> Result<bool, DomainError> {
        let mut predicate = Condition::all().add(Column::FileId.eq(file_id));
        if let Some(mv) = expected_meta_version {
            predicate = predicate.add(Column::MetaVersion.eq(mv));
        }

        let res = Entity::update_many()
            .col_expr(Column::MetaVersion, Expr::col(Column::MetaVersion).add(1))
            .col_expr(Column::LastModifiedAt, Expr::value(now))
            .filter(predicate)
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(res.rows_affected > 0)
    }

    /// Delete a file (FK cascade removes its versions and custom metadata).
    /// Returns `true` if a row was removed.
    pub async fn delete<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
    ) -> Result<bool, DomainError> {
        let res = Entity::delete_many()
            .filter(Column::FileId.eq(file_id))
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(res.rows_affected > 0)
    }

    /// List files across all tenants for the sweep, keyset-paginated by `file_id`:
    /// up to `limit` files strictly after `after`. Keyset (not offset) paging so
    /// deleting files mid-sweep does not shift the window and skip rows.
    pub async fn list_all_for_sweep<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        after: Option<Uuid>,
        limit: u64,
    ) -> Result<Vec<File>, DomainError> {
        let mut query = Entity::find();
        if let Some(after_id) = after {
            query = query.filter(Column::FileId.gt(after_id));
        }
        let rows = query
            .order_by_asc(Column::FileId)
            .limit(limit)
            .secure()
            .scope_with(scope)
            .all(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// Update `owner_kind`/`owner_id` and bump `last_modified_at`; `true` if a row matched.
    pub async fn update_owner<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
        new_owner_kind: &str,
        new_owner_id: Uuid,
        now: OffsetDateTime,
    ) -> Result<bool, DomainError> {
        let res = Entity::update_many()
            .col_expr(Column::OwnerKind, Expr::value(new_owner_kind.to_owned()))
            .col_expr(Column::OwnerId, Expr::value(new_owner_id))
            .col_expr(Column::LastModifiedAt, Expr::value(now))
            .filter(Column::FileId.eq(file_id))
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(res.rows_affected > 0)
    }
}
