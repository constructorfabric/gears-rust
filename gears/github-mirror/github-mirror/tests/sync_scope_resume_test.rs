#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;

use async_trait::async_trait;
use authz_resolver_sdk::{
    AuthZResolverApi, PolicyEnforcer,
    constraints::{InPredicate, Predicate},
    models::{EvaluationRequest, EvaluationResponse, EvaluationResponseContext},
};
use github_mirror::domain::error::DomainError;
use github_mirror::domain::ports::credentials::GithubCredentials;
use github_mirror::domain::ports::github::{ForceMode, GithubPort};
use github_mirror::domain::repo::{
    ActiveSyncRecord, ActiveSyncRepository, RepoRunStatus, SessionStatus, SyncSessionRecord,
    SyncSessionRepository,
};
use github_mirror::domain::scope::{ScopeConfig, SyncScope};
use github_mirror::domain::service::{RepoSyncStatusView, Service, SyncRequest};
use github_mirror::infra::storage::entity::sync_sessions;
use github_mirror::infra::storage::sea_orm_repo::{
    SeaOrmActiveSyncRepository, SeaOrmSyncSessionRepository,
};
use sea_orm::sea_query::Expr;
use sea_orm::{ColumnTrait, EntityTrait};
use toolkit::api::canonical_prelude::CanonicalError;
use toolkit_db::secure::SecureUpdateExt;
use toolkit_db::{DBProvider, Db, DbError};
use toolkit_odata::ODataQuery;
use toolkit_security::{AccessScope, PlatformSecurityContext, SecurityContext, pep_properties};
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

async fn queued_sync(db: &Db, scope: &AccessScope) -> ActiveSyncRecord {
    SeaOrmActiveSyncRepository::new(Arc::new(DBProvider::<DbError>::new(db.clone())))
        .find(scope, SLUG)
        .await
        .unwrap()
        .expect("the resume must have queued a sync")
}

async fn queued_scope(db: &Db, scope: &AccessScope) -> ScopeConfig {
    queued_sync(db, scope).await.scope
}

struct AnyKey;

#[async_trait]
impl GithubCredentials for AnyKey {
    async fn client_for(
        &self,
        _ctx: &SecurityContext,
        _key: &str,
    ) -> Result<Arc<dyn GithubPort>, DomainError> {
        Ok(Arc::new(common::FakeGithub { result: None }))
    }
}

fn service_taking_any_key(db: Db) -> Arc<Service> {
    Arc::new(
        common::build_service(
            db,
            "http://unused",
            Arc::new(common::FakeGithub { result: None }),
            common::enforcer(),
            std::time::Duration::from_mins(5),
        )
        .with_credentials(Arc::new(AnyKey)),
    )
}

async fn fill_the_queue(service: &Service, ctx: &SecurityContext) {
    for i in 0..1_000 {
        match service
            .enqueue_sync(
                ctx,
                "tokio-rs",
                &format!("repo-{i}"),
                None,
                ForceMode::None,
                None,
            )
            .await
        {
            Ok(_) => {}
            Err(DomainError::Unavailable { .. }) => return,
            Err(e) => panic!("filling the queue failed: {e:?}"),
        }
    }
    panic!("the sync queue never filled up");
}

struct RunStatusPolicy {
    listable: Option<&'static str>,
}

#[async_trait]
impl AuthZResolverApi for RunStatusPolicy {
    async fn evaluate(
        &self,
        ctx: PlatformSecurityContext,
        request: EvaluationRequest,
    ) -> Result<EvaluationResponse, CanonicalError> {
        let lists_run_status = request.resource.resource_type == "github_mirror.repo_sync_status"
            && request.action.name == "list";
        let mut response = common::MockAuthZResolver.evaluate(ctx, request).await?;
        if !lists_run_status {
            return Ok(response);
        }
        let Some(repository) = self.listable else {
            return Ok(EvaluationResponse {
                decision: false,
                context: EvaluationResponseContext::default(),
            });
        };
        for constraint in &mut response.context.constraints {
            constraint.predicates.push(Predicate::In(InPredicate::new(
                pep_properties::RESOURCE_ID,
                [repository],
            )));
        }
        Ok(response)
    }

    async fn evaluate_batch(
        &self,
        ctx: PlatformSecurityContext,
        req: authz_resolver_sdk::EvaluationBatchRequest,
    ) -> Result<authz_resolver_sdk::EvaluationBatchResponse, CanonicalError> {
        authz_resolver_sdk::test_support::evaluate_batch_sequentially(self, ctx, req).await
    }
}

