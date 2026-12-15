#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use chrono::Utc;
use github_mirror::api::rest::routes::{ConcreteService, register_routes};
use github_mirror::domain::ports::github::{FetchedRepository, ListingCompleteness};
use github_mirror::domain::repo::{
    ActiveSyncRepository, RepoRecord, RepoRunStatus, RepoSyncStatusRecord,
    RepoSyncStatusRepository, SessionStatus, SyncSessionRecord, SyncSessionRepository,
};
use github_mirror::infra::storage::sea_orm_repo::{
    SeaOrmActiveSyncRepository, SeaOrmRepoSyncStatusRepository, SeaOrmSyncSessionRepository,
};
use toolkit::api::OpenApiRegistryImpl;
use toolkit_db::{DBProvider, DbError};
use toolkit_security::AccessScope;
use toolkit_security::SecurityContext;
use tower::ServiceExt;
use uuid::Uuid;

/// The smallest fetch result the sync accepts: one repository, nothing else.
fn fetched() -> FetchedRepository {
    FetchedRepository {
        complete: ListingCompleteness::all_complete(),
        repository: RepoRecord {
            id: 42,
            node_id: None,
            owner: "acme".to_owned(),
            name: "widget".to_owned(),
            full_name: "acme/widget".to_owned(),
            default_branch: "main".to_owned(),
            private: false,
            pushed_at: None,
            stars: 0,
            forks: 0,
            description: None,
            clone_url: None,
        },
        issues: vec![],
        pull_requests: vec![],
        commits: vec![],
        comments: vec![],
        review_comments: vec![],
        reviews: vec![],
        labels: vec![],
        milestones: vec![],
        releases: vec![],
        branches: vec![],
        contributors: vec![],
        workflow_runs: vec![],
        pull_request_files: vec![],
        tags: vec![],
        commit_files: vec![],
        review_threads: vec![],
        commit_comments: vec![],
        issue_events: vec![],
        deployments: vec![],
        pull_request_commits: vec![],
        commit_statuses: vec![],
        workflow_jobs: vec![],
        issue_reactions: vec![],
        check_runs: vec![],
        issue_timeline: vec![],
    }
}

fn router_for(service: Arc<ConcreteService>, ctx: SecurityContext) -> Router {
    let openapi = OpenApiRegistryImpl::new();
    register_routes(Router::new(), &openapi, service).layer(axum::Extension(ctx))
}

