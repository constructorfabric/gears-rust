//! File-level queries and mutating operations on the `files` table.

use time::OffsetDateTime;
use toolkit_db::{TxConfig, secure::DBRunner};
use toolkit_security::AccessScope;
use uuid::Uuid;

use file_storage_sdk::{File, FileVersion, NewFile, OwnerFilter};

use crate::domain::audit::{AuditEntry, FileEvent};
use crate::domain::blob_cleanup::{
    BlobCleanupTask, DeleteFileGuard, DeleteFileOutcome, DeleteVersionOutcome, DeletedFile,
};
use crate::domain::error::DomainError;
use crate::infra::storage::repo::Repos;
use crate::infra::storage::store::{IdempotencyInsert, Store, pending_version};

impl Store {
    /// Fetch a file by `(scope, file_id)`. Returns `None` when absent.
    pub async fn get_file(
        &self,
        scope: &AccessScope,
        file_id: Uuid,
    ) -> Result<Option<File>, DomainError> {
        let conn = self.db.conn()?;
        self.repos.files.get(&conn, scope, file_id).await
    }

    /// Like `get_file` but errors with `FileNotFound` when absent.
    pub async fn require_file(
        &self,
        scope: &AccessScope,
        file_id: Uuid,
    ) -> Result<File, DomainError> {
        self.get_file(scope, file_id)
            .await?
            .ok_or_else(|| DomainError::file_not_found(file_id))
    }

    /// List files for an owner filter, newest-first, keyset-paginated in either direction.
    /// `limit` is the caller's already-clamped page size; `cursor` is validated
    /// against `files_binding`, so a cursor from a different owner pair is rejected with `400`.
    ///
    /// Fetches `limit + 1` rows to detect a further page (no `COUNT`); `finish_page` trims,
    /// restores canonical order and builds both cursors.
    pub async fn list_files(
        &self,
        scope: &AccessScope,
        owner: OwnerFilter,
        limit: u64,
        cursor: Option<toolkit_odata::CursorV1>,
    ) -> Result<toolkit_odata::Page<File>, DomainError> {
        use crate::domain::pagination;

        let binding = pagination::files_binding(&owner);
        let after = cursor
            .map(|cursor| pagination::seek(cursor, pagination::FILES_ID_FIELD, binding.as_deref()))
            .transpose()?;

        let conn = self.db.conn()?;
        let rows = self
            .repos
            .files
            .list_page(&conn, scope, owner, limit.saturating_add(1), after)
            .await?;

        Ok(pagination::finish_page(
            rows,
            limit,
            after,
            pagination::FILES_ID_FIELD,
            binding.as_deref(),
            |f| (f.created_at, f.file_id),
        )?)
    }

