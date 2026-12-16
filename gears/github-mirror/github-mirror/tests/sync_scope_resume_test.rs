#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;

use github_mirror::domain::ports::github::ForceMode;
use github_mirror::domain::repo::{
    ActiveSyncRepository, SessionStatus, SyncSessionRecord, SyncSessionRepository,
};
use github_mirror::domain::scope::{ScopeConfig, SyncScope};
use github_mirror::infra::storage::entity::sync_sessions;
use github_mirror::infra::storage::sea_orm_repo::{
    SeaOrmActiveSyncRepository, SeaOrmSyncSessionRepository,
};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait};
use toolkit_db::secure::SecureUpdateExt;
use toolkit_db::{DBProvider, Db, DbError};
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

fn sessions(db: &Db) -> SeaOrmSyncSessionRepository {
    SeaOrmSyncSessionRepository::new(Arc::new(DBProvider::<DbError>::new(db.clone())))
}

fn session_with(id: Uuid, scope: Option<ScopeConfig>) -> SyncSessionRecord {
    SyncSessionRecord {
        id,
        repo_full_name: SLUG.to_owned(),
        repo_id: None,
        status: SessionStatus::Interrupted,
        progress_percent: 0,
        error: None,
        summary_json: None,
        telemetry_json: None,
        created_at: "2026-12-15T00:00:00Z".to_owned(),
        started_at: None,
        ended_at: None,
        updated_at: None,
        scope,
        since: None,
        credential_key: None,
        credential_key_is_candidate: false,
    }
}

async fn write_scope_json(db: &Db, scope: &AccessScope, id: Uuid, raw: Option<&str>) {
    let conn = db.conn().unwrap();
    sync_sessions::Entity::update_many()
        .secure()
        .scope_with(scope)
        .filter(sea_orm::Condition::all().add(sync_sessions::Column::Id.eq(id)))
        .col_expr(
            sync_sessions::Column::ScopeJson,
            Expr::value(raw.map(ToOwned::to_owned)),
        )
        .exec(&conn)
        .await
        .unwrap();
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
async fn a_session_keeps_the_scope_it_was_written_with() {
    let db = common::inmem_db().await;
    let tenant = Uuid::new_v4();
    let scope = AccessScope::for_tenant(tenant);
    let id = Uuid::new_v4();

    sessions(&db)
        .upsert(&scope, tenant, session_with(id, Some(narrow_scope())))
        .await
        .unwrap();

    let stored = sessions(&db).find_by_id(&scope, id).await.unwrap().unwrap();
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

    let queued = service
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
    write_scope_json(&db, &scope, queued.session_id, None).await;

    let resumed = service
        .resume_incomplete_syncs(&ctx, None, ForceMode::None)
        .await
        .unwrap();
    assert_eq!(resumed.session_ids.len(), 1);

    assert_eq!(queued_scope(&db, &scope).await, ScopeConfig::default());
}

#[tokio::test]
async fn an_unreadable_stored_scope_reads_as_none() {
    let db = common::inmem_db().await;
    let tenant = Uuid::new_v4();
    let scope = AccessScope::for_tenant(tenant);
    let id = Uuid::new_v4();
    sessions(&db)
        .upsert(&scope, tenant, session_with(id, Some(narrow_scope())))
        .await
        .unwrap();

    write_scope_json(&db, &scope, id, Some(r#"{"objects":"renamed"}"#)).await;

    let stored = sessions(&db).find_by_id(&scope, id).await.unwrap().unwrap();
    assert_eq!(stored.scope, None);
    assert_eq!(stored.status, SessionStatus::Interrupted);
}
