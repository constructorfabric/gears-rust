//! Deleting files and versions: the `If-Match` check against concurrent binds, and the durable
//! cleanup of the backend blobs that the deleted version rows pointed to.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration as StdDuration;

use async_trait::async_trait;
use bytes::Bytes;
use time::{Duration, OffsetDateTime};
use tokio_util::sync::CancellationToken;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use file_storage::domain::audit::{AuditEntry, AuditOperation, FileEvent};
use file_storage::domain::authz::{Authorizer, actions};
use file_storage::domain::blob_cleanup::{
    BlobCleaner, BlobCleanupTally, BlobCleanupTask, DeleteFileGuard, DeleteFileOutcome,
};
use file_storage::domain::error::DomainError;
use file_storage::domain::etag::content_etag;
use file_storage::domain::service::FileService;
use file_storage::infra::backend::{InMemoryBackend, StorageBackend};
use file_storage::infra::storage::repo::VersionRepo;
use file_storage_sdk::FileVersion;

mod common;
use common::{
    CountingBackend, Stack, StackBuilder, backend_path, bare_file, content_id_of, ctx,
    insert_zero_age_rule, raw_count, version_row,
};

const QUEUE: &str = "blob_cleanup_queue";

/// What another request commits while a delete is between its first read and its transaction.
#[derive(Clone, Copy)]
enum Race {
    Bind(Uuid),
    AddVersion,
}

/// Grants everything in the caller's tenant and runs `race` once, on the first `DELETE` decision:
/// that decision falls exactly between the read that the `ETag` is checked against and the delete
/// transaction.
#[derive(Default)]
struct RacingAuthorizer {
    svc: OnceLock<Arc<FileService>>,
    race: Mutex<Option<Race>>,
}

#[async_trait]
impl Authorizer for RacingAuthorizer {
    async fn authorize(
        &self,
        ctx: &SecurityContext,
        action: &str,
        _gts_file_type: &str,
        file_id: Option<Uuid>,
    ) -> Result<AccessScope, DomainError> {
        let race = if action == actions::DELETE {
            self.race.lock().unwrap().take()
        } else {
            None
        };
        if let (Some(race), Some(svc), Some(file_id)) = (race, self.svc.get(), file_id) {
            match race {
                Race::Bind(version_id) => {
                    svc.restore_version(ctx, file_id, version_id).await?;
                }
                Race::AddVersion => {
                    svc.presign_version(ctx, file_id, None).await?;
                }
            }
        }
        Ok(AccessScope::for_tenant(ctx.subject_tenant_id()))
    }

    async fn authorize_allow_empty(
        &self,
        ctx: &SecurityContext,
        action: &str,
        gts_file_type: &str,
        file_id: Option<Uuid>,
    ) -> Result<AccessScope, DomainError> {
        self.authorize(ctx, action, gts_file_type, file_id).await
    }
}

/// A stack whose deletes can be raced and whose blob deletes can be made to fail.
struct Env {
    s: Stack,
    ctx: SecurityContext,
    blobs: Arc<CountingBackend>,
    authorizer: Arc<RacingAuthorizer>,
}

/// A file with two uploaded versions, the first of them bound.
struct TwoVersions {
    file_id: Uuid,
    bound: Uuid,
    other: Uuid,
}

/// Every way to delete a version row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeletePath {
    File,
    Version,
    OnlyVersion,
    Retention,
    /// The sweep of pending versions that were never finalized.
    AbandonedPending,
    /// The sweep of a session whose completer died after it assembled the object.
    ExpiredMultipart,
    MultipartAbort,
}

impl DeletePath {
    const ALL: [Self; 7] = [
        Self::File,
        Self::Version,
        Self::OnlyVersion,
        Self::Retention,
        Self::AbandonedPending,
        Self::ExpiredMultipart,
        Self::MultipartAbort,
    ];

    /// Whether the file still has other versions afterwards.
    fn keeps_file(self) -> bool {
        matches!(
            self,
            Self::Version | Self::ExpiredMultipart | Self::MultipartAbort
        )
    }
}

impl Env {
    async fn new() -> Self {
        Self::with_grace_secs(86400).await
    }

