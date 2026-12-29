#![cfg(feature = "integration")]
//! Deletes against concurrent writers on a real `PostgreSQL`, and the blob cleanup queue there.
//!
//! `SQLite` has one writer and renders no `FOR UPDATE`, so `delete_test.rs` can only commit the
//! other change before the delete transaction starts. Here the other transaction is still open
//! when the delete reaches the row, and commits once the delete waits for its lock.
//!
//! Docker required: without it the tests skip, unless `FILE_STORAGE_PG_REQUIRE_DOCKER=1` turns
//! the skip into a failure, as CI sets it. Run with
//! `make test-integration LANE=file-storage-pg`.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::future::Future;
use std::sync::Arc;
use std::time::Duration as StdDuration;

use sea_orm::{ConnectionTrait, Database, DatabaseConnection, Statement, TransactionTrait};
use sea_orm_migration::MigratorTrait;
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, ImageExt};
use testcontainers_modules::postgres::Postgres;
use time::{Duration, OffsetDateTime};
use toolkit_db::migration_runner::run_migrations_for_testing;
use toolkit_db::{ConnectOpts, DBProvider, connect_db};
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

use file_storage::domain::blob_cleanup::BlobCleanupTally;
use file_storage::domain::error::DomainError;
use file_storage::domain::etag::content_etag;
use file_storage::infra::backend::{InMemoryBackend, StorageBackend};
use file_storage::infra::storage::migrations::Migrator;

mod common;
use common::{
    CountingBackend, Stack, StackBuilder, backend_path, content_id_of, ctx, raw_count, raw_exec,
};

const QUEUE: &str = "blob_cleanup_queue";

/// An empty `PostgreSQL` database; the container goes when this does.
struct Pg {
    _container: ContainerAsync<Postgres>,
    dsn: String,
}

impl Pg {
    /// `None` without Docker, unless `FILE_STORAGE_PG_REQUIRE_DOCKER` forbids the skip.
    async fn start() -> Option<Self> {
        let request = test_containers::postgres()
            .with_env_var("POSTGRES_PASSWORD", "pass")
            .with_env_var("POSTGRES_USER", "user")
            .with_env_var("POSTGRES_DB", "app");
        let container = match request.start().await {
            Ok(container) => container,
            Err(e) => {
                let required = std::env::var_os("FILE_STORAGE_PG_REQUIRE_DOCKER")
                    .is_some_and(|v| v != "0" && !v.is_empty());
                assert!(!required, "Docker is required: {e}");
                eprintln!("skipping -- file-storage PostgreSQL tests: {e}");
                return None;
            }
        };
        let port = container.get_host_port_ipv4(5432).await.unwrap();
        Some(Self {
            _container: container,
            dsn: format!("postgres://user:pass@127.0.0.1:{port}/app"),
        })
    }
}

/// The services over a migrated `PostgreSQL`, and a plain connection for the other transaction.
struct Env {
    pg: Pg,
    s: Stack,
    ctx: SecurityContext,
    blobs: Arc<CountingBackend>,
    conn: DatabaseConnection,
}

impl Env {
    async fn start() -> Option<Self> {
        let pg = Pg::start().await?;
        let opts = ConnectOpts {
            max_conns: Some(5),
            ..Default::default()
        };
        let db = connect_db(&pg.dsn, opts).await.unwrap();
        run_migrations_for_testing(&db, Migrator::migrations())
            .await
            .unwrap();
        let blobs = CountingBackend::new(Arc::new(InMemoryBackend::new("mem")));
        let s = StackBuilder::new("pg")
            .db(Arc::new(DBProvider::new(db)), &pg.dsn)
            .backends(vec![Arc::clone(&blobs) as Arc<dyn StorageBackend>], "mem")
            .build()
            .await;
        let conn = Database::connect(&pg.dsn).await.unwrap();
        Some(Self {
            pg,
            s,
            ctx: ctx(Uuid::now_v7()),
            blobs,
            conn,
        })
    }