    /// Insert a file row, a pending version and initial custom metadata plus an audit
    /// row in ONE transaction, so a partial failure leaves no file without a version.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_file_with_pending_version(
        &self,
        new: &NewFile,
        file_id: Uuid,
        version_id: Uuid,
        tenant_id: Uuid,
        backend_id: &str,
        backend_path: &str,
        now: OffsetDateTime,
        audit: AuditEntry,
    ) -> Result<(), DomainError> {
        self.create_file_with_pending_version_and_event(
            new,
            file_id,
            version_id,
            tenant_id,
            backend_id,
            backend_path,
            now,
            audit,
            None,
            None,
        )
        .await
    }

    /// Delete a file with all its versions if `guard` holds, in one transaction with the blob
    /// cleanup tasks, the audit row and the event.
    ///
    /// The `files` row is locked first, so `guard` is checked against the state that is deleted
    /// and the returned versions are exactly the ones removed (see `FileRepo::lock_for_update`).
    /// `version_count` in the audit detail and event payload, and the event's owner, come from
    /// that state. When nothing is deleted, nothing is written.
    pub async fn delete_file_collecting_versions(
        &self,
        scope: &AccessScope,
        file_id: Uuid,
        guard: DeleteFileGuard,
        audit: AuditEntry,
        event: FileEvent,
    ) -> Result<DeleteFileOutcome, DomainError> {
        Box::pin(
            self.db
                .transaction(TxConfig::read_write().with_retry(), async |tx| {
                    let Some(file) = self.repos.files.lock_for_update(tx, scope, file_id).await?
                    else {
                        return Ok(DeleteFileOutcome::NotFound);
                    };
                    if let DeleteFileGuard::ContentIs(expected) = guard
                        && file.content_id != Some(expected)
                    {
                        return Ok(DeleteFileOutcome::ContentChanged);
                    }
                    let versions = self
                        .repos
                        .versions
                        .lock_all_for_update(tx, &AccessScope::allow_all(), file_id)
                        .await?;
                    delete_locked_file_in_tx(
                        &self.repos,
                        tx,
                        scope,
                        &file,
                        versions,
                        audit.clone(),
                        event.clone(),
                    )
                    .await
                    .map(DeleteFileOutcome::Deleted)
                }),
        )
        .await
    }

    /// Delete one version, or the whole file when it is the file's only version, in one
    /// transaction with the blob cleanup task(s) and the matching audit row (and event).
    ///
    /// The `files` row is locked before the versions are read, so a version that is being added
    /// concurrently is either seen here and survives, or its insert fails with the file gone.
    #[allow(clippy::too_many_arguments)]
    pub async fn delete_version_or_whole_file(
        &self,
        scope: &AccessScope,
        file_id: Uuid,
        version_id: Uuid,
        version_audit: AuditEntry,
        file_audit: AuditEntry,
        file_event: FileEvent,
    ) -> Result<DeleteVersionOutcome, DomainError> {
        Box::pin(
            self.db
                .transaction(TxConfig::read_write().with_retry(), async |tx| {
                    let all = AccessScope::allow_all();
                    let Some(file) = self.repos.files.lock_for_update(tx, scope, file_id).await?
                    else {
                        return Ok(DeleteVersionOutcome::FileNotFound);
                    };
                    let versions = self
                        .repos
                        .versions
                        .lock_all_for_update(tx, &all, file_id)
                        .await?;
                    let Some(version) = versions.iter().find(|v| v.version_id == version_id) else {
                        return Ok(DeleteVersionOutcome::VersionNotFound);
                    };
                    if versions.len() == 1 {
                        return delete_locked_file_in_tx(
                            &self.repos,
                            tx,
                            scope,
                            &file,
                            versions,
                            file_audit.clone(),
                            file_event.clone(),
                        )
                        .await
                        .map(DeleteVersionOutcome::FileDeleted);
                    }
                    if version.is_current || file.content_id == Some(version_id) {
                        return Ok(DeleteVersionOutcome::IsCurrent);
                    }
                    let rows_affected = self
                        .repos
                        .versions
                        .delete(tx, &all, file_id, version_id)
                        .await?;
                    if rows_affected == 0 {
                        return Err(DomainError::database(
                            "a locked version row was not deleted",
                        ));
                    }
                    let cleanup = BlobCleanupTask::for_version(version);
                    self.repos
                        .blob_cleanup
                        .enqueue(
                            tx,
                            std::slice::from_ref(&cleanup),
                            OffsetDateTime::now_utc(),
                        )
                        .await?;
                    self.repos.audit.insert(tx, &version_audit).await?;
                    Ok(DeleteVersionOutcome::VersionDeleted {
                        size: version.size,
                        cleanup,
                    })
                }),
        )
        .await
    }

    /// Delete the `files` row left by an abandoned pending-version orphan, re-checking
    /// **inside this transaction**, under the row lock, that it has no versions and a `NULL`
    /// `content_id`.
    ///
    /// Unlike `delete_file_collecting_versions`, a version inserted or bound after the caller's
    /// pre-check aborts the deletion, so there is never a blob to clean up.
    /// Returns `false` if the guard failed or the row was already gone.
    pub async fn delete_orphan_file_with_event(
        &self,
        file_id: Uuid,
        audit: AuditEntry,
        event: Option<FileEvent>,
    ) -> Result<bool, DomainError> {
        self.db
            .transaction(TxConfig::read_write().with_retry(), async |tx| {
                let scope = AccessScope::allow_all();
                // Re-check the orphan guard under the row lock, not on the caller's
                // earlier snapshot.
                let Some(file) = self
                    .repos
                    .files
                    .lock_for_update(tx, &scope, file_id)
                    .await?
                else {
                    return Ok(false);
                };
                if file.content_id.is_some() {
                    return Ok(false);
                }
                let remaining = self
                    .repos
                    .versions
                    .list_by_file(tx, &scope, file_id, 1, 0)
                    .await?;
                if !remaining.is_empty() {
                    return Ok(false);
                }
                let removed = self.repos.files.delete(tx, &scope, file_id).await?;
                if removed {
                    self.repos.audit.insert(tx, &audit).await?;
                    if let Some(ev) = &event {
                        self.repos.events_outbox.enqueue(tx, ev).await?;
                    }
                }
                Ok(removed)
            })
            .await
    }

    /// Create a file + pending version + initial metadata + optional event and
    /// idempotency record in one transaction.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_file_with_pending_version_and_event(
        &self,
        new: &NewFile,
        file_id: Uuid,
        version_id: Uuid,
        tenant_id: Uuid,
        backend_id: &str,
        backend_path: &str,
        now: OffsetDateTime,
        audit: AuditEntry,
        event: Option<FileEvent>,
        idempotency: Option<IdempotencyInsert>,
    ) -> Result<(), DomainError> {
        let pending = pending_version(
            file_id,
            version_id,
            &new.mime_type,
            backend_id,
            backend_path,
            now,
        );

        self.db
            .transaction(TxConfig::read_write().with_retry(), async |tx| {
                self.repos
                    .files
                    .create_new(tx, &AccessScope::allow_all(), new, file_id, tenant_id, now)
                    .await?;
                self.repos
                    .versions
                    .insert(tx, &AccessScope::allow_all(), &pending)
                    .await?;
                for entry in &new.custom_metadata {
                    self.repos
                        .metadata
                        .upsert(
                            tx,
                            &AccessScope::allow_all(),
                            file_id,
                            &entry.key,
                            &entry.value,
                            now,
                        )
                        .await?;
                }
                self.repos.audit.insert(tx, &audit).await?;
                if let Some(ev) = &event {
                    self.repos.events_outbox.enqueue(tx, ev).await?;
                }
                // Same transaction, so a committed create always has a replay record;
                // a live-key conflict (concurrent duplicate) rolls the creation back.
                if let Some(idem) = &idempotency {
                    self.repos
                        .idempotency_keys
                        .insert(tx, idem, file_id, now)
                        .await?;
                }
                Ok(())
            })
            .await
    }

    /// List file-event rows for a file ordered by occurrence time (tests only).
    pub async fn list_file_events(
        &self,
        file_id: Uuid,
    ) -> Result<Vec<crate::infra::storage::repo::FileEventRow>, DomainError> {
        let conn = self.db.conn()?;
        self.repos.events_outbox.list_for_file(&conn, file_id).await
    }
}