    /// `grace_secs`: the age from which the sweep takes a pending version for abandoned.
    async fn with_grace_secs(grace_secs: u64) -> Self {
        let blobs = CountingBackend::new(Arc::new(InMemoryBackend::new("mem")));
        let authorizer = Arc::new(RacingAuthorizer::default());
        let s = StackBuilder::new("delete-test")
            .backends(vec![Arc::clone(&blobs) as Arc<dyn StorageBackend>], "mem")
            .authorizer(Arc::clone(&authorizer) as Arc<dyn Authorizer>)
            .grace_secs(grace_secs)
            .build()
            .await;
        authorizer.svc.set(Arc::clone(&s.svc)).ok();
        Self {
            s,
            ctx: ctx(Uuid::now_v7()),
            blobs,
            authorizer,
        }
    }

    fn race(&self, race: Race) {
        *self.authorizer.race.lock().unwrap() = Some(race);
    }

    async fn upload(&self, file_id: Uuid, version_id: Uuid) {
        self.s
            .dp
            .put_content(
                &self.ctx,
                file_id,
                version_id,
                "text/plain",
                Bytes::from_static(b"text"),
            )
            .await
            .unwrap();
    }

    async fn two_versions(&self) -> TwoVersions {
        let file_id = common::bound_file(&self.s.svc, &self.s.dp, &self.ctx, b"text")
            .await
            .file_id;
        let bound = content_id_of(&self.s.store, file_id).await.unwrap();
        let other = self
            .s
            .svc
            .presign_version(&self.ctx, file_id, None)
            .await
            .unwrap()
            .version_id;
        self.upload(file_id, other).await;
        TwoVersions {
            file_id,
            bound,
            other,
        }
    }

    async fn delete_file(&self, file_id: Uuid, if_match: &str) -> Result<(), DomainError> {
        self.s
            .svc
            .delete_file(&self.ctx, file_id, Some(if_match))
            .await
    }

    async fn file_exists(&self, file_id: Uuid) -> bool {
        self.s
            .store
            .get_file(&AccessScope::allow_all(), file_id)
            .await
            .unwrap()
            .is_some()
    }

    async fn blob_exists(&self, file_id: Uuid, version_id: Uuid) -> bool {
        self.blobs
            .exists(&backend_path(file_id, version_id))
            .await
            .unwrap()
    }

    async fn queued(&self) -> i64 {
        raw_count(&self.s.dsn, QUEUE).await
    }

    async fn due(&self, now: OffsetDateTime) -> Vec<BlobCleanupTask> {
        self.s.store.list_due_blob_cleanup(now, 100).await.unwrap()
    }

    /// `(operation, detail)` of the file's audit rows for `operation`.
    async fn audited(&self, file_id: Uuid, operation: &str) -> Vec<serde_json::Value> {
        self.s
            .store
            .list_audit(file_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|row| row.operation == operation)
            .map(|row| row.detail)
            .collect()
    }

    async fn deleted_events(&self, file_id: Uuid) -> Vec<serde_json::Value> {
        self.s
            .store
            .list_file_events(file_id)
            .await
            .unwrap()
            .into_iter()
            .filter(|event| event.event_type == "file.deleted")
            .map(|event| event.payload)
            .collect()
    }

    /// Store a blob for a version without finalizing it.
    async fn put_blob(&self, file_id: Uuid, version_id: Uuid) {
        self.blobs
            .put(
                &backend_path(file_id, version_id),
                Bytes::from_static(b"text"),
            )
            .await
            .unwrap();
    }

    /// Delete a version through `path` while the backend cannot delete its blob; returns its file
    /// and version ids.
    async fn delete_with_stuck_blob(&self, path: DeletePath) -> (Uuid, Uuid) {
        let (svc, msvc, ctx) = (&self.s.svc, &self.s.msvc, &self.ctx);
        let mut upload_id = None;
        let (file_id, stuck) = match path {
            DeletePath::File | DeletePath::Version | DeletePath::Retention => {
                let v = self.two_versions().await;
                (v.file_id, v.other)
            }
            DeletePath::OnlyVersion => {
                let t = common::bound_file(svc, &self.s.dp, ctx, b"text").await;
                (t.file_id, t.version_id)
            }
            DeletePath::AbandonedPending => {
                let t = svc
                    .create_file(ctx, common::new_file("doc.bin"), None, false)
                    .await
                    .unwrap();
                self.put_blob(t.file_id, t.version_id).await;
                (t.file_id, t.version_id)
            }
            DeletePath::ExpiredMultipart | DeletePath::MultipartAbort => {
                let file_id = self.two_versions().await.file_id;
                let plan = common::initiate(msvc, ctx, file_id, 4).await;
                self.put_blob(file_id, plan.version_id).await;
                upload_id = Some(plan.upload_id);
                (file_id, plan.version_id)
            }
        };
        self.blobs.fail_delete(&backend_path(file_id, stuck));

        match path {
            DeletePath::File => self.delete_file(file_id, "*").await.unwrap(),
            DeletePath::Version | DeletePath::OnlyVersion => {
                svc.delete_version(ctx, file_id, stuck).await.unwrap();
            }
            DeletePath::MultipartAbort => msvc
                .abort_multipart_upload(ctx, file_id, upload_id.unwrap())
                .await
                .unwrap(),
            _ => self.sweep_one(path, upload_id).await,
        }
        (file_id, stuck)
    }

