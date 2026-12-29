//! Read-only queries and version-lifecycle operations (download URL, restore, delete).

use std::collections::HashMap;

use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use file_storage_sdk::{CustomMetadataEntry, File, FileVersion, OwnerFilter};

use crate::domain::audit::{AuditEntry, AuditOperation, FileEvent};
use crate::domain::authz::actions;
use crate::domain::blob_cleanup::{
    DeleteFileGuard, DeleteFileOutcome, DeleteVersionOutcome, DeletedFile,
};
use crate::domain::error::DomainError;
use crate::domain::etag;
use crate::domain::pagination::{self, Direction};
use crate::domain::service::{DownloadTicket, FileService};
use crate::infra::content::hash_mode::HashMode;
use crate::infra::external_clients::UsageDelta;

impl FileService {
    /// Get a file's metadata.
    pub async fn get_file(
        &self,
        ctx: &SecurityContext,
        file_id: Uuid,
    ) -> Result<File, DomainError> {
        let prefetch = Self::tenant_scope(ctx);
        let file = self.store.require_file(&prefetch, file_id).await?;
        let scope = self
            .authorizer
            .authorize(ctx, actions::READ, &file.gts_file_type, Some(file_id))
            .await?;
        self.store.require_file(&scope, file_id).await
    }

    /// Get a file plus its custom metadata.
    pub async fn get_file_with_metadata(
        &self,
        ctx: &SecurityContext,
        file_id: Uuid,
    ) -> Result<(File, Vec<CustomMetadataEntry>), DomainError> {
        let file = self.get_file(ctx, file_id).await?;
        let meta = self.store.list_metadata(file_id).await?;
        Ok((file, meta))
    }

    /// List files for a mandatory owner filter, cursor-paginated in either direction.
    pub async fn list_files(
        &self,
        ctx: &SecurityContext,
        owner: OwnerFilter,
        limit: Option<u64>,
        cursor: Option<toolkit_odata::CursorV1>,
    ) -> Result<toolkit_odata::Page<File>, DomainError> {
        // Nonempty PDP scopes currently enforce only the tenant pin.
        let scope = self
            .authorizer
            .authorize_allow_empty(ctx, actions::READ, "", None)
            .await?;
        // The READ check above is resource-less and `owner` comes from the request, so
        // listing another owner's files requires `ADMIN_POLICY` (else any tenant member
        // could enumerate a victim's files).
        if owner.owner_id != ctx.subject_id() {
            self.authorizer
                .authorize(ctx, actions::ADMIN_POLICY, "", None)
                .await?;
        }
        let limit = crate::domain::pagination::clamp_limit(
            limit,
            self.cfg.default_page_size,
            self.cfg.max_page_size,
        )?;
        // Never widen an empty scope to the caller's tenant.
        let list_scope = if scope.matches_nothing() {
            AccessScope::deny_all()
        } else {
            Self::tenant_scope(ctx)
        };
        self.store
            .list_files(&list_scope, owner, limit, cursor)
            .await
    }

    /// Fetch a single version (the data plane has no direct `Store` reference).
    pub(crate) async fn get_version(
        &self,
        file_id: uuid::Uuid,
        version_id: uuid::Uuid,
    ) -> Result<Option<file_storage_sdk::FileVersion>, crate::domain::error::DomainError> {
        self.store.get_version(file_id, version_id).await
    }

    /// `GET /files/{id}/download-url`: signed download URL for the current (or given) version.
    #[tracing::instrument(skip_all)]
    pub async fn download_url(
        &self,
        ctx: &SecurityContext,
        file_id: Uuid,
        version_id: Option<Uuid>,
    ) -> Result<DownloadTicket, DomainError> {
        let prefetch = Self::tenant_scope(ctx);
        let file = self.store.require_file(&prefetch, file_id).await?;
        let _scope = self
            .authorizer
            .authorize(ctx, actions::READ, &file.gts_file_type, Some(file_id))
            .await?;

        let target = match version_id {
            Some(v) => v,
            None => file
                .content_id
                .ok_or_else(|| DomainError::conflict("file has no bound content yet"))?,
        };
        let version = self
            .store
            .get_version(file_id, target)
            .await?
            .ok_or_else(|| DomainError::version_not_found(file_id, target))?;

        if version.status != file_storage_sdk::VersionStatus::Available {
            return Err(DomainError::conflict(
                "cannot issue a download URL for a version whose upload has not been finalized",
            ));
        }

        // One ETag source for both the GET token claims and the returned ticket.
        let content_etag = etag::content_etag(file_id, target);
        let download_url = self.build_download_url(
            file_id,
            target,
            version.backend_id,
            version.backend_path,
            Some((version.mime_type, content_etag.clone())),
        )?;
        self.metrics.record_operation("download_url", "ok");
        Ok(DownloadTicket {
            download_url,
            etag: content_etag,
            version_id: target,
        })
    }

