//! Durable cleanup of backend blobs whose version rows were deleted.
//!
//! The transaction that removes a version row also records a [`BlobCleanupTask`] with the blob's
//! exact location (`blob_cleanup_queue`), so the location survives a crash right after the commit.
//! The deleting call then tries the blob once ([`BlobCleaner::attempt_now`]); a failed or
//! impossible attempt leaves the task, and [`BlobCleaner::drain`] retries it. Deleting an absent
//! blob succeeds on every backend and a version's path is never reused, so a repeated or
//! concurrent attempt is harmless.

use std::collections::HashSet;
use std::sync::Arc;

use time::{Duration, OffsetDateTime};
use tokio_util::sync::CancellationToken;
use toolkit_macros::domain_model;
use uuid::Uuid;

use file_storage_sdk::FileVersion;

use crate::domain::error::DomainError;
use crate::domain::ports::{CleanupStore, FileStorageMetricsPort};
use crate::infra::backend::BackendRegistry;
use crate::infra::metrics::NoopMetrics;

/// Delay before the second background attempt; it doubles per failure up to [`RETRY_MAX_DELAY`].
const RETRY_BASE_DELAY: Duration = Duration::seconds(60);
const RETRY_MAX_DELAY: Duration = Duration::hours(1);

/// How long one blob delete may take; a backend that does not answer in time counts as failed.
const DELETE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Tasks loaded per query while draining the queue.
const DRAIN_BATCH: u64 = 100;

/// One backend blob to delete.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobCleanupTask {
    pub task_id: Uuid,
    pub file_id: Uuid,
    pub version_id: Uuid,
    pub backend_id: String,
    pub backend_path: String,
    /// Failed background attempts so far.
    pub attempts: i32,
}

impl BlobCleanupTask {
    /// A new task for the blob of `version`.
    #[must_use]
    pub fn for_version(version: &FileVersion) -> Self {
        Self {
            task_id: Uuid::now_v7(),
            file_id: version.file_id,
            version_id: version.version_id,
            backend_id: version.backend_id.clone(),
            backend_path: version.backend_path.clone(),
            attempts: 0,
        }
    }

    /// The attempt count and due time to record after one more background failure at `now`.
    fn after_failure(&self, now: OffsetDateTime) -> (i32, OffsetDateTime) {
        let exponent = u32::try_from(self.attempts).unwrap_or(0).min(16);
        let delay = (RETRY_BASE_DELAY * 2_i32.pow(exponent)).min(RETRY_MAX_DELAY);
        (self.attempts.saturating_add(1), now + delay)
    }
}

/// Which state of the locked `files` row allows a whole-file delete.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteFileGuard {
    /// Delete whatever content is bound (`If-Match: *`, retention expiry).
    Unconditional,
    /// Delete only while this version is still the bound content (an exact `If-Match`).
    ContentIs(Uuid),
}

/// A committed whole-file delete, as seen under the row lock.
#[domain_model]
#[derive(Debug, Clone)]
pub struct DeletedFile {
    pub tenant_id: Uuid,
    pub owner_id: Uuid,
    /// Every version removed with the file.
    pub versions: Vec<FileVersion>,
    /// One recorded cleanup task per removed version.
    pub cleanup: Vec<BlobCleanupTask>,
}

/// Outcome of a guarded whole-file delete.
#[domain_model]
#[derive(Debug, Clone)]
pub enum DeleteFileOutcome {
    Deleted(DeletedFile),
    NotFound,
    /// The bound content is not the one the caller verified; nothing was changed.
    ContentChanged,
}

/// Outcome of deleting one version, or the whole file when it is the only one.
#[domain_model]
#[derive(Debug, Clone)]
pub enum DeleteVersionOutcome {
    VersionDeleted {
        /// Size of the removed version in bytes.
        size: i64,
        cleanup: BlobCleanupTask,
    },
    FileDeleted(DeletedFile),
    FileNotFound,
    VersionNotFound,
    /// The version is the bound content of a file that has other versions.
    IsCurrent,
}

/// Tally of one drain of the queue.
#[domain_model]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct BlobCleanupTally {
    /// Tasks finished: the blob is gone (or never existed) and the task was removed.
    pub deleted: usize,
    /// Tasks whose blob could not be deleted; they stay queued with a later due time.
    pub deferred: usize,
}

/// Result of one try to delete a blob.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attempt {
    Deleted,
    Failed,
    /// The backend did not answer within the deadline.
    TimedOut,
}

/// Deletes queued blobs and settles their tasks.
#[allow(unknown_lints, de0309_must_have_domain_model)]
#[derive(Clone)]
pub struct BlobCleaner {
    store: Arc<dyn CleanupStore>,
    backends: BackendRegistry,
    /// Defaults to a no-op; `with_metrics` installs the real meter.
    metrics: Arc<dyn FileStorageMetricsPort>,
    delete_timeout: std::time::Duration,
}

impl BlobCleaner {
    #[must_use]
    pub fn new(store: Arc<dyn CleanupStore>, backends: BackendRegistry) -> Self {
        Self {
            store,
            backends,
            metrics: Arc::new(NoopMetrics),
            delete_timeout: DELETE_TIMEOUT,
        }
    }