    /// Run the sweep so that it deletes exactly one item through `path`.
    async fn sweep_one(&self, path: DeletePath, upload_id: Option<Uuid>) {
        let tenant_id = self.ctx.subject_tenant_id();
        match (path, upload_id) {
            (DeletePath::Retention, _) => {
                insert_zero_age_rule(&self.s.store, tenant_id).await;
                let swept = self.s.engine.run_sweep().await;
                assert_eq!(swept.retention_expired_deleted, 1);
            }
            (DeletePath::AbandonedPending, _) => {
                let swept = self.s.engine.run_sweep().await;
                assert_eq!(swept.abandoned_pending_deleted, 1);
            }
            (DeletePath::ExpiredMultipart, Some(upload_id)) => {
                common::plant_lease(&self.s.multipart_store, upload_id, "dead", -3600).await;
                let expired = OffsetDateTime::now_utc() - Duration::hours(1);
                self.s
                    .store
                    .set_multipart_expires_at_for_test(upload_id, expired)
                    .await
                    .unwrap();
                let swept = self.s.engine.run_sweep().await;
                assert_eq!(swept.expired_multipart_aborted, 1);
            }
            _ => unreachable!("{path:?} is not a sweep"),
        }
    }

    /// A cleaner over this stack that gives up on a hanging delete soon.
    fn impatient_cleaner(&self) -> BlobCleaner {
        self.s
            .svc
            .blob_cleaner()
            .clone()
            .with_delete_timeout(StdDuration::from_millis(50))
    }

    /// Insert `count` more versions of `file_id` on `backend_id`, without blobs.
    async fn add_versions(&self, file_id: Uuid, backend_id: &str, count: usize) {
        let conn = self.s.db.conn().unwrap();
        for _ in 0..count {
            let version = FileVersion {
                backend_id: backend_id.to_owned(),
                ..version_row(file_id, Uuid::now_v7())
            };
            VersionRepo::new()
                .insert(&conn, &AccessScope::allow_all(), &version)
                .await
                .unwrap();
        }
    }

    /// Commit the delete transaction without what the request does after it: the state a process
    /// leaves when it dies right after the commit.
    async fn delete_file_and_crash(&self, file_id: Uuid) {
        let tenant_id = self.ctx.subject_tenant_id();
        let audit = AuditEntry::success(
            tenant_id,
            "user",
            self.ctx.subject_id(),
            Some(file_id),
            AuditOperation::DeleteFile,
            serde_json::json!({}),
        );
        let event = FileEvent {
            tenant_id,
            owner_id: self.ctx.subject_id(),
            file_id,
            event_type: "file.deleted".to_owned(),
            payload: serde_json::json!({}),
        };
        let outcome = self
            .s
            .store
            .delete_file_collecting_versions(
                &AccessScope::allow_all(),
                file_id,
                DeleteFileGuard::Unconditional,
                audit,
                event,
            )
            .await
            .unwrap();
        assert!(matches!(outcome, DeleteFileOutcome::Deleted(_)));
    }
}

fn tally(deleted: usize, deferred: usize) -> BlobCleanupTally {
    BlobCleanupTally { deleted, deferred }
}

fn assert_not_found(result: &Result<(), DomainError>, row: &str) {
    assert!(
        matches!(result, Err(DomainError::FileNotFound { .. })),
        "{row}: got {result:?}"
    );
}