    /// Runs `other` in a transaction that stays open until `call` waits for one of its locks, then
    /// commits it and returns what `call` came to.
    async fn while_open<T: Send + 'static>(
        &self,
        other: &[String],
        call: impl Future<Output = T> + Send + 'static,
    ) -> T {
        let tx = self.conn.begin().await.unwrap();
        for sql in other {
            let done = tx.execute_unprepared(sql).await.unwrap();
            assert!(done.rows_affected() > 0, "`{sql}` changed nothing");
        }

        let call = tokio::spawn(call);
        tokio::time::timeout(StdDuration::from_secs(30), async {
            while !self.someone_waits_for_a_lock().await {
                assert!(!call.is_finished(), "the call did not wait for the lock");
                tokio::time::sleep(StdDuration::from_millis(10)).await;
            }
        })
        .await
        .expect("the call reaches the lock");

        tx.commit().await.unwrap();
        call.await.unwrap()
    }

    async fn someone_waits_for_a_lock(&self) -> bool {
        let waiting = Statement::from_string(
            self.conn.get_database_backend(),
            "SELECT 1 FROM pg_stat_activity \
             WHERE datname = current_database() AND wait_event_type = 'Lock'",
        );
        self.conn.query_one_raw(waiting).await.unwrap().is_some()
    }

    async fn bound_file(&self) -> (Uuid, Uuid) {
        let t = common::bound_file(&self.s.svc, &self.s.dp, &self.ctx, b"text").await;
        (t.file_id, t.version_id)
    }

    async fn queued(&self) -> i64 {
        raw_count(&self.pg.dsn, QUEUE).await
    }

    async fn file_exists(&self, file_id: Uuid) -> bool {
        self.s
            .store
            .get_file(&AccessScope::allow_all(), file_id)
            .await
            .unwrap()
            .is_some()
    }

    /// The `delete_file` audit details and the `file.deleted` event payloads of a file.
    async fn deletions(&self, file_id: Uuid) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
        let audit = self.s.store.list_audit(file_id).await.unwrap();
        let events = self.s.store.list_file_events(file_id).await.unwrap();
        (
            audit
                .into_iter()
                .filter(|row| row.operation == "delete_file")
                .map(|row| row.detail)
                .collect(),
            events
                .into_iter()
                .filter(|event| event.event_type == "file.deleted")
                .map(|event| event.payload)
                .collect(),
        )
    }
}

/// Adds version `new` to a file as a copy of its version `from`, not current.
fn add_version(file_id: Uuid, from: Uuid, new: Uuid) -> String {
    format!(
        "INSERT INTO file_versions (file_id, version_id, mime_type, size, hash_algorithm, \
             hash_value, hash_mode, part_count, status, is_current, backend_id, backend_path, \
             created_at, bound_on_finalize) \
         SELECT file_id, '{new}', mime_type, size, hash_algorithm, hash_value, hash_mode, \
             part_count, status, false, backend_id, '{}', created_at, bound_on_finalize \
         FROM file_versions WHERE file_id = '{file_id}' AND version_id = '{from}'",
        backend_path(file_id, new)
    )
}

/// A bind that commits while the delete waits for the file's row: the exact `If-Match` is checked
/// against the content bound by then, and nothing is deleted or recorded.
#[tokio::test]
async fn exact_if_match_sees_a_bind_that_commits_while_the_delete_waits() {
    let Some(env) = Env::start().await else {
        return;
    };
    let (file_id, bound) = env.bound_file().await;
    let other = Uuid::now_v7();
    raw_exec(&env.pg.dsn, &add_version(file_id, bound, other)).await;

    let bind_other = [
        format!("UPDATE file_versions SET is_current = false WHERE version_id = '{bound}'"),
        format!("UPDATE file_versions SET is_current = true WHERE version_id = '{other}'"),
        format!("UPDATE files SET content_id = '{other}' WHERE file_id = '{file_id}'"),
    ];
    let (svc, ctx) = (Arc::clone(&env.s.svc), env.ctx.clone());
    let etag = content_etag(file_id, bound);
    let result = env
        .while_open(&bind_other, async move {
            svc.delete_file(&ctx, file_id, Some(&etag)).await
        })
        .await;

    assert!(
        matches!(result, Err(DomainError::PreconditionFailed { .. })),
        "got {result:?}"
    );
    assert_eq!(content_id_of(&env.s.store, file_id).await, Some(other));
    assert_eq!(env.s.store.list_versions(file_id).await.unwrap().len(), 2);
    assert_eq!(env.queued().await, 0);
    assert_eq!(env.deletions(file_id).await, (vec![], vec![]));
}

