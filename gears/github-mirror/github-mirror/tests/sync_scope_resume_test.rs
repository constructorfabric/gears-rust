#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;

use github_mirror::domain::ports::github::ForceMode;
use github_mirror::domain::repo::{
    ActiveSyncRepository, RepoRunStatus, RepoSyncStatusRecord, RepoSyncStatusRepository,
};
use github_mirror::domain::scope::{ScopeConfig, SyncScope};
use github_mirror::infra::storage::sea_orm_repo::{
    SeaOrmActiveSyncRepository, SeaOrmRepoSyncStatusRepository,
};
use toolkit_db::{Db, DbError, legacy::DBProvider};
use toolkit_security::AccessScope;
use uuid::Uuid;

const OWNER: &str = "rust-lang";
const NAME: &str = "rust";
const SLUG: &str = "rust-lang/rust";

fn narrow_scope() -> ScopeConfig {
    ScopeConfig {
        objects: SyncScope {
            issues: false,
            releases: false,
            ..SyncScope::default()
        },
        ..ScopeConfig::default()
    }
}

fn statuses(db: &Db) -> SeaOrmRepoSyncStatusRepository {
    SeaOrmRepoSyncStatusRepository::new(Arc::new(DBProvider::<DbError>::new(db.clone())))
}

async fn queued_scope(db: &Db, scope: &AccessScope) -> ScopeConfig {
    SeaOrmActiveSyncRepository::new(Arc::new(DBProvider::<DbError>::new(db.clone())))
        .find(scope, SLUG)
        .await
        .unwrap()
        .expect("the resume must have queued a sync")
        .scope
}

#[tokio::test]
async fn a_run_status_keeps_the_scope_it_was_written_with() {
    let db = common::inmem_db().await;
    let tenant = Uuid::new_v4();
    let scope = AccessScope::for_tenant(tenant);
    let repository = statuses(&db);

    repository
        .upsert(
            &scope,
            tenant,
            RepoSyncStatusRecord {
                repo_full_name: SLUG.to_owned(),
                repo_id: None,
                status: RepoRunStatus::InProgress,
                last_session_id: Some(Uuid::new_v4()),
                last_synced_at: None,
                credential_key: None,
                credential_key_pending: None,
                scope: Some(narrow_scope()),
            },
        )
        .await
        .unwrap();

    let stored = repository.find(&scope, SLUG).await.unwrap().unwrap();
    assert_eq!(stored.scope, Some(narrow_scope()));
}

#[tokio::test]
async fn a_resume_queues_the_scope_the_interrupted_sync_used() {
    let db = common::inmem_db().await;
    let service = common::service_over(db.clone(), "http://unused");
    let mut pump = common::SyncPump::take(&service).await;
    let tenant = Uuid::new_v4();
    let ctx = common::caller_in(tenant);

    service
        .enqueue_sync(
            &ctx,
            OWNER,
            NAME,
            Some(narrow_scope()),
            ForceMode::None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(pump.interrupt(&service).await, 1);

    let resumed = service
        .resume_incomplete_syncs(&ctx, None, ForceMode::None)
        .await
        .unwrap();
    assert_eq!(resumed.session_ids.len(), 1);

    assert_eq!(
        queued_scope(&db, &AccessScope::for_tenant(tenant)).await,
        narrow_scope()
    );
}

#[tokio::test]
async fn a_resume_without_a_stored_scope_queues_the_configured_one() {
    let db = common::inmem_db().await;
    let service = common::service_over(db.clone(), "http://unused");
    let mut pump = common::SyncPump::take(&service).await;
    let tenant = Uuid::new_v4();
    let ctx = common::caller_in(tenant);
    let scope = AccessScope::for_tenant(tenant);

    service
        .enqueue_sync(
            &ctx,
            OWNER,
            NAME,
            Some(narrow_scope()),
            ForceMode::None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(pump.interrupt(&service).await, 1);

    let repository = statuses(&db);
    let mut status = repository.find(&scope, SLUG).await.unwrap().unwrap();
    status.scope = None;
    repository.upsert(&scope, tenant, status).await.unwrap();

    let resumed = service
        .resume_incomplete_syncs(&ctx, None, ForceMode::None)
        .await
        .unwrap();
    assert_eq!(resumed.session_ids.len(), 1);

    assert_eq!(queued_scope(&db, &scope).await, ScopeConfig::default());
}

#[tokio::test]
async fn an_unreadable_stored_scope_reads_as_none() {
    use github_mirror::infra::storage::entity::repo_sync_status;
    use sea_orm::sea_query::Expr;
    use sea_orm::{ColumnTrait, EntityTrait};
    use toolkit_db::secure::SecureUpdateExt;

    let db = common::inmem_db().await;
    let tenant = Uuid::new_v4();
    let scope = AccessScope::for_tenant(tenant);
    let repository = statuses(&db);
    repository
        .upsert(
            &scope,
            tenant,
            RepoSyncStatusRecord {
                repo_full_name: SLUG.to_owned(),
                repo_id: None,
                status: RepoRunStatus::InProgress,
                last_session_id: Some(Uuid::new_v4()),
                last_synced_at: None,
                credential_key: None,
                credential_key_pending: None,
                scope: Some(narrow_scope()),
            },
        )
        .await
        .unwrap();

    let conn = db.conn().unwrap();
    repo_sync_status::Entity::update_many()
        .secure()
        .scope_with(&scope)
        .filter(sea_orm::Condition::all().add(repo_sync_status::Column::RepoFullName.eq(SLUG)))
        .col_expr(
            repo_sync_status::Column::ScopeJson,
            Expr::value(r#"{"objects":"renamed"}"#),
        )
        .exec(&conn)
        .await
        .unwrap();

    let stored = repository.find(&scope, SLUG).await.unwrap().unwrap();
    assert_eq!(stored.scope, None);
    assert_eq!(stored.status, RepoRunStatus::InProgress);
}