/// Other content bound after the `ETag` matched: the exact `If-Match` no longer holds, so nothing
/// is deleted or recorded. The new `ETag` then deletes the file.
#[tokio::test]
async fn exact_if_match_loses_to_a_concurrent_bind_and_changes_nothing() {
    let env = Env::new().await;
    let TwoVersions {
        file_id,
        bound,
        other,
    } = env.two_versions().await;
    let audit_before = env.s.store.list_audit(file_id).await.unwrap().len();
    let events_before = env.s.store.list_file_events(file_id).await.unwrap().len();

    env.race(Race::Bind(other));
    let err = env
        .delete_file(file_id, &content_etag(file_id, bound))
        .await
        .unwrap_err();
    assert!(
        matches!(err, DomainError::PreconditionFailed { .. }),
        "got {err:?}"
    );

    assert_eq!(content_id_of(&env.s.store, file_id).await, Some(other));
    for version_id in [bound, other] {
        assert!(
            env.s
                .store
                .get_version(file_id, version_id)
                .await
                .unwrap()
                .is_some()
        );
        assert!(env.blob_exists(file_id, version_id).await);
    }
    assert_eq!(env.queued().await, 0);
    assert!(env.audited(file_id, "delete_file").await.is_empty());
    assert!(env.deleted_events(file_id).await.is_empty());
    // Only the racing bind left records.
    assert_eq!(
        env.s.store.list_audit(file_id).await.unwrap().len(),
        audit_before + 1
    );
    assert_eq!(
        env.s.store.list_file_events(file_id).await.unwrap().len(),
        events_before + 1
    );

    env.delete_file(file_id, &content_etag(file_id, other))
        .await
        .unwrap();
    assert!(!env.file_exists(file_id).await);
}

/// `*` accepts whatever content is bound when the transaction runs.
#[tokio::test]
async fn wildcard_if_match_deletes_the_file_despite_a_concurrent_bind() {
    let env = Env::new().await;
    let v = env.two_versions().await;
    env.race(Race::Bind(v.other));

    env.delete_file(v.file_id, "*").await.unwrap();

    assert!(!env.file_exists(v.file_id).await);
    assert!(!env.blob_exists(v.file_id, v.bound).await);
    assert!(!env.blob_exists(v.file_id, v.other).await);
    assert_eq!(env.queued().await, 0);
}

/// A repeated delete and a delete of an unknown file are `FileNotFound` with either form of
/// `If-Match`, and add no second audit row or event.
#[tokio::test]
async fn repeated_and_missing_file_deletes_are_not_found() {
    let env = Env::new().await;
    let v = env.two_versions().await;
    let current = content_etag(v.file_id, v.bound);
    env.delete_file(v.file_id, &current).await.unwrap();

    for if_match in [current.as_str(), "*"] {
        assert_not_found(&env.delete_file(v.file_id, if_match).await, "repeated");
        assert_not_found(&env.delete_file(Uuid::now_v7(), if_match).await, "missing");
    }
    assert_eq!(env.audited(v.file_id, "delete_file").await.len(), 1);
    assert_eq!(env.deleted_events(v.file_id).await.len(), 1);
}

/// A version added after the delete's first read is deleted with the file: the versions, their
/// tasks and `version_count` come from inside the transaction.
#[tokio::test]
async fn whole_file_delete_covers_a_version_added_meanwhile() {
    let env = Env::new().await;
    let v = env.two_versions().await;
    env.race(Race::AddVersion);

    env.delete_file(v.file_id, &content_etag(v.file_id, v.bound))
        .await
        .unwrap();

    let expected = serde_json::json!({ "version_count": 3 });
    assert_eq!(
        env.audited(v.file_id, "delete_file").await,
        std::slice::from_ref(&expected)
    );
    assert_eq!(env.deleted_events(v.file_id).await, [expected]);
    assert_eq!(env.queued().await, 0);
}

/// "The only version" is decided inside the transaction as well: a version added meanwhile keeps
/// the file.
#[tokio::test]
async fn version_delete_keeps_the_file_when_a_version_is_added_meanwhile() {
    let env = Env::new().await;
    let ticket = env
        .s
        .svc
        .create_file(&env.ctx, common::new_file("doc.bin"), None, false)
        .await
        .unwrap();
    env.race(Race::AddVersion);

    env.s
        .svc
        .delete_version(&env.ctx, ticket.file_id, ticket.version_id)
        .await
        .unwrap();

    let left = env.s.store.list_versions(ticket.file_id).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_ne!(left[0].version_id, ticket.version_id);
    assert!(env.deleted_events(ticket.file_id).await.is_empty());
}