    /// `GET /files/{id}/versions`: list a file's versions, newest first, cursor-paginated and
    /// capped at `ServiceConfig::max_page_size`.
    pub async fn list_versions(
        &self,
        ctx: &SecurityContext,
        file_id: Uuid,
        limit: Option<u64>,
        cursor: Option<toolkit_odata::CursorV1>,
    ) -> Result<toolkit_odata::Page<FileVersion>, DomainError> {
        let prefetch = Self::tenant_scope(ctx);
        let file = self.store.require_file(&prefetch, file_id).await?;
        let _scope = self
            .authorizer
            .authorize(ctx, actions::READ, &file.gts_file_type, Some(file_id))
            .await?;
        let limit = crate::domain::pagination::clamp_limit(
            limit,
            self.cfg.default_page_size,
            self.cfg.max_page_size,
        )?;
        self.store.list_versions_page(file_id, limit, cursor).await
    }

    /// Batched manifest lookup for a `list_versions` page (composite versions only).
    ///
    /// Performs **no authorization of its own**: ids must come from an authorized `list_versions`
    /// call, hence `pub(crate)`.
    pub(crate) async fn manifests_for_versions(
        &self,
        version_ids: &[Uuid],
    ) -> Result<HashMap<Uuid, String>, DomainError> {
        self.store.get_version_manifests(version_ids).await
    }

    /// `GET /files/{id}/versions` plus each composite version's ADR-0006 manifest, truncated to a
    /// manifest-byte budget (see [`Self::fetch_manifests_within_budget`]).
    ///
    /// A truncated page keeps the rows adjacent to the request's cursor (at least one, so resuming
    /// progresses) and rebuilds the cursor on the dropped side, so no gap and no duplicate.
    pub async fn list_versions_with_manifests(
        &self,
        ctx: &SecurityContext,
        file_id: Uuid,
        limit: Option<u64>,
        cursor: Option<toolkit_odata::CursorV1>,
    ) -> Result<toolkit_odata::Page<(FileVersion, Option<String>)>, DomainError> {
        let binding = pagination::versions_binding(file_id);
        let mut page = self
            .list_versions(ctx, file_id, limit, cursor.clone())
            .await?;
        // `list_versions` authorizes the caller and validates the cursor first; only then read its direction.
        let direction = cursor
            .map(|c| pagination::seek(c, pagination::VERSIONS_ID_FIELD, binding.as_deref()))
            .transpose()?
            .map_or(Direction::Forward, |seek| seek.direction);

        let fetched_len = page.items.len();
        if direction == Direction::Backward {
            page.items.reverse();
        }
        let mut manifests = self
            .fetch_manifests_within_budget(&mut page.items, LIST_VERSIONS_MANIFEST_BUDGET_BYTES)
            .await?;
        if direction == Direction::Backward {
            page.items.reverse();
        }
        let budget_truncated = page.items.len() < fetched_len;

        let mut next_cursor = page.page_info.next_cursor.clone();
        let mut prev_cursor = page.page_info.prev_cursor.clone();
        if budget_truncated {
            let rebuild = |v: &FileVersion, direction| {
                pagination::encode(
                    v.created_at,
                    v.version_id,
                    pagination::VERSIONS_ID_FIELD,
                    binding.clone(),
                    direction,
                )
            };
            match direction {
                Direction::Forward => {
                    next_cursor = page
                        .items
                        .last()
                        .map(|v| rebuild(v, Direction::Forward))
                        .transpose()?;
                }
                Direction::Backward => {
                    prev_cursor = page
                        .items
                        .first()
                        .map(|v| rebuild(v, Direction::Backward))
                        .transpose()?;
                }
            }
        }
        let items = page
            .items
            .into_iter()
            .map(|v| {
                let manifest = manifests.remove(&v.version_id);
                (v, manifest)
            })
            .collect();
        Ok(toolkit_odata::Page::new(
            items,
            toolkit_odata::PageInfo {
                next_cursor,
                prev_cursor,
                limit: page.page_info.limit,
            },
        ))
    }