/// A version whose insert commits while the whole-file delete waits is deleted with the file,
/// blob included.
#[tokio::test]
async fn whole_file_delete_covers_a_version_that_commits_while_it_waits() {
    let Some(env) = Env::start().await else {
        return;
    };
    let (file_id, bound) = env.bound_file().await;
    let added = Uuid::now_v7();
    let blob = backend_path(file_id, added);
    env.blobs.put(&blob, "text".into()).await.unwrap();

    let (svc, ctx) = (Arc::clone(&env.s.svc), env.ctx.clone());
    env.while_open(&[add_version(file_id, bound, added)], async move {
        svc.delete_file(&ctx, file_id, Some("*")).await
    })
    .await
    .unwrap();

    assert!(!env.file_exists(file_id).await);
    assert!(!env.blobs.exists(&blob).await.unwrap());
    let expected = vec![serde_json::json!({ "version_count": 2 })];
    assert_eq!(env.deletions(file_id).await, (expected.clone(), expected));
    assert_eq!(env.queued().await, 0);
}

/// A version whose insert commits while the delete of the file's only version waits keeps the
/// file.
#[tokio::test]
async fn version_delete_keeps_the_file_when_a_version_commits_while_it_waits() {
    let Some(env) = Env::start().await else {
        return;
    };
    let ticket = env
        .s
        .svc
        .create_file(&env.ctx, common::new_file("doc.bin"), None, false)
        .await
        .unwrap();
    let (file_id, only) = (ticket.file_id, ticket.version_id);
    let added = Uuid::now_v7();

    let (svc, ctx) = (Arc::clone(&env.s.svc), env.ctx.clone());
    env.while_open(&[add_version(file_id, only, added)], async move {
        svc.delete_version(&ctx, file_id, only).await
    })
    .await
    .unwrap();

    assert!(env.file_exists(file_id).await);
    let left = env.s.store.list_versions(file_id).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].version_id, added);
    assert_eq!(env.deletions(file_id).await, (vec![], vec![]));
}

/// A new version whose insert waits for a delete of its file is refused, so no upload URL is
/// issued for a location that no row or cleanup task knows.
#[tokio::test]
async fn version_insert_fails_when_the_file_delete_it_waits_for_commits() {
    let Some(env) = Env::start().await else {
        return;
    };
    let (file_id, _) = env.bound_file().await;

    let delete = format!("DELETE FROM files WHERE file_id = '{file_id}'");
    let (svc, ctx) = (Arc::clone(&env.s.svc), env.ctx.clone());
    let result = env
        .while_open(&[delete], async move {
            svc.presign_version(&ctx, file_id, None).await.map(drop)
        })
        .await;

    assert!(result.is_err());
    assert!(!env.file_exists(file_id).await);
    assert!(env.s.store.list_versions(file_id).await.unwrap().is_empty());
}

/// The queue's statements on `PostgreSQL`: enqueue, postpone after a failure, delete when done.
#[tokio::test]
async fn queue_keeps_a_failed_blob_delete_until_it_succeeds() {
    let Some(env) = Env::start().await else {
        return;
    };
    let (file_id, version_id) = env.bound_file().await;
    let blob = backend_path(file_id, version_id);
    env.blobs.fail_delete(&blob);
    env.s
        .svc
        .delete_file(&env.ctx, file_id, Some("*"))
        .await
        .unwrap();
    assert_eq!(env.queued().await, 1);

    let cleaner = env.s.svc.blob_cleaner();
    let tally = |deleted, deferred| BlobCleanupTally { deleted, deferred };
    let now = OffsetDateTime::now_utc();
    assert_eq!(cleaner.drain(now).await, tally(0, 1));
    env.blobs.heal();
    assert_eq!(cleaner.drain(now).await, tally(0, 0), "not due yet");
    let later = now + Duration::seconds(61);
    assert_eq!(cleaner.drain(later).await, tally(1, 0));
    assert!(!env.blobs.exists(&blob).await.unwrap());
    assert_eq!(env.queued().await, 0);
}

/// The queue migration can be rolled back and applied again.
#[tokio::test]
async fn queue_migration_goes_down_and_up() {
    let Some(pg) = Pg::start().await else {
        return;
    };
    let conn = Database::connect(&pg.dsn).await.unwrap();
    let exists = async || {
        let table = Statement::from_string(
            conn.get_database_backend(),
            format!("SELECT 1 FROM information_schema.tables WHERE table_name = '{QUEUE}'"),
        );
        conn.query_one_raw(table).await.unwrap().is_some()
    };

    Migrator::up(&conn, None).await.unwrap();
    assert!(exists().await);
    Migrator::down(&conn, Some(1)).await.unwrap();
    assert!(!exists().await);
    Migrator::up(&conn, None).await.unwrap();
    assert_eq!(raw_count(&pg.dsn, QUEUE).await, 0);
}