/// The process dies between the commit and the blob deletes: the tasks hold every location, and
/// the next process deletes the blobs. One blob that is already gone counts as deleted.
#[tokio::test]
async fn blobs_are_deleted_after_a_crash_that_followed_the_commit() {
    let env = Env::new().await;
    let v = env.two_versions().await;
    env.delete_file_and_crash(v.file_id).await;

    assert!(!env.file_exists(v.file_id).await);
    let mut paths: Vec<(String, String)> = env
        .due(OffsetDateTime::now_utc())
        .await
        .into_iter()
        .map(|t| (t.backend_id, t.backend_path))
        .collect();
    paths.sort();
    let mut expected = [v.bound, v.other].map(|id| ("mem".to_owned(), backend_path(v.file_id, id)));
    expected.sort();
    assert_eq!(paths, expected);

    // The first process may also have died after deleting a blob, before removing its task.
    env.blobs
        .delete(&backend_path(v.file_id, v.bound))
        .await
        .unwrap();
    let restarted = StackBuilder::new("delete-test")
        .db(Arc::clone(&env.s.db), &env.s.dsn)
        .backends(
            vec![Arc::clone(&env.blobs) as Arc<dyn StorageBackend>],
            "mem",
        )
        .build()
        .await;
    let cleaner = restarted.svc.blob_cleaner();
    assert_eq!(cleaner.drain(OffsetDateTime::now_utc()).await, tally(2, 0));
    assert!(!env.blob_exists(v.file_id, v.other).await);
    assert_eq!(env.queued().await, 0);
    assert_eq!(cleaner.drain(OffsetDateTime::now_utc()).await, tally(0, 0));
}

/// Every delete path succeeds while the backend fails, keeps a task for exactly the blob it could
/// not delete, and that task deletes the blob once the backend recovers.
#[tokio::test]
async fn failed_blob_delete_stays_queued_on_every_delete_path() {
    for path in DeletePath::ALL {
        let env = if path == DeletePath::AbandonedPending {
            Env::with_grace_secs(0).await
        } else {
            Env::new().await
        };
        let (file_id, stuck) = env.delete_with_stuck_blob(path).await;

        assert_eq!(
            env.file_exists(file_id).await,
            path.keeps_file(),
            "{path:?}"
        );
        assert!(
            env.s
                .store
                .get_version(file_id, stuck)
                .await
                .unwrap()
                .is_none(),
            "{path:?}"
        );
        assert!(env.blob_exists(file_id, stuck).await, "{path:?}");
        // The deleting call's own attempt does not postpone the task.
        let due = env.due(OffsetDateTime::now_utc()).await;
        assert_eq!(due.len(), 1, "{path:?}: {due:?}");
        assert_eq!(due[0].version_id, stuck, "{path:?}");
        assert_eq!(due[0].backend_path, backend_path(file_id, stuck));
        assert_eq!(due[0].attempts, 0, "{path:?}");

        env.blobs.heal();
        let swept = env.s.engine.run_sweep().await;
        assert_eq!(swept.blob_cleanup, tally(1, 0), "{path:?}");
        assert!(!env.blob_exists(file_id, stuck).await, "{path:?}");
        assert_eq!(env.queued().await, 0, "{path:?}");
    }
}

/// A background failure postpones only the failed task, and a drain in between leaves it alone.
#[tokio::test]
async fn failed_background_attempt_is_postponed_and_retried() {
    let env = Env::new().await;
    let v = env.two_versions().await;
    env.blobs.fail_delete(&backend_path(v.file_id, v.other));
    env.delete_file_and_crash(v.file_id).await;
    let cleaner = env.s.svc.blob_cleaner();
    let now = OffsetDateTime::now_utc();

    assert_eq!(cleaner.drain(now).await, tally(1, 1));
    assert!(!env.blob_exists(v.file_id, v.bound).await);
    assert!(env.blob_exists(v.file_id, v.other).await);

    env.blobs.heal();
    assert_eq!(cleaner.drain(now).await, tally(0, 0), "not due yet");
    let later = now + Duration::seconds(61);
    let due = env.due(later).await;
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].attempts, 1);
    assert_eq!(cleaner.drain(later).await, tally(1, 0));
    assert!(!env.blob_exists(v.file_id, v.other).await);
    assert_eq!(env.queued().await, 0);
}