    /// Fetch composite manifests for one page in batches, truncating `versions` via
    /// [`manifest_budget_cutoff`] once the byte total would cross `budget_bytes`. The cutoff covers
    /// only the prefix whose manifests are all fetched (an unfetched one would be admitted free).
    async fn fetch_manifests_within_budget(
        &self,
        versions: &mut Vec<FileVersion>,
        budget_bytes: u64,
    ) -> Result<HashMap<Uuid, String>, DomainError> {
        let mut composite_ids: Vec<Uuid> = Vec::new();
        let mut composite_positions: Vec<usize> = Vec::new();
        for (i, v) in versions.iter().enumerate() {
            if v.hash_mode == HashMode::MULTIPART_COMPOSITE_SHA256 {
                composite_ids.push(v.version_id);
                composite_positions.push(i);
            }
        }

        let mut manifests: HashMap<Uuid, String> = HashMap::new();
        let mut fetched = 0usize;

        for chunk in composite_ids.chunks(MANIFEST_FETCH_BATCH_SIZE) {
            let batch = self.manifests_for_versions(chunk).await?;
            manifests.extend(batch);
            fetched += chunk.len();

            let safe_upto = composite_positions
                .get(fetched)
                .copied()
                .unwrap_or(versions.len());
            let cutoff = manifest_budget_cutoff(&versions[..safe_upto], &manifests, budget_bytes);
            if cutoff < safe_upto {
                versions.truncate(cutoff);
                return Ok(manifests);
            }
            if safe_upto == versions.len() {
                return Ok(manifests);
            }
        }
        Ok(manifests)
    }

    /// Restore a prior version as current (a rebind: pointer swap, no re-upload).
    pub async fn restore_version(
        &self,
        ctx: &SecurityContext,
        file_id: Uuid,
        version_id: Uuid,
    ) -> Result<file_storage_sdk::File, DomainError> {
        let file = self.get_file(ctx, file_id).await?;
        let if_match = etag::etag_for(&file);
        self.bind(ctx, file_id, version_id, if_match.as_deref())
            .await
    }

    /// `DELETE /files/{id}`: remove the file and all versions (FK cascade), then delete the
    /// backend blobs (see [`crate::domain::blob_cleanup`] for blobs that cannot be deleted now).
    /// `If-Match` is **required**; `"*"` deletes unconditionally.
    ///
    /// An exact `If-Match` is checked twice: against the file read here, and, as the bound
    /// `content_id`, in the delete transaction. A bind that commits in between makes the delete
    /// fail with `PreconditionFailed` and leave the file untouched.
    #[tracing::instrument(skip_all)]
    pub async fn delete_file(
        &self,
        ctx: &SecurityContext,
        file_id: Uuid,
        if_match: Option<&str>,
    ) -> Result<(), DomainError> {
        let prefetch = Self::tenant_scope(ctx);
        let file = self.store.require_file(&prefetch, file_id).await?;
        let _scope = self
            .authorizer
            .authorize(ctx, actions::DELETE, &file.gts_file_type, Some(file_id))
            .await?;

        let guard = match if_match.map(str::trim) {
            None => {
                return Err(DomainError::precondition_failed(
                    "If-Match is required to delete a file",
                ));
            }
            Some("*") => DeleteFileGuard::Unconditional,
            Some(expected) => match file.content_id {
                Some(content_id) if expected == etag::content_etag(file_id, content_id) => {
                    DeleteFileGuard::ContentIs(content_id)
                }
                _ => {
                    return Err(DomainError::precondition_failed(
                        "If-Match does not match the current content ETag",
                    ));
                }
            },
        };

        let (audit, event) = Self::file_deleted_records(ctx, &file);
        let outcome = self
            .store
            .delete_file_collecting_versions(&prefetch, file_id, guard, audit, event)
            .await?;
        match outcome {
            DeleteFileOutcome::Deleted(deleted) => self.finish_file_delete(&deleted).await,
            DeleteFileOutcome::NotFound => return Err(DomainError::file_not_found(file_id)),
            DeleteFileOutcome::ContentChanged => {
                return Err(DomainError::precondition_failed(
                    "content pointer changed concurrently; re-read the ETag and retry",
                ));
            }
        }
        self.metrics.record_operation("delete_file", "ok");
        Ok(())
    }

