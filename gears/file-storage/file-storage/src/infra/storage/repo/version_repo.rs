//! Repository for the `file_versions` table (immutable content versions).

use sea_orm::sea_query::{Expr, LockType, Query};
use sea_orm::{ColumnTrait, Condition, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set};
use time::OffsetDateTime;
use toolkit_db::secure::{
    DBRunner, SecureDeleteExt, SecureEntityExt, SecureUpdateExt, max_bind_params_for, secure_insert,
};
use toolkit_security::AccessScope;
use uuid::Uuid;

use file_storage_sdk::{FileVersion, VersionStatus};

use crate::domain::error::DomainError;
use crate::infra::storage::entity::file_version::{ActiveModel, Column, Entity};
use crate::infra::storage::entity::multipart_upload::{
    Column as MultipartUploadColumn, Entity as MultipartUploadEntity,
};
use crate::infra::storage::entity::version_hash_manifest::{
    ActiveModel as ManifestActiveModel, Column as ManifestColumn, Entity as ManifestEntity,
};

/// Repository over the `file_versions` table.
#[derive(Clone, Default)]
pub struct VersionRepo;

impl VersionRepo {
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    /// Pre-register a version row (typically `status = pending`).
    pub async fn insert<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        v: &FileVersion,
    ) -> Result<(), DomainError> {
        let am = ActiveModel {
            file_id: Set(v.file_id),
            version_id: Set(v.version_id),
            mime_type: Set(v.mime_type.clone()),
            size: Set(v.size),
            hash_algorithm: Set(v.hash_algorithm.clone()),
            hash_value: Set(v.hash_value.clone()),
            hash_mode: Set(v.hash_mode.clone()),
            part_count: Set(v.part_count),
            status: Set(v.status.as_str().to_owned()),
            is_current: Set(v.is_current),
            backend_id: Set(v.backend_id.clone()),
            backend_path: Set(v.backend_path.clone()),
            created_at: Set(v.created_at),
            bound_on_finalize: Set(v.bound_on_finalize),
        };
        secure_insert::<Entity>(am, scope, conn)
            .await
            .map_err(DomainError::from)?;
        Ok(())
    }

    /// Fetch a single version by `(file_id, version_id)` with a direct predicate.
    pub async fn get<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
        version_id: Uuid,
    ) -> Result<Option<FileVersion>, DomainError> {
        let found = Entity::find()
            .filter(
                Condition::all()
                    .add(Column::FileId.eq(file_id))
                    .add(Column::VersionId.eq(version_id)),
            )
            .secure()
            .scope_with(scope)
            .one(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(found.map(Into::into))
    }

    /// Fetch a version and lock its row until the transaction ends, so a concurrent backend
    /// migration cannot move the blob between this read and the delete.
    pub async fn lock_for_update<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
        version_id: Uuid,
    ) -> Result<Option<FileVersion>, DomainError> {
        let found = Entity::find()
            .filter(
                Condition::all()
                    .add(Column::FileId.eq(file_id))
                    .add(Column::VersionId.eq(version_id)),
            )
            .lock(LockType::Update)
            .secure()
            .scope_with(scope)
            .one(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(found.map(Into::into))
    }

    /// Fetch and lock every version of a file (see [`Self::lock_for_update`]). Lock the `files`
    /// row first, so that no version is added meanwhile.
    pub async fn lock_all_for_update<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
    ) -> Result<Vec<FileVersion>, DomainError> {
        let rows = Entity::find()
            .filter(Column::FileId.eq(file_id))
            .order_by_asc(Column::VersionId)
            .lock(LockType::Update)
            .secure()
            .scope_with(scope)
            .all(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// List a page of a file's versions, newest first, offset-paginated.
    ///
    /// Ordered `(created_at, version_id)` descending; `version_id` is the tie-breaker for equal
    /// `created_at`. The REST listing uses `list_by_file_page`.
    pub async fn list_by_file<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<FileVersion>, DomainError> {
        let rows = Entity::find()
            .filter(Column::FileId.eq(file_id))
            .order_by_desc(Column::CreatedAt)
            .order_by_desc(Column::VersionId)
            .limit(limit)
            .offset(offset)
            .secure()
            .scope_with(scope)
            .all(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// List a page of a file's versions, newest first, keyset-paginated in either direction
    /// (backs `GET /files/{id}/versions`). Same canonical order as `list_by_file`; see
    /// `FileRepo::list_page` for the forward/backward predicates, mirrored on `version_id`.
    /// Callers fetch `limit + 1` rows to detect a further page.
    pub(crate) async fn list_by_file_page<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
        limit: u64,
        after: Option<crate::domain::pagination::Seek>,
    ) -> Result<Vec<FileVersion>, DomainError> {
        use crate::domain::pagination::Direction;

        let mut filter = Condition::all().add(Column::FileId.eq(file_id));
        let direction = after.map_or(Direction::Forward, |s| s.direction);
        if let Some(seek) = after {
            let pred = match direction {
                Direction::Forward => super::tuple_lt(
                    (Entity, Column::CreatedAt),
                    (Entity, Column::VersionId),
                    seek.created_at,
                    seek.id,
                ),
                Direction::Backward => super::tuple_gt(
                    (Entity, Column::CreatedAt),
                    (Entity, Column::VersionId),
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
                .order_by_desc(Column::VersionId),
            Direction::Backward => query
                .order_by_asc(Column::CreatedAt)
                .order_by_asc(Column::VersionId),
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

    /// Mark a version `available` (after its bytes are durably written).
    pub async fn mark_available<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
        version_id: Uuid,
    ) -> Result<(), DomainError> {
        Entity::update_many()
            .col_expr(
                Column::Status,
                Expr::value(file_storage_sdk::VersionStatus::Available.as_str()),
            )
            .filter(
                Condition::all()
                    .add(Column::FileId.eq(file_id))
                    .add(Column::VersionId.eq(version_id))
                    .add(Column::Status.eq(VersionStatus::Pending.as_str())),
            )
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(())
    }

    /// Record the content's size and hash and mark a `pending` version `available`.
    ///
    /// `hash_mode`/`part_count` are set here, not at insert time, since a pending row
    /// is created before it is known whether the upload is single-part or multipart.
    #[allow(clippy::too_many_arguments)]
    pub async fn finalize<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
        version_id: Uuid,
        size: i64,
        hash_value: Vec<u8>,
        hash_mode: &str,
        part_count: Option<i32>,
        mime_type: Option<String>,
    ) -> Result<bool, DomainError> {
        let mut update = Entity::update_many()
            .col_expr(Column::Size, Expr::value(size))
            .col_expr(Column::HashValue, Expr::value(hash_value))
            .col_expr(Column::HashMode, Expr::value(hash_mode))
            .col_expr(Column::PartCount, Expr::value(part_count))
            .col_expr(
                Column::Status,
                Expr::value(file_storage_sdk::VersionStatus::Available.as_str()),
            );
        // `mime_type` is rewritten only when given (single-part finalize); multipart
        // complete passes `None` and keeps the declared type.
        if let Some(mime_type) = mime_type {
            update = update.col_expr(Column::MimeType, Expr::value(mime_type));
        }
        let res = update
            .filter(
                Condition::all()
                    .add(Column::FileId.eq(file_id))
                    .add(Column::VersionId.eq(version_id))
                    .add(Column::Status.eq(VersionStatus::Pending.as_str())),
            )
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(res.rows_affected == 1)
    }

    /// Insert the `version_hash_manifest` row for a `multipart-composite-sha256`
    /// version; call in the same transaction as `finalize`.
    pub async fn insert_manifest<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        version_id: Uuid,
        manifest: &str,
        now: OffsetDateTime,
    ) -> Result<(), DomainError> {
        let am = ManifestActiveModel {
            version_id: Set(version_id),
            manifest: Set(manifest.to_owned()),
            created_at: Set(now),
        };
        secure_insert::<ManifestEntity>(am, scope, conn)
            .await
            .map_err(DomainError::from)?;
        Ok(())
    }

    /// Fetch the manifest text of a version, if any (`multipart-composite-sha256` only).
    pub async fn get_manifest<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        version_id: Uuid,
    ) -> Result<Option<String>, DomainError> {
        let found = ManifestEntity::find()
            .filter(ManifestColumn::VersionId.eq(version_id))
            .secure()
            .scope_with(scope)
            .one(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(found.map(|m| m.manifest))
    }

    /// Batched [`Self::get_manifest`] keyed by `version_id`; versions without a manifest are absent.
    ///
    /// `version_ids` is chunked to [`max_bind_params_for`] minus
    /// [`Self::GET_MANIFESTS_RESERVED_PARAMS`] so a large page cannot exceed the bind-parameter limit.
    const GET_MANIFESTS_RESERVED_PARAMS: usize = 16;

    pub async fn get_manifests<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        version_ids: &[Uuid],
    ) -> Result<std::collections::HashMap<Uuid, String>, DomainError> {
        if version_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let chunk_size = max_bind_params_for(conn)
            .saturating_sub(Self::GET_MANIFESTS_RESERVED_PARAMS)
            .max(1);
        let mut manifests = std::collections::HashMap::new();
        for chunk in version_ids.chunks(chunk_size) {
            let rows = ManifestEntity::find()
                .filter(ManifestColumn::VersionId.is_in(chunk.iter().copied()))
                .secure()
                .scope_with(scope)
                .all(conn)
                .await
                .map_err(DomainError::from)?;
            manifests.extend(rows.into_iter().map(|m| (m.version_id, m.manifest)));
        }
        Ok(manifests)
    }

    /// Clear `is_current` on all versions of a file (before promoting a new current one).
    ///
    /// Returns the rows cleared; `0` is expected for a brand-new file, unlike [`Self::set_current`].
    pub async fn clear_current<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
    ) -> Result<u64, DomainError> {
        let res = Entity::update_many()
            .col_expr(Column::IsCurrent, Expr::value(false))
            .filter(
                Condition::all()
                    .add(Column::FileId.eq(file_id))
                    .add(Column::IsCurrent.eq(true)),
            )
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(res.rows_affected)
    }

    /// Promote one version to `is_current = true`; returns the rows updated (0 or 1).
    ///
    /// A concurrent `delete_version` can remove the version after the bind CAS; callers MUST treat
    /// `0` as a fatal conflict and abort, or `files.content_id` would dangle.
    pub async fn set_current<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
        version_id: Uuid,
    ) -> Result<u64, DomainError> {
        let res = Entity::update_many()
            .col_expr(Column::IsCurrent, Expr::value(true))
            .filter(
                Condition::all()
                    .add(Column::FileId.eq(file_id))
                    .add(Column::VersionId.eq(version_id)),
            )
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(res.rows_affected)
    }

    /// Make `version_id` the file's only current version after its bind CAS won.
    ///
    /// # Errors
    /// `DomainError::Conflict` if the version vanished (`set_current` updated 0 rows), so the
    /// caller's transaction aborts instead of leaving `files.content_id` dangling.
    pub async fn promote_current<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
        version_id: Uuid,
    ) -> Result<(), DomainError> {
        self.clear_current(conn, scope, file_id).await?;
        if self.set_current(conn, scope, file_id, version_id).await? == 0 {
            return Err(DomainError::conflict(
                "target version no longer exists -- it was deleted concurrently",
            ));
        }
        Ok(())
    }

    /// Record that a version won its finalize-time bind CAS (same transaction), so a retried
    /// finalize replays it instead of re-reading `files.content_id`. Returns the rows updated.
    pub async fn mark_bound_on_finalize<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
        version_id: Uuid,
    ) -> Result<u64, DomainError> {
        let res = Entity::update_many()
            .col_expr(Column::BoundOnFinalize, Expr::value(true))
            .filter(
                Condition::all()
                    .add(Column::FileId.eq(file_id))
                    .add(Column::VersionId.eq(version_id)),
            )
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(res.rows_affected)
    }

    /// Delete a single version; returns the number of rows removed (0 or 1).
    ///
    /// Guarded with `is_current = false` in the same statement, so a concurrent `bind`
    /// that promoted this version cannot be raced into deleting the current content.
    pub async fn delete<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
        version_id: Uuid,
    ) -> Result<u64, DomainError> {
        let res = Entity::delete_many()
            .filter(
                Condition::all()
                    .add(Column::FileId.eq(file_id))
                    .add(Column::VersionId.eq(version_id))
                    .add(Column::IsCurrent.eq(false)),
            )
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(res.rows_affected)
    }

    /// List `pending` versions created before `older_than`, excluding versions backing an active
    /// multipart session (live `in_progress`, or any `completing`).
    ///
    /// A long multipart upload keeps its version `pending` for the whole session. An expired
    /// `in_progress` session is not excluded (the sweep aborts it first). `completing` is excluded
    /// unconditionally: a completer may be assembling; a stuck one is reaped by the expired-multipart CAS.
    pub async fn list_pending_older_than<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        older_than: OffsetDateTime,
        now: OffsetDateTime,
    ) -> Result<Vec<FileVersion>, DomainError> {
        let rows = Entity::find()
            .filter(
                Condition::all()
                    .add(Column::Status.eq(VersionStatus::Pending.as_str()))
                    .add(Column::CreatedAt.lt(older_than))
                    .add(
                        Column::VersionId.not_in_subquery(
                            Query::select()
                                .column(MultipartUploadColumn::VersionId)
                                .from(MultipartUploadEntity)
                                .cond_where(
                                    Condition::any()
                                        .add(
                                            Condition::all()
                                                .add(MultipartUploadColumn::State.eq("in_progress"))
                                                .add(MultipartUploadColumn::ExpiresAt.gt(now)),
                                        )
                                        .add(MultipartUploadColumn::State.eq("completing")),
                                )
                                .to_owned(),
                        ),
                    ),
            )
            .order_by_asc(Column::CreatedAt)
            .secure()
            .scope_with(scope)
            .all(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(rows.into_iter().map(Into::into).collect())
    }

    /// Update `backend_id`/`backend_path`, CAS-gated on the current values (backend
    /// migration). `false` means the version is gone or another migration moved it
    /// first; the caller must re-fetch to tell which.
    #[allow(clippy::too_many_arguments)]
    pub async fn rebind_backend<C: DBRunner>(
        &self,
        conn: &C,
        scope: &AccessScope,
        file_id: Uuid,
        version_id: Uuid,
        expected_backend_id: &str,
        expected_backend_path: &str,
        new_backend_id: &str,
        new_backend_path: &str,
    ) -> Result<bool, DomainError> {
        let res = Entity::update_many()
            .col_expr(Column::BackendId, Expr::value(new_backend_id))
            .col_expr(Column::BackendPath, Expr::value(new_backend_path))
            .filter(
                Condition::all()
                    .add(Column::FileId.eq(file_id))
                    .add(Column::VersionId.eq(version_id))
                    .add(Column::BackendId.eq(expected_backend_id))
                    .add(Column::BackendPath.eq(expected_backend_path)),
            )
            .secure()
            .scope_with(scope)
            .exec(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(res.rows_affected > 0)
    }
}