/// A version on a backend that is not configured: the delete succeeds and the task waits until
/// the backend is configured again.
#[tokio::test]
async fn task_for_an_unknown_backend_waits_for_the_backend() {
    let (mem, alt) = common::mem_and_alt_backends();
    let without_alt = StackBuilder::new("delete-test")
        .backends(vec![Arc::clone(&mem)], "mem")
        .build()
        .await;
    let ctx = ctx(Uuid::now_v7());
    let file_id = bare_file(&without_alt.svc, &ctx).await;
    let on_alt = FileVersion {
        backend_id: "alt".to_owned(),
        ..version_row(file_id, Uuid::now_v7())
    };
    VersionRepo::new()
        .insert(
            &without_alt.db.conn().unwrap(),
            &AccessScope::allow_all(),
            &on_alt,
        )
        .await
        .unwrap();
    alt.put(&on_alt.backend_path, Bytes::from_static(b"text"))
        .await
        .unwrap();

    without_alt
        .svc
        .delete_file(&ctx, file_id, Some("*"))
        .await
        .unwrap();
    let now = OffsetDateTime::now_utc();
    assert_eq!(
        without_alt.svc.blob_cleaner().drain(now).await,
        tally(0, 1),
        "only the task of the unknown backend is left"
    );
    assert!(alt.exists(&on_alt.backend_path).await.unwrap());

    let with_alt = StackBuilder::new("delete-test")
        .db(Arc::clone(&without_alt.db), &without_alt.dsn)
        .backends(vec![mem, Arc::clone(&alt)], "mem")
        .build()
        .await;
    assert_eq!(
        with_alt
            .svc
            .blob_cleaner()
            .drain(now + Duration::seconds(61))
            .await,
        tally(1, 0)
    );
    assert!(!alt.exists(&on_alt.backend_path).await.unwrap());
    assert_eq!(raw_count(&with_alt.dsn, QUEUE).await, 0);
}

/// A drain works through more tasks than one query returns, and ends when none of them succeeds.
#[tokio::test]
async fn drain_covers_a_queue_longer_than_one_batch() {
    for (backend_id, expected) in [("mem", tally(151, 0)), ("not-configured", tally(1, 150))] {
        let env = Env::new().await;
        let file_id = bare_file(&env.s.svc, &env.ctx).await;
        env.add_versions(file_id, backend_id, 150).await;
        env.delete_file_and_crash(file_id).await;
        assert_eq!(env.queued().await, 151);

        let cleaner = env.s.svc.blob_cleaner();
        let now = OffsetDateTime::now_utc();
        assert_eq!(cleaner.drain(now).await, expected, "{backend_id}");
        assert_eq!(
            env.queued().await,
            i64::try_from(expected.deferred).unwrap()
        );
        assert_eq!(cleaner.drain(now).await, tally(0, 0), "{backend_id}");
    }
}

/// A backend that hangs costs a drain one deadline: its other tasks are postponed without a call,
/// tasks of other backends are not held up, and all of them are retried once the backend answers.
#[tokio::test]
async fn hung_backend_does_not_hold_up_the_queue() {
    let (_, alt) = common::mem_and_alt_backends();
    let hung = CountingBackend::new(Arc::new(InMemoryBackend::new("mem")));
    let s = StackBuilder::new("delete-test")
        .backends(vec![Arc::clone(&hung) as _, Arc::clone(&alt)], "mem")
        .build()
        .await;
    let env = Env {
        s,
        ctx: ctx(Uuid::now_v7()),
        blobs: hung,
        authorizer: Arc::default(),
    };
    let v = env.two_versions().await;
    env.add_versions(v.file_id, "alt", 1).await;
    for version_id in [v.bound, v.other] {
        env.blobs.hang_delete(&backend_path(v.file_id, version_id));
    }
    env.delete_file_and_crash(v.file_id).await;
    let cleaner = env.impatient_cleaner();
    let now = OffsetDateTime::now_utc();

    assert_eq!(cleaner.drain(now).await, tally(1, 2));
    assert_eq!(env.blobs.delete_calls(), 1);
    assert!(env.due(now).await.is_empty());

    let later = now + Duration::seconds(61);
    let mut attempts: Vec<i32> = env.due(later).await.iter().map(|t| t.attempts).collect();
    attempts.sort_unstable();
    assert_eq!(attempts, [0, 1], "only the call that was made counts");

    env.blobs.heal();
    assert_eq!(cleaner.drain(later).await, tally(2, 0));
    assert!(!env.blob_exists(v.file_id, v.bound).await);
    assert!(!env.blob_exists(v.file_id, v.other).await);
    assert_eq!(env.queued().await, 0);
}

