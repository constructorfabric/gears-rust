use toolkit::DatabaseCapability;
use toolkit_utils::SecretString;

use crate::config::S3BackendConfig;

use super::*;

#[test]
fn gear_hands_the_runtime_distinct_migrations() {
    let migrations = FileStorageGear::default().migrations();
    let names: std::collections::HashSet<String> =
        migrations.iter().map(|m| m.name().to_owned()).collect();
    assert!(!names.is_empty(), "the gear must provide its migrations");
    assert_eq!(
        names.len(),
        migrations.len(),
        "migration names must be unique"
    );
}

/// The lifecycle entry becomes ready, deletes at once the blobs that an earlier process left
/// queued, and returns when it is cancelled.
#[tokio::test]
async fn serve_finishes_queued_blob_deletes_at_start_and_stops_on_cancel() {
    use crate::domain::audit::{AuditEntry, AuditOperation, FileEvent};
    use crate::domain::authz::TenantOnlyAuthorizer;
    use crate::domain::blob_cleanup::DeleteFileGuard;
    use file_storage_sdk::{NewFile, OwnerKind};
    use sea_orm_migration::MigratorTrait;
    use toolkit_db::migration_runner::run_migrations_for_testing;
    use toolkit_db::{ConnectOpts, connect_db};
    use toolkit_security::{AccessScope, SecurityContext};
    use uuid::Uuid;

    let dir = tempfile::tempdir().expect("temp dir");
    let dsn = format!(
        "{}?mode=rwc",
        toolkit_db::sqlite_file_dsn(&dir.path().join("fs.db")).expect("UTF-8 path")
    );
    let opts = ConnectOpts {
        max_conns: Some(1),
        ..Default::default()
    };
    let db = connect_db(&dsn, opts).await.expect("connect sqlite");
    run_migrations_for_testing(&db, crate::Migrator::migrations())
        .await
        .expect("migrations");
    let store = Store::new(Arc::new(DBProvider::new(db)));

    let backend: Arc<dyn StorageBackend> = Arc::new(InMemoryBackend::new("mem"));
    let service = Arc::new(FileService::new(
        store.clone(),
        BackendRegistry::new(vec![Arc::clone(&backend)], "mem").expect("registry"),
        Arc::new(Issuer::generate(3600).expect("issuer")),
        Arc::new(TenantOnlyAuthorizer),
        ServiceConfig {
            default_url_ttl_secs: 3600,
            sidecar_base_url: "http://sidecar.test".to_owned(),
            default_page_size: 50,
            max_page_size: 1000,
            idempotency_ttl_secs: 86400,
        },
        None,
        None,
    ));

    // A delete that committed without its blob delete.
    let (tenant_id, owner_id) = (Uuid::now_v7(), Uuid::now_v7());
    let ctx = SecurityContext::builder()
        .subject_id(owner_id)
        .subject_tenant_id(tenant_id)
        .build()
        .expect("ctx");
    let new = NewFile {
        owner_kind: OwnerKind::User,
        owner_id,
        name: "doc.bin".to_owned(),
        gts_file_type: toolkit_gts::gts_id!("cf.fstorage.file.type.v1~x.test.file.type.v1~")
            .to_owned(),
        mime_type: "text/plain".to_owned(),
        custom_metadata: vec![],
    };
    let ticket = service
        .create_file(&ctx, new, None, false)
        .await
        .expect("create file");
    let file_id = ticket.file_id;
    let path = crate::domain::storage_layout::backend_path(file_id, ticket.version_id);
    backend
        .put(&path, bytes::Bytes::from_static(b"text"))
        .await
        .expect("put blob");
    let detail = serde_json::json!({});
    let audit = AuditEntry::success(
        tenant_id,
        "user",
        owner_id,
        Some(file_id),
        AuditOperation::DeleteFile,
        detail.clone(),
    );
    let event = FileEvent {
        tenant_id,
        owner_id,
        file_id,
        event_type: "file.deleted".to_owned(),
        payload: detail,
    };
    store
        .delete_file_collecting_versions(
            &AccessScope::allow_all(),
            file_id,
            DeleteFileGuard::Unconditional,
            audit,
            event,
        )
        .await
        .expect("delete file");
    assert!(backend.exists(&path).await.expect("exists"));

    let gear = Arc::new(FileStorageGear::default());
    assert!(gear.service.set(service).is_ok());
    let cancel = CancellationToken::new();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let serving = tokio::spawn(gear.serve(cancel.clone(), ReadySignal::from_sender(ready_tx)));
    ready_rx.await.expect("ready");

    tokio::time::timeout(std::time::Duration::from_secs(20), async {
        let far = time::OffsetDateTime::now_utc() + time::Duration::days(1);
        while !store
            .list_due_blob_cleanup(far, 1)
            .await
            .expect("queue")
            .is_empty()
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the queue is drained at start, not after a full period");
    assert!(!backend.exists(&path).await.expect("exists"));

    cancel.cancel();
    tokio::time::timeout(std::time::Duration::from_secs(20), serving)
        .await
        .expect("serve returns on cancel")
        .expect("join")
        .expect("serve");
}

fn registry_ids(cfg: &FileStorageConfig) -> Vec<String> {
    let registry = build_backend_registry(cfg).expect("config must build a valid registry");
    registry.list().into_iter().map(|(id, _)| id).collect()
}

#[test]
fn gear_in_memory_backend_is_opt_in() {
    // The non-durable `memory` backend is registered only on explicit opt-in.
    for (enabled, expected) in [(false, false), (true, true)] {
        let cfg = FileStorageConfig {
            enable_in_memory_backend: enabled,
            ..FileStorageConfig::default()
        };
        assert_eq!(
            registry_ids(&cfg).iter().any(|id| id == "memory"),
            expected,
            "enable_in_memory_backend={enabled}"
        );
    }
}

#[test]
fn gear_registry_includes_configured_s3_backends_and_resolves_the_default() {
    // Construction performs no I/O, so an unreachable endpoint is fine here.
    // `None` keeps routing new uploads to `local-fs`; naming a configured S3 backend selects it.
    for (default_backend_id, expected) in [(None, "local-fs"), (Some("s3-primary"), "s3-primary")] {
        let cfg = FileStorageConfig {
            s3_backends: vec![S3BackendConfig {
                id: "s3-primary".to_owned(),
                endpoint: Some("http://127.0.0.1:0".to_owned()),
                region: "us-east-1".to_owned(),
                bucket: "test-bucket".to_owned(),
                access_key_id: Some("test-access-key".to_owned()),
                secret_access_key: Some(SecretString::new("test-secret-key")),
                path_style: true,
            }],
            default_backend_id: default_backend_id.map(str::to_owned),
            ..FileStorageConfig::default()
        };
        let registry = build_backend_registry(&cfg).expect("must build a valid registry");
        assert_eq!(registry.default_id(), expected);
        assert_eq!(registry.default_backend().id(), expected);
        let (_, caps) = registry
            .list()
            .into_iter()
            .find(|(id, _)| id == "s3-primary")
            .expect("s3-primary must be present in the registry");
        assert!(
            caps.multipart_native,
            "S3Backend must advertise multipart_native"
        );
    }
}

#[test]
fn gear_default_backend_id_unknown_id_fails_fast() {
    // An unknown `default_backend_id` is an init-time `Err`, not a panic.
    let cfg = FileStorageConfig {
        default_backend_id: Some("does-not-exist".to_owned()),
        ..FileStorageConfig::default()
    };

    let Err(err) = build_backend_registry(&cfg) else {
        panic!("an unknown default_backend_id must fail registry construction");
    };
    assert!(
        err.to_string().contains("does-not-exist"),
        "error must name the offending backend id: {err}"
    );
}