fn service_under(db: Db, policy: RunStatusPolicy) -> Arc<Service> {
    common::service_with_enforcer(
        db,
        "http://unused",
        Arc::new(common::FakeGithub { result: None }),
        PolicyEnforcer::new(Arc::new(policy)),
    )
}

async fn interrupted_syncs(db: &Db, ctx: &SecurityContext, repositories: &[(&str, &str)]) {
    let service = common::service_over(db.clone(), "http://unused");
    let mut pump = common::SyncPump::take(&service).await;
    for (owner, name) in repositories {
        service
            .enqueue_sync(ctx, owner, name, None, ForceMode::None, None)
            .await
            .unwrap();
    }
    assert_eq!(pump.interrupt(&service).await, repositories.len());
}

async fn run_status(service: &Service, ctx: &SecurityContext) -> Option<RepoSyncStatusView> {
    service
        .list_repo_sync_status(ctx, &ODataQuery::default(), None)
        .await
        .unwrap()
        .items
        .into_iter()
        .find(|status| status.repo_full_name == SLUG)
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

#[tokio::test]
async fn a_request_the_full_queue_refuses_leaves_the_interrupted_sync_to_resume() {
    let db = common::inmem_db().await;
    let service = service_taking_any_key(db.clone());
    let mut pump = common::SyncPump::take(&service).await;
    let tenant = Uuid::new_v4();
    let ctx = common::caller_in(tenant);

    let interrupted = service
        .enqueue_sync_with(
            &ctx,
            OWNER,
            NAME,
            SyncRequest {
                scope: Some(narrow_scope()),
                credential: Some("first".to_owned()),
                ..SyncRequest::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(pump.interrupt(&service).await, 1);

    fill_the_queue(&service, &ctx).await;
    let refused = service
        .enqueue_sync_with(
            &ctx,
            OWNER,
            NAME,
            SyncRequest {
                credential: Some("second".to_owned()),
                ..SyncRequest::default()
            },
        )
        .await
        .expect_err("the full queue must refuse the request");
    assert!(
        matches!(refused, DomainError::Unavailable { .. }),
        "{refused:?}"
    );

    let status = run_status(&service, &ctx)
        .await
        .expect("the interrupted sync keeps its run status");
    assert_eq!(status.status, RepoRunStatus::InProgress);
    assert_eq!(status.last_session_id, Some(interrupted.session_id));

    pump.interrupt(&service).await;
    let resumed = service
        .resume_incomplete_syncs(&ctx, Some(SLUG), ForceMode::None)
        .await
        .unwrap();
    assert_eq!(resumed.session_ids.len(), 1);

    let queued = queued_sync(&db, &AccessScope::for_tenant(tenant)).await;
    assert_eq!(
        queued.scope,
        narrow_scope(),
        "the resume takes the interrupted sync's scope, not the refused request's"
    );
    assert_eq!(
        queued.credential_key.as_deref(),
        Some("first"),
        "the resume takes the interrupted sync's credential, not the refused request's"
    );
}

#[tokio::test]
async fn a_first_request_the_full_queue_refuses_leaves_no_run_status() {
    let service = service_taking_any_key(common::inmem_db().await);
    let _pump = common::SyncPump::take(&service).await;
    let ctx = common::caller_in(Uuid::new_v4());

    fill_the_queue(&service, &ctx).await;
    let refused = service
        .enqueue_sync(
            &ctx,
            OWNER,
            NAME,
            Some(narrow_scope()),
            ForceMode::None,
            None,
        )
        .await
        .expect_err("the full queue must refuse the request");
    assert!(
        matches!(refused, DomainError::Unavailable { .. }),
        "{refused:?}"
    );

    assert!(
        run_status(&service, &ctx).await.is_none(),
        "a repository whose only request was refused has no run status"
    );
    let resumed = service
        .resume_incomplete_syncs(&ctx, Some(SLUG), ForceMode::None)
        .await
        .unwrap();
    assert!(
        resumed.session_ids.is_empty(),
        "there is nothing to resume for a request that was never accepted"
    );
}

#[tokio::test]
async fn a_resume_keeps_the_since_the_interrupted_sync_started_with() {
    let db = common::inmem_db().await;
    let service = common::service_over(db.clone(), "http://unused");
    let mut pump = common::SyncPump::take(&service).await;
    let tenant = Uuid::new_v4();
    let ctx = common::caller_in(tenant);
    let since = common::instant("2026-06-01T00:00:00Z");

    service
        .enqueue_sync(&ctx, OWNER, NAME, None, ForceMode::None, Some(since))
        .await
        .unwrap();
    assert_eq!(pump.interrupt(&service).await, 1);

    let resumed = service
        .resume_incomplete_syncs(&ctx, None, ForceMode::None)
        .await
        .unwrap();
    assert_eq!(resumed.session_ids.len(), 1);

    assert_eq!(
        queued_sync(&db, &AccessScope::for_tenant(tenant))
            .await
            .since,
        Some(since)
    );
}

#[tokio::test]
async fn a_resume_without_the_run_status_list_permission_is_forbidden() {
    let db = common::inmem_db().await;
    let ctx = common::caller();
    interrupted_syncs(&db, &ctx, &[(OWNER, NAME)]).await;
    let service = service_under(db, RunStatusPolicy { listable: None });
    let _pump = common::SyncPump::take(&service).await;

    for only in [Some(SLUG), None] {
        let refused = service
            .resume_incomplete_syncs(&ctx, only, ForceMode::None)
            .await
            .map(|outcome| outcome.session_ids);
        assert!(
            matches!(refused, Err(DomainError::Forbidden(_))),
            "only={only:?}: {refused:?}"
        );
    }
}

#[tokio::test]
async fn a_run_status_policy_limited_to_one_repository_shows_and_resumes_only_it() {
    let db = common::inmem_db().await;
    let tenant = Uuid::new_v4();
    let ctx = common::caller_in(tenant);
    interrupted_syncs(&db, &ctx, &[(OWNER, NAME), ("tokio-rs", "bytes")]).await;
    let service = service_under(
        db.clone(),
        RunStatusPolicy {
            listable: Some(SLUG),
        },
    );
    let _pump = common::SyncPump::take(&service).await;

    let listed: Vec<String> = service
        .list_repo_sync_status(&ctx, &ODataQuery::default(), None)
        .await
        .unwrap()
        .items
        .into_iter()
        .map(|status| status.repo_full_name)
        .collect();
    assert_eq!(listed, [SLUG]);

    let hidden = service
        .resume_incomplete_syncs(&ctx, Some("tokio-rs/bytes"), ForceMode::None)
        .await
        .unwrap();
    assert!(
        hidden.session_ids.is_empty(),
        "a repository the policy does not name has nothing to resume"
    );

    let resumed = service
        .resume_incomplete_syncs(&ctx, None, ForceMode::None)
        .await
        .unwrap();
    assert_eq!(resumed.session_ids.len(), 1);
    assert_eq!(
        queued_sync(&db, &AccessScope::for_tenant(tenant))
            .await
            .session_id,
        resumed.session_ids[0]
    );
}

#[tokio::test]
async fn a_queued_sync_that_fails_to_start_stays_in_the_run_status_and_resumes() {
    let db = common::inmem_db().await;
    let tenant = Uuid::new_v4();
    let ctx = common::caller_in(tenant);
    let service = common::service_over(db.clone(), "http://unused");
    let mut jobs = service.take_sync_receiver().await.unwrap();
    service
        .enqueue_sync(&ctx, OWNER, NAME, None, ForceMode::None, None)
        .await
        .unwrap();
    let job = jobs.try_recv().unwrap();
    let failed_id = job.session_id;

    let denied = common::service_with_enforcer(
        db.clone(),
        "http://unused",
        Arc::new(common::FakeGithub { result: None }),
        common::deny_enforcer(),
    );
    let refused = denied
        .run_sync_job(&job, &tokio_util::sync::CancellationToken::new())
        .await;
    assert!(
        matches!(refused, Err(DomainError::Forbidden(_))),
        "{refused:?}"
    );
    drop(job);

    let session = sessions(&db)
        .find_by_id(&AccessScope::for_tenant(tenant), failed_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(session.status, SessionStatus::Failed);

    let status = run_status(&service, &ctx)
        .await
        .expect("a sync that failed to start must stay in the run status");
    assert_eq!(status.status, RepoRunStatus::InProgress);
    assert_eq!(status.last_session_id, Some(failed_id));

    let resumed = service
        .resume_incomplete_syncs(&ctx, Some(SLUG), ForceMode::None)
        .await
        .unwrap();
    assert_eq!(resumed.session_ids.len(), 1);
    assert_ne!(resumed.session_ids[0], failed_id);
}