/// The deleting call waits for a hung backend once, not once per version, and leaves the tasks due.
#[tokio::test]
async fn immediate_attempt_gives_up_on_a_hung_backend() {
    let env = Env::new().await;
    let v = env.two_versions().await;
    for version_id in [v.bound, v.other] {
        env.blobs.hang_delete(&backend_path(v.file_id, version_id));
    }
    env.delete_file_and_crash(v.file_id).await;
    let now = OffsetDateTime::now_utc();
    let tasks = env.due(now).await;
    assert_eq!(tasks.len(), 2);

    env.impatient_cleaner().attempt_now(&tasks).await;

    assert_eq!(env.blobs.delete_calls(), 1);
    assert_eq!(env.due(now).await, tasks);
}

/// The background loop goes on after a delete that hung: a blob queued later is deleted by a later
/// tick.
#[tokio::test]
async fn background_loop_continues_after_a_hung_delete() {
    let env = Env::new().await;
    let hung = common::bound_file(&env.s.svc, &env.s.dp, &env.ctx, b"text").await;
    let later = common::bound_file(&env.s.svc, &env.s.dp, &env.ctx, b"text").await;
    env.blobs
        .hang_delete(&backend_path(hung.file_id, hung.version_id));
    env.delete_file_and_crash(hung.file_id).await;

    let cancel = CancellationToken::new();
    let running = tokio::spawn({
        let (cleaner, cancel) = (env.impatient_cleaner(), cancel.clone());
        async move { cleaner.run(StdDuration::from_millis(20), cancel).await }
    });
    let far = OffsetDateTime::now_utc() + Duration::days(1);
    let poll = StdDuration::from_millis(5);
    tokio::time::timeout(StdDuration::from_secs(20), async {
        while env.due(far).await[0].attempts == 0 {
            tokio::time::sleep(poll).await;
        }
        env.delete_file_and_crash(later.file_id).await;
        while env.due(far).await.len() > 1 {
            tokio::time::sleep(poll).await;
        }
    })
    .await
    .expect("the hung delete is given up and the later task is finished");

    assert!(!env.blob_exists(later.file_id, later.version_id).await);
    assert!(env.blob_exists(hung.file_id, hung.version_id).await);
    cancel.cancel();
    running.await.unwrap();
}

/// The queue row of a deleted blob cannot be removed: the drain stops, keeps every task, and the
/// next one finishes them.
#[tokio::test]
async fn drain_resumes_after_a_store_error() {
    let env = Env::new().await;
    let v = env.two_versions().await;
    env.delete_file_and_crash(v.file_id).await;
    common::raw_exec(
        &env.s.dsn,
        "CREATE TRIGGER keep_tasks BEFORE DELETE ON blob_cleanup_queue \
         BEGIN SELECT RAISE(ABORT, 'injected'); END",
    )
    .await;
    let cleaner = env.s.svc.blob_cleaner();
    let now = OffsetDateTime::now_utc();

    assert_eq!(cleaner.drain(now).await, tally(0, 0));
    assert_eq!(env.blobs.delete_calls(), 1);
    assert_eq!(env.due(now).await.len(), 2);

    common::raw_exec(&env.s.dsn, "DROP TRIGGER keep_tasks").await;
    assert_eq!(cleaner.drain(now).await, tally(2, 0));
    assert_eq!(env.queued().await, 0);
}

/// Rejected deletes record no cleanup task: the blobs are still in use.
#[tokio::test]
async fn rejected_deletes_queue_nothing() {
    let env = Env::new().await;
    let v = env.two_versions().await;

    let err = env.delete_file(v.file_id, "\"stale\"").await.unwrap_err();
    assert!(
        matches!(err, DomainError::PreconditionFailed { .. }),
        "got {err:?}"
    );
    let err = env
        .s
        .svc
        .delete_version(&env.ctx, v.file_id, v.bound)
        .await
        .unwrap_err();
    assert!(matches!(err, DomainError::Conflict { .. }), "got {err:?}");

    assert_eq!(env.queued().await, 0);
    assert!(env.blob_exists(v.file_id, v.bound).await);
    assert!(env.blob_exists(v.file_id, v.other).await);
}
