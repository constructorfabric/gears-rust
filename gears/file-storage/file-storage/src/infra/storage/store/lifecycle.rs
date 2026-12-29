//! Lifecycle / cleanup / sweep queries and idempotency-key lookup.
//!
//! Reclamation of superseded (non-current) versions is not implemented: it needs a
//! versioning-policy field that `RetentionRuleBody` does not have.

use time::OffsetDateTime;
use toolkit_security::AccessScope;
use uuid::Uuid;

use file_storage_sdk::{File, FileVersion};

use crate::domain::blob_cleanup::BlobCleanupTask;
use crate::domain::error::DomainError;
use crate::domain::idempotency::IdempotencyRecord;
use crate::domain::multipart::MultipartUploadSession;
use crate::domain::policy::StoredRetentionRule;
use crate::infra::storage::repo::AuditRow;
use crate::infra::storage::store::Store;

impl Store {
    /// Fetch an idempotency record if it exists and has not expired.
    pub async fn get_idempotency_key(
        &self,
        tenant_id: Uuid,
        owner_kind: &str,
        owner_id: Uuid,
        key: &str,
        now: OffsetDateTime,
    ) -> Result<Option<IdempotencyRecord>, DomainError> {
        let conn = self.db.conn().map_err(DomainError::from)?;
        self.repos
            .idempotency_keys
            .get(&conn, tenant_id, owner_kind, owner_id, key, now)
            .await
    }

    /// List audit rows for a file, ordered by occurrence time (tests only).
    pub async fn list_audit(&self, file_id: Uuid) -> Result<Vec<AuditRow>, DomainError> {
        let conn = self.db.conn().map_err(DomainError::from)?;
        self.repos.audit.list_for_file(&conn, file_id).await
    }

    /// List `pending` versions older than `older_than`, excluding versions backing a
    /// live `in_progress` session (see `VersionRepo::list_pending_older_than`).
    pub async fn list_abandoned_pending_versions(
        &self,
        older_than: OffsetDateTime,
        now: OffsetDateTime,
    ) -> Result<Vec<FileVersion>, DomainError> {
        let conn = self.db.conn().map_err(DomainError::from)?;
        self.repos
            .versions
            .list_pending_older_than(&conn, &AccessScope::allow_all(), older_than, now)
            .await
    }

    /// List `in_progress` multipart sessions whose `expires_at` is before `now`.
    pub async fn list_expired_multipart_uploads(
        &self,
        now: OffsetDateTime,
    ) -> Result<Vec<MultipartUploadSession>, DomainError> {
        let conn = self.db.conn().map_err(DomainError::from)?;
        self.repos.multipart.list_expired(&conn, now).await
    }

    /// List files across all tenants for the sweep, keyset-paginated by `file_id`;
    /// the caller loops with `after` until it gets fewer than `limit`.
    pub async fn list_all_files_for_sweep(
        &self,
        after: Option<Uuid>,
        limit: u64,
    ) -> Result<Vec<File>, DomainError> {
        let conn = self.db.conn().map_err(DomainError::from)?;
        self.repos
            .files
            .list_all_for_sweep(&conn, &AccessScope::allow_all(), after, limit)
            .await
    }

    /// List retention rules for a file (`scope = 'file'`), across all tenants.
    pub async fn list_file_retention_rules(
        &self,
        file_id: Uuid,
    ) -> Result<Vec<StoredRetentionRule>, DomainError> {
        let conn = self.db.conn().map_err(DomainError::from)?;
        self.repos
            .retention_rules
            .list_by_file_scope(&conn, &AccessScope::allow_all(), file_id)
            .await
    }

    /// List all retention rules across all tenants and scopes.
    pub async fn list_all_retention_rules(&self) -> Result<Vec<StoredRetentionRule>, DomainError> {
        let conn = self.db.conn().map_err(DomainError::from)?;
        self.repos
            .retention_rules
            .list_all(&conn, &AccessScope::allow_all())
            .await
    }

    /// Up to `limit` blob cleanup tasks due at `now`, longest-due first.
    pub async fn list_due_blob_cleanup(
        &self,
        now: OffsetDateTime,
        limit: u64,
    ) -> Result<Vec<BlobCleanupTask>, DomainError> {
        let conn = self.db.conn().map_err(DomainError::from)?;
        self.repos.blob_cleanup.list_due(&conn, now, limit).await
    }

    /// Remove a finished blob cleanup task (a no-op when it is already gone).
    pub async fn complete_blob_cleanup(&self, task_id: Uuid) -> Result<(), DomainError> {
        let conn = self.db.conn().map_err(DomainError::from)?;
        self.repos.blob_cleanup.delete(&conn, task_id).await
    }

    /// Postpone a failed blob cleanup task until `next_attempt_at`.
    pub async fn defer_blob_cleanup(
        &self,
        task_id: Uuid,
        attempts: i32,
        next_attempt_at: OffsetDateTime,
    ) -> Result<(), DomainError> {
        let conn = self.db.conn().map_err(DomainError::from)?;
        self.repos
            .blob_cleanup
            .defer(&conn, task_id, attempts, next_attempt_at)
            .await
    }

    /// Bulk-delete `idempotency_keys` rows expired at or before `now`; returns the count.
    pub async fn delete_expired_idempotency_keys(
        &self,
        now: OffsetDateTime,
    ) -> Result<u64, DomainError> {
        let conn = self.db.conn().map_err(DomainError::from)?;
        self.repos.idempotency_keys.delete_expired(&conn, now).await
    }
}