/// Tail of a whole-file delete: the cleanup tasks for `versions`, the `files` row (FK cascade
/// removes the rest), the audit row and the event. `file` and `versions` must be locked by `tx`.
async fn delete_locked_file_in_tx<C: DBRunner>(
    repos: &Repos,
    tx: &C,
    scope: &AccessScope,
    file: &File,
    versions: Vec<FileVersion>,
    mut audit: AuditEntry,
    mut event: FileEvent,
) -> Result<DeletedFile, DomainError> {
    let cleanup: Vec<BlobCleanupTask> = versions.iter().map(BlobCleanupTask::for_version).collect();
    repos
        .blob_cleanup
        .enqueue(tx, &cleanup, OffsetDateTime::now_utc())
        .await?;
    if !repos.files.delete(tx, scope, file.file_id).await? {
        return Err(DomainError::database("a locked file row was not deleted"));
    }

    set_version_count(&mut audit.detail, versions.len());
    set_version_count(&mut event.payload, versions.len());
    event.tenant_id = file.tenant_id;
    event.owner_id = file.owner_id;
    repos.audit.insert(tx, &audit).await?;
    repos.events_outbox.enqueue(tx, &event).await?;
    Ok(DeletedFile {
        tenant_id: file.tenant_id,
        owner_id: file.owner_id,
        versions,
        cleanup,
    })
}

/// Set `version_count` in a JSON object.
fn set_version_count(detail: &mut serde_json::Value, count: usize) {
    if let Some(object) = detail.as_object_mut() {
        object.insert("version_count".to_owned(), count.into());
    }
}