    /// Replace the deadline of one blob delete (default 10 seconds).
    #[must_use]
    pub fn with_delete_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.delete_timeout = timeout;
        self
    }

    /// Install a real metrics port.
    #[must_use]
    pub fn with_metrics(mut self, metrics: Arc<dyn FileStorageMetricsPort>) -> Self {
        self.metrics = metrics;
        self
    }

    /// Try freshly committed tasks once, on the path that deleted the rows.
    ///
    /// Never fails: a task whose blob or queue row could not be deleted stays due and is replayed
    /// by the next drain. After a timeout the backend's other tasks are left to the drain too, so
    /// a backend that hangs delays the caller by one deadline, not by one per version.
    pub async fn attempt_now(&self, tasks: &[BlobCleanupTask]) {
        let mut stalled: HashSet<&str> = HashSet::new();
        for task in tasks {
            if stalled.contains(task.backend_id.as_str()) {
                continue;
            }
            match self.delete_blob(task).await {
                Attempt::Deleted => {
                    if let Err(err) = self.store.complete_blob_cleanup(task.task_id).await {
                        tracing::warn!(
                            ?err,
                            task_id = %task.task_id,
                            "failed to remove a finished blob cleanup task; it will be replayed"
                        );
                    }
                }
                Attempt::Failed => {}
                Attempt::TimedOut => {
                    stalled.insert(&task.backend_id);
                }
            }
        }
    }

    /// Retry every task due at `now`.
    ///
    /// A blob that still cannot be deleted, or whose backend is not configured, is postponed with
    /// a growing delay and never dropped. A store error ends the drain; the next one resumes.
    /// Overlapping drains on several instances at worst repeat an idempotent delete.
    ///
    /// A backend that times out is not called again in this drain: its other tasks are postponed
    /// by the base delay without counting as attempts, so they do not hold up other backends.
    #[tracing::instrument(skip_all)]
    pub async fn drain(&self, now: OffsetDateTime) -> BlobCleanupTally {
        let mut tally = BlobCleanupTally::default();
        let mut stalled = HashSet::new();
        loop {
            match self.drain_batch(now, &mut stalled, &mut tally).await {
                // Each task of a full batch was removed or moved past `now`, so this terminates.
                Ok(taken) if taken as u64 == DRAIN_BATCH => {}
                Ok(_) => return tally,
                Err(err) => {
                    tracing::warn!(?err, "blob cleanup queue is unavailable");
                    return tally;
                }
            }
        }
    }

    /// Drain at once and then every `period`, until `cancel`.
    pub async fn run(&self, period: std::time::Duration, cancel: CancellationToken) {
        let mut tick = tokio::time::interval(period);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = cancel.cancelled() => return,
                _ = tick.tick() => {}
            }
            // Dropping a drain half-way is safe: an unsettled task is simply replayed.
            let tally = tokio::select! {
                () = cancel.cancelled() => return,
                tally = self.drain(OffsetDateTime::now_utc()) => tally,
            };
            if tally != BlobCleanupTally::default() {
                tracing::info!(
                    deleted = tally.deleted,
                    deferred = tally.deferred,
                    "blob cleanup queue drained"
                );
            }
        }
    }

    /// Process one batch of due tasks; returns how many were taken.
    async fn drain_batch(
        &self,
        now: OffsetDateTime,
        stalled: &mut HashSet<String>,
        tally: &mut BlobCleanupTally,
    ) -> Result<usize, DomainError> {
        let tasks = self.store.list_due_blob_cleanup(now, DRAIN_BATCH).await?;
        for task in &tasks {
            let (attempts, due) = if stalled.contains(&task.backend_id) {
                (task.attempts, now + RETRY_BASE_DELAY)
            } else {
                match self.delete_blob(task).await {
                    Attempt::Deleted => {
                        self.store.complete_blob_cleanup(task.task_id).await?;
                        tally.deleted += 1;
                        continue;
                    }
                    Attempt::Failed => {}
                    Attempt::TimedOut => {
                        stalled.insert(task.backend_id.clone());
                    }
                }
                task.after_failure(now)
            };
            self.store
                .defer_blob_cleanup(task.task_id, attempts, due)
                .await?;
            tally.deferred += 1;
        }
        Ok(tasks.len())
    }

    /// Try to delete the task's blob; anything but `Deleted` is logged and counted, and leaves the
    /// task to a later attempt. A call that is given up may still delete the blob, which is
    /// harmless.
    ///
    /// An empty `backend_id` means the default backend, as in the finalize paths.
    async fn delete_blob(&self, task: &BlobCleanupTask) -> Attempt {
        let backend = if task.backend_id.is_empty() {
            Ok(self.backends.default_backend())
        } else {
            self.backends.get(&task.backend_id)
        };
        let (result, attempt) = match backend {
            Ok(backend) => {
                let delete = backend.delete(&task.backend_path);
                match tokio::time::timeout(self.delete_timeout, delete).await {
                    Ok(result) => (result, Attempt::Failed),
                    Err(_elapsed) => (
                        Err(DomainError::backend_unavailable(
                            &task.backend_id,
                            "the delete timed out",
                        )),
                        Attempt::TimedOut,
                    ),
                }
            }
            Err(unknown_backend) => (Err(unknown_backend), Attempt::Failed),
        };
        let Err(err) = result else {
            return Attempt::Deleted;
        };
        self.metrics
            .record_backend_error(&task.backend_id, "delete");
        tracing::warn!(
            ?err,
            backend_id = %task.backend_id,
            path = %task.backend_path,
            attempts = task.attempts,
            "blob delete failed; the cleanup task stays queued"
        );
        attempt
    }
}

#[cfg(test)]
#[path = "blob_cleanup_tests.rs"]
mod blob_cleanup_tests;
