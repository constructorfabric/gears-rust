//! Repository for the `blob_cleanup_queue` table.

use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder, QuerySelect, Set};
use time::OffsetDateTime;
use toolkit_db::secure::{
    DBRunner, SecureDeleteExt, SecureEntityExt, SecureUpdateExt, secure_insert_many,
};
use toolkit_security::AccessScope;
use uuid::Uuid;

use crate::domain::blob_cleanup::BlobCleanupTask;
use crate::domain::error::DomainError;
use crate::infra::storage::entity::blob_cleanup_queue::{ActiveModel, Column, Entity, Model};

/// Repository over the `blob_cleanup_queue` table.
#[derive(Clone, Default)]
pub struct BlobCleanupRepo;

impl BlobCleanupRepo {
    #[must_use]
    pub fn new() -> Self {
        Self
    }

    /// Record tasks, due at once; `conn` MUST be the transaction that deletes the version rows.
    pub async fn enqueue<C: DBRunner>(
        &self,
        conn: &C,
        tasks: &[BlobCleanupTask],
        now: OffsetDateTime,
    ) -> Result<(), DomainError> {
        let rows = tasks
            .iter()
            .map(|task| ActiveModel {
                task_id: Set(task.task_id),
                file_id: Set(task.file_id),
                version_id: Set(task.version_id),
                backend_id: Set(task.backend_id.clone()),
                backend_path: Set(task.backend_path.clone()),
                attempts: Set(task.attempts),
                next_attempt_at: Set(now),
                created_at: Set(now),
            })
            .collect();
        secure_insert_many::<Entity>(rows, &AccessScope::allow_all(), conn)
            .await
            .map_err(DomainError::from)
    }

    /// Up to `limit` tasks due at `now`, longest-due first.
    pub async fn list_due<C: DBRunner>(
        &self,
        conn: &C,
        now: OffsetDateTime,
        limit: u64,
    ) -> Result<Vec<BlobCleanupTask>, DomainError> {
        let rows = Entity::find()
            .filter(Column::NextAttemptAt.lte(now))
            .order_by_asc(Column::NextAttemptAt)
            .order_by_asc(Column::TaskId)
            .limit(limit)
            .secure()
            .scope_with(&AccessScope::allow_all())
            .all(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(rows.into_iter().map(into_task).collect())
    }

    /// Remove a finished task; a no-op when another attempt already did.
    pub async fn delete<C: DBRunner>(&self, conn: &C, task_id: Uuid) -> Result<(), DomainError> {
        Entity::delete_many()
            .filter(Column::TaskId.eq(task_id))
            .secure()
            .scope_with(&AccessScope::allow_all())
            .exec(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(())
    }

    /// Postpone a failed task until `next_attempt_at`; a no-op when it is already gone.
    pub async fn defer<C: DBRunner>(
        &self,
        conn: &C,
        task_id: Uuid,
        attempts: i32,
        next_attempt_at: OffsetDateTime,
    ) -> Result<(), DomainError> {
        Entity::update_many()
            .col_expr(Column::Attempts, Expr::value(attempts))
            .col_expr(Column::NextAttemptAt, Expr::value(next_attempt_at))
            .filter(Column::TaskId.eq(task_id))
            .secure()
            .scope_with(&AccessScope::allow_all())
            .exec(conn)
            .await
            .map_err(DomainError::from)?;
        Ok(())
    }
}

fn into_task(row: Model) -> BlobCleanupTask {
    BlobCleanupTask {
        task_id: row.task_id,
        file_id: row.file_id,
        version_id: row.version_id,
        backend_id: row.backend_id,
        backend_path: row.backend_path,
        attempts: row.attempts,
    }
}