    /// Audit row and `file.deleted` event of a user-initiated whole-file delete; the store fills
    /// in what it reads under the row lock (`version_count`, the event's tenant and owner).
    fn file_deleted_records(ctx: &SecurityContext, file: &File) -> (AuditEntry, FileEvent) {
        let audit = Self::audit_ok(
            ctx,
            Some(file.file_id),
            AuditOperation::DeleteFile,
            serde_json::json!({}),
        );
        let event = Self::make_file_event(
            file.tenant_id,
            file.owner_id,
            file.file_id,
            "file.deleted",
            serde_json::json!({}),
        );
        (audit, event)
    }

    /// After a committed whole-file delete: debit the usage and try to delete the blobs.
    async fn finish_file_delete(&self, deleted: &DeletedFile) {
        let total_bytes: i64 = deleted.versions.iter().map(|v| v.size).sum();
        self.report_usage(UsageDelta {
            tenant_id: deleted.tenant_id,
            owner_id: deleted.owner_id,
            bytes_delta: -total_bytes,
            file_count_delta: -1,
        });
        self.blob_cleaner.attempt_now(&deleted.cleanup).await;
    }

    /// Delete a single version and its blob; deleting the only version deletes the file. There is
    /// no `If-Match` here: the caller names the exact version.
    #[tracing::instrument(skip_all)]
    pub async fn delete_version(
        &self,
        ctx: &SecurityContext,
        file_id: Uuid,
        version_id: Uuid,
    ) -> Result<(), DomainError> {
        let prefetch = Self::tenant_scope(ctx);
        let file = self.store.require_file(&prefetch, file_id).await?;
        let _scope = self
            .authorizer
            .authorize(ctx, actions::DELETE, &file.gts_file_type, Some(file_id))
            .await?;

        let version_audit = Self::audit_ok(
            ctx,
            Some(file_id),
            AuditOperation::DeleteVersion,
            serde_json::json!({ "version_id": version_id }),
        );

        let (file_audit, file_event) = Self::file_deleted_records(ctx, &file);

        // "Is it the only version?" and "is it current?" are decided under the file's row lock.
        let outcome = self
            .store
            .delete_version_or_whole_file(
                &prefetch,
                file_id,
                version_id,
                version_audit,
                file_audit,
                file_event,
            )
            .await?;
        match outcome {
            DeleteVersionOutcome::VersionDeleted { size, cleanup } => {
                self.report_usage(UsageDelta {
                    tenant_id: file.tenant_id,
                    owner_id: file.owner_id,
                    bytes_delta: -size,
                    file_count_delta: 0,
                });
                self.blob_cleaner.attempt_now(&[cleanup]).await;
            }
            DeleteVersionOutcome::FileDeleted(deleted) => self.finish_file_delete(&deleted).await,
            DeleteVersionOutcome::FileNotFound => return Err(DomainError::file_not_found(file_id)),
            DeleteVersionOutcome::VersionNotFound => {
                return Err(DomainError::version_not_found(file_id, version_id));
            }
            DeleteVersionOutcome::IsCurrent => {
                return Err(DomainError::conflict(
                    "cannot delete the current version; bind another version first",
                ));
            }
        }
        self.metrics.record_operation("delete_version", "ok");
        Ok(())
    }
}

/// Aggregate manifest-byte budget for one page, enforced while fetching rather than as a cap on `?limit`.
const LIST_VERSIONS_MANIFEST_BUDGET_BYTES: u64 = 4 * 1024 * 1024;

/// Composite manifests fetched per DB round trip (bounds the fetch past an early cutoff).
const MANIFEST_FETCH_BATCH_SIZE: usize = 8;

/// How many of `versions` (ordered outwards from the cursor) fit in `budget_bytes` of manifests.
///
/// The first is always kept even if over budget (a manifest is bounded, ~1 MiB), so a client
/// resuming after it makes progress. Any truncation forces the paging-direction cursor to be rebuilt.
fn manifest_budget_cutoff(
    versions: &[FileVersion],
    manifests: &HashMap<Uuid, String>,
    budget_bytes: u64,
) -> usize {
    let mut used_bytes: u64 = 0;
    for (i, v) in versions.iter().enumerate() {
        let Some(manifest) = manifests.get(&v.version_id) else {
            continue; // whole-sha256 (or no manifest found): no budget consumed
        };
        let size = manifest.len() as u64;
        if i > 0 && used_bytes.saturating_add(size) > budget_bytes {
            return i;
        }
        used_bytes = used_bytes.saturating_add(size);
    }
    versions.len()
}

#[cfg(test)]
#[path = "read_ops_tests.rs"]
mod read_ops_tests;