async fn body_json(response: axum::http::Response<Body>) -> serde_json::Value {
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn send(router: Router, method: Method, uri: &str) -> axum::http::Response<Body> {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    router.oneshot(request).await.unwrap()
}

#[tokio::test]
async fn a_sync_is_queued_first_and_only_succeeds_once_the_worker_runs_it() {
    let ctx = common::caller_in(Uuid::new_v4());
    let db = common::inmem_db().await;
    let service = common::service_with_github(
        db,
        "https://api.github.com",
        Arc::new(common::FakeGithub {
            result: Some(fetched()),
        }),
    );
    let mut pump = common::SyncPump::take(&service).await;

    let router = router_for(service.clone(), ctx);
    let response = send(
        router.clone(),
        Method::POST,
        "/github-mirror/v1/repos/acme/widget/sync",
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let accepted = body_json(response).await;
    let session_id = accepted["session_id"]
        .as_str()
        .expect("session_id")
        .to_owned();
    assert_eq!(accepted["repository"], "acme/widget");
    assert_eq!(accepted["status"], "queued");

    let uri = format!("/github-mirror/v1/sessions/{session_id}");
    let queued = body_json(send(router.clone(), Method::GET, &uri).await).await;
    assert_eq!(
        queued["status"], "queued",
        "the session is durable before the work starts"
    );
    assert_eq!(queued["progress_percent"], 0);
    assert!(queued["started_at"].is_null());
    assert!(queued["summary"].is_null());
    assert!(queued["duration_ms"].is_null());

    assert_eq!(pump.drain(&service).await, 1);

    let session = body_json(send(router.clone(), Method::GET, &uri).await).await;
    assert_eq!(session["id"], session_id.as_str());
    assert_eq!(session["repository"], "acme/widget");
    assert_eq!(session["status"], "complete");
    assert_eq!(session["progress_percent"], 100);
    assert!(session["error"].is_null());
    assert_eq!(session["summary"]["repository"], "acme/widget");
    assert!(session["started_at"].is_string());
    assert!(session["ended_at"].is_string());
    assert!(
        session["duration_ms"].as_i64().expect("duration_ms") >= 0,
        "duration comes from started_at/ended_at"
    );

    let listed = body_json(send(router, Method::GET, "/github-mirror/v1/sessions").await).await;
    assert_eq!(listed["items"].as_array().expect("items").len(), 1);
    assert_eq!(listed["items"][0]["id"], session_id.as_str());
}

#[tokio::test]
async fn a_failed_sync_leaves_a_failed_session_behind() {
    let ctx = common::caller_in(Uuid::new_v4());
    let service = common::service("https://api.github.com").await;
    let mut pump = common::SyncPump::take(&service).await;

    let router = router_for(service.clone(), ctx);
    let response = send(
        router.clone(),
        Method::POST,
        "/github-mirror/v1/repos/acme/nope/sync",
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::ACCEPTED,
        "nobody is waiting on the fetch, so the request cannot report its failure"
    );
    pump.drain(&service).await;

    let listed = body_json(send(router, Method::GET, "/github-mirror/v1/sessions").await).await;
    let items = listed["items"].as_array().expect("items");
    assert_eq!(items.len(), 1, "the failed run must still be recorded");
    assert_eq!(items[0]["status"], "failed");
    assert_eq!(items[0]["repository"], "acme/nope");
    assert!(items[0]["error"].is_string());
    assert!(items[0]["summary"].is_null());
}

#[tokio::test]
async fn a_restart_closes_out_sessions_left_in_flight() {
    let tenant = Uuid::new_v4();
    let ctx = common::caller_in(tenant);
    let db = common::inmem_db().await;
    let service = common::service_with_github(
        db.clone(),
        "https://api.github.com",
        Arc::new(common::FakeGithub {
            result: Some(fetched()),
        }),
    );

    // No pump: the job is queued and nothing ever runs it, which is exactly
    // the state a process leaves behind when it dies mid-sync.
    let router = router_for(service.clone(), ctx);
    let session_id = body_json(
        send(
            router.clone(),
            Method::POST,
            "/github-mirror/v1/repos/acme/widget/sync",
        )
        .await,
    )
    .await["session_id"]
        .as_str()
        .expect("session_id")
        .to_owned();

    let scope = AccessScope::allow_all();
    let sessions =
        SeaOrmSyncSessionRepository::new(Arc::new(DBProvider::<DbError>::new(db.clone())));
    let mut row = sessions
        .find_by_id(&scope, Uuid::parse_str(&session_id).expect("a uuid"))
        .await
        .expect("the session must read")
        .expect("the session must exist");
    let long_ago = (Utc::now() - chrono::Duration::minutes(10)).to_rfc3339();
    row.created_at.clone_from(&long_ago);
    let id = row.id;
    sessions
        .upsert(&scope, tenant, row)
        .await
        .expect("the session must write");
    sessions
        .record_heartbeat(&scope, id, 0, "{}", &long_ago)
        .await
        .expect("the heartbeat must write");

    let active_syncs =
        SeaOrmActiveSyncRepository::new(Arc::new(DBProvider::<DbError>::new(db.clone())));
    let mut active = active_syncs
        .find(&scope, "acme/widget")
        .await
        .expect("the active sync must read")
        .expect("the active sync must exist");
    active.updated_at = long_ago;
    assert!(
        active_syncs
            .replace(&scope, &active, active.session_id)
            .await
            .expect("the active sync must write")
    );

    let restarted = common::service_with_github(
        db,
        "https://api.github.com",
        Arc::new(common::FakeGithub {
            result: Some(fetched()),
        }),
    );
    let swept = restarted
        .sweep_interrupted_sessions(&scope)
        .await
        .expect("the sweep must succeed");
    assert_eq!(swept, 1);

    let session = body_json(
        send(
            router,
            Method::GET,
            &format!("/github-mirror/v1/sessions/{session_id}"),
        )
        .await,
    )
    .await;
    assert_eq!(session["status"], "interrupted");
    assert!(session["error"].is_string());
    assert!(session["ended_at"].is_string());
}

#[tokio::test]
async fn an_unknown_session_id_is_404() {
    let ctx = common::caller_in(Uuid::new_v4());
    let service = common::service("https://api.github.com").await;

    let router = router_for(service, ctx);
    let response = send(
        router,
        Method::GET,
        &format!("/github-mirror/v1/sessions/{}", Uuid::new_v4()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn sessions_are_tenant_scoped() {
    let db = common::inmem_db().await;
    let service = common::service_with_github(
        db,
        "https://api.github.com",
        Arc::new(common::FakeGithub {
            result: Some(fetched()),
        }),
    );

    let owner = common::caller_in(Uuid::new_v4());
    let owner_router = router_for(service.clone(), owner);
    let summary = body_json(
        send(
            owner_router,
            Method::POST,
            "/github-mirror/v1/repos/acme/widget/sync",
        )
        .await,
    )
    .await;
    let session_id = summary["session_id"]
        .as_str()
        .expect("session_id")
        .to_owned();

    let stranger = common::caller_in(Uuid::new_v4());
    let stranger_router = router_for(service, stranger);
    let response = send(
        stranger_router.clone(),
        Method::GET,
        &format!("/github-mirror/v1/sessions/{session_id}"),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "another tenant must not even learn the session exists"
    );
    let listed =
        body_json(send(stranger_router, Method::GET, "/github-mirror/v1/sessions").await).await;
    assert!(listed["items"].as_array().expect("items").is_empty());
}

/// A cursor names the listing it came from: its sort string, how many keys it
/// carries and which way it walks. A page request whose cursor disagrees on
/// any of the three is refused rather than served from the wrong place.
#[tokio::test]
async fn a_cursor_from_another_listing_is_refused() {
    let ctx = common::caller_in(Uuid::new_v4());
    let service = common::service("https://api.github.com").await;
    let router = router_for(service, ctx);

    let cursor = |keys: &[&str], order: &str, direction: &str| {
        toolkit_odata::CursorV1 {
            k: keys.iter().map(|k| (*k).to_owned()).collect(),
            o: toolkit_odata::SortDir::Desc,
            s: order.to_owned(),
            f: None,
            d: direction.to_owned(),
        }
        .encode()
        .expect("the cursor must encode")
    };

    let wrong_order = cursor(&["2026-08-20T00:00:00Z", "an-id"], "+repository", "fwd");
    let wrong_key_count = cursor(&["2026-08-20T00:00:00Z"], "-created_at,-id", "fwd");
    let wrong_direction = cursor(&["acme/widget"], "+repository", "bwd");

    for (uri, why) in [
        (
            format!("/github-mirror/v1/sessions?cursor={wrong_order}"),
            "the run-status listing's sort string is not the sessions listing's",
        ),
        (
            format!("/github-mirror/v1/sessions?cursor={wrong_key_count}"),
            "sessions page on two keys, not one",
        ),
        (
            format!("/github-mirror/v1/sync-status?cursor={wrong_direction}"),
            "this listing only walks forward",
        ),
    ] {
        let response = send(router.clone(), Method::GET, &uri).await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "{why}: {uri} must be refused"
        );
        let body = body_json(response).await;
        assert!(
            body.to_string().contains("cursor"),
            "the body must name the parameter at fault: {body}"
        );
    }

    let good = cursor(&["acme/widget"], "+repository", "fwd");
    let response = send(
        router,
        Method::GET,
        &format!("/github-mirror/v1/sync-status?cursor={good}"),
    )
    .await;
    assert_eq!(
        response.status(),
        StatusCode::OK,
        "a cursor that matches the listing must still be served"
    );
}

async fn walk_pages(router: &Router, path: &str, key: &str) -> Vec<String> {
    let mut seen = Vec::new();
    let mut uri = format!("{path}?limit=2");
    for _ in 0..4 {
        let page = body_json(send(router.clone(), Method::GET, &uri).await).await;
        let items = page["items"].as_array().expect("items");
        assert!(items.len() <= 2, "{path} served more rows than the limit");
        seen.extend(
            items
                .iter()
                .map(|item| item[key].as_str().expect("the row key").to_owned()),
        );
        match page["page_info"]["next_cursor"].as_str() {
            Some(cursor) => uri = format!("{path}?limit=2&cursor={cursor}"),
            None => return seen,
        }
    }
    panic!("{path} kept handing out a next cursor");
}

#[tokio::test]
async fn sessions_and_run_statuses_page_past_the_first_page() {
    let tenant = Uuid::new_v4();
    let db = common::inmem_db().await;
    let provider = Arc::new(DBProvider::<DbError>::new(db.clone()));
    let scope = AccessScope::for_tenant(tenant);
    let sessions = SeaOrmSyncSessionRepository::new(Arc::clone(&provider));
    let statuses = SeaOrmRepoSyncStatusRepository::new(provider);

    let mut session_ids = Vec::new();
    let mut repositories = Vec::new();
    for n in 1..=3 {
        let id = Uuid::new_v4();
        let repository = format!("acme/widget-{n}");
        sessions
            .upsert(
                &scope,
                tenant,
                SyncSessionRecord {
                    id,
                    repo_full_name: repository.clone(),
                    repo_id: None,
                    status: SessionStatus::Complete,
                    progress_percent: 100,
                    error: None,
                    summary_json: None,
                    telemetry_json: None,
                    created_at: format!("2026-09-0{n}T00:00:00Z"),
                    started_at: None,
                    ended_at: None,
                    updated_at: None,
                    scope: None,
                    since: None,
                    credential_key_candidate: None,
                },
            )
            .await
            .expect("the session must write");
        statuses
            .upsert(
                &scope,
                tenant,
                RepoSyncStatusRecord {
                    repo_full_name: repository.clone(),
                    repo_id: None,
                    status: RepoRunStatus::Complete,
                    last_session_id: Some(id),
                    last_synced_at: None,
                    credential_key: None,
                },
            )
            .await
            .expect("the run status must write");
        session_ids.push(id.to_string());
        repositories.push(repository);
    }

    let service = common::service_with_github(
        db,
        "https://api.github.com",
        Arc::new(common::FakeGithub {
            result: Some(fetched()),
        }),
    );
    let router = router_for(service, common::caller_in(tenant));

    let mut listed_sessions = walk_pages(&router, "/github-mirror/v1/sessions", "id").await;
    session_ids.reverse();
    assert_eq!(listed_sessions, session_ids, "newest first, each once");
    listed_sessions.dedup();
    assert_eq!(listed_sessions.len(), 3);

    let listed_statuses = walk_pages(&router, "/github-mirror/v1/sync-status", "repository").await;
    assert_eq!(listed_statuses, repositories, "by repository, each once");
}
