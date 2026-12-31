#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use github_mirror::api::rest::routes::{ConcreteService, register_routes};
use github_mirror::domain::ports::github::ActionsListing;
use github_mirror::domain::repo::{RepoRecord, SyncWriter, WorkflowRecord, WorkflowRunRecord};
use github_mirror::infra::storage::sea_orm_repo::SeaOrmSyncWriter;
use toolkit::api::OpenApiRegistryImpl;
use toolkit_db::legacy::DBProvider;
use toolkit_security::{AccessScope, SecurityContext};
use tower::ServiceExt;
use uuid::Uuid;

fn repo_record() -> RepoRecord {
    RepoRecord {
        node_id: None,
        id: 998,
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
    }
}

fn workflow_run_record(id: i64, run_number: i64, created_at: &str) -> WorkflowRunRecord {
    WorkflowRunRecord {
        id,
        repo_id: 0,
        workflow_id: 8,
        run_number,
        run_attempt: 1,
        name: Some("CI".to_owned()),
        event: "push".to_owned(),
        status: Some("completed".to_owned()),
        conclusion: Some("success".to_owned()),
        head_branch: Some("main".to_owned()),
        head_sha: "abc".to_owned(),
        created_at: created_at.to_owned(),
        updated_at: created_at.to_owned(),
        html_url: None,
        actor_login: Some("alice".to_owned()),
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

async fn get(router: Router, uri: &str) -> axum::http::Response<Body> {
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    router.oneshot(request).await.unwrap()
}

#[tokio::test]
async fn workflow_runs_are_listed_newest_first() {
    let ctx = common::caller_in(Uuid::new_v4());
    let service = common::service("https://api.github.com").await;
    service
        .upsert_repo(&ctx, repo_record())
        .await
        .expect("repo seed must succeed");
    service
        .upsert_workflow_run(
            &ctx,
            "acme",
            "widget",
            workflow_run_record(1, 100, "2026-08-18T00:00:00Z"),
        )
        .await
        .expect("run seed must succeed");
    service
        .upsert_workflow_run(
            &ctx,
            "acme",
            "widget",
            workflow_run_record(2, 101, "2026-08-20T00:00:00Z"),
        )
        .await
        .expect("run seed must succeed");

    let router = router_for(service, ctx);
    let response = get(router, "/repos/acme/widget/actions/runs").await;

    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    let items = json["workflow_runs"].as_array().expect("workflow_runs");
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["run_number"], 101);
    assert_eq!(items[1]["run_number"], 100);
}

#[tokio::test]
async fn workflow_runs_of_unknown_repository_return_404() {
    let ctx = common::caller_in(Uuid::new_v4());
    let service = common::service("https://api.github.com").await;

    let router = router_for(service, ctx);
    let response = get(router, "/repos/acme/nope/actions/runs").await;

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn workflow_runs_are_tenant_scoped() {
    let owner = common::caller_in(Uuid::new_v4());
    let db = common::inmem_db().await;
    let service = common::service_over(db.clone(), "https://api.github.com");
    service
        .upsert_repo(&owner, repo_record())
        .await
        .expect("repo seed must succeed");
    service
        .upsert_workflow_run(
            &owner,
            "acme",
            "widget",
            workflow_run_record(3, 102, "2026-08-20T00:00:00Z"),
        )
        .await
        .expect("run seed must succeed");

    let stranger = common::caller_in(Uuid::new_v4());
    let router = router_for(service, stranger);
    let response = get(router, "/repos/acme/widget/actions/runs").await;

    assert_eq!(
        response.status(),
        StatusCode::NOT_FOUND,
        "another tenant must not even learn the repository is mirrored"
    );
}

#[tokio::test]
async fn workflow_run_upsert_is_idempotent_by_id() {
    let ctx = common::caller_in(Uuid::new_v4());
    let service = common::service("https://api.github.com").await;
    service
        .upsert_repo(&ctx, repo_record())
        .await
        .expect("repo seed must succeed");
    service
        .upsert_workflow_run(
            &ctx,
            "acme",
            "widget",
            workflow_run_record(4, 103, "2026-08-20T00:00:00Z"),
        )
        .await
        .expect("first upsert must succeed");

    let mut updated = workflow_run_record(4, 103, "2026-08-20T00:00:00Z");
    updated.status = Some("completed".to_owned());
    updated.conclusion = Some("failure".to_owned());
    updated.run_attempt = 2;
    service
        .upsert_workflow_run(&ctx, "acme", "widget", updated)
        .await
        .expect("second upsert must succeed");

    let router = router_for(service, ctx);
    let response = get(router, "/repos/acme/widget/actions/runs").await;
    let json = body_json(response).await;
    let items = json["workflow_runs"].as_array().expect("workflow_runs");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["conclusion"], "failure");
    assert_eq!(items[0]["run_attempt"], 2);
}

fn run_of_workflow(
    id: i64,
    run_number: i64,
    workflow_id: i64,
    name: &str,
    created_at: &str,
) -> WorkflowRunRecord {
    WorkflowRunRecord {
        workflow_id,
        name: Some(name.to_owned()),
        ..workflow_run_record(id, run_number, created_at)
    }
}

fn workflow_record(id: i64, name: &str, file: &str) -> WorkflowRecord {
    WorkflowRecord {
        id,
        repo_id: 998,
        name: name.to_owned(),
        path: format!(".github/workflows/{file}"),
        state: "active".to_owned(),
    }
}

async fn service_with_workflows(ctx: &SecurityContext) -> Arc<ConcreteService> {
    let db = common::inmem_db().await;
    let service = common::service_over(db.clone(), "https://api.github.com");
    service
        .upsert_repo(ctx, repo_record())
        .await
        .expect("repo seed must succeed");
    for record in [
        run_of_workflow(11, 200, 8, "CI", "2026-08-18T00:00:00Z"),
        run_of_workflow(12, 201, 8, "Build", "2026-08-20T00:00:00Z"),
        run_of_workflow(13, 300, 9, "Release", "2026-08-19T00:00:00Z"),
    ] {
        service
            .upsert_workflow_run(ctx, "acme", "widget", record)
            .await
            .expect("run seed must succeed");
    }

    let tenant = ctx.subject_tenant_id();
    SeaOrmSyncWriter::new(Arc::new(DBProvider::new(db)))
        .write_actions_listing(
            &AccessScope::for_tenant(tenant),
            tenant,
            ActionsListing {
                workflows: vec![
                    workflow_record(8, "Build", "build.yml"),
                    workflow_record(9, "Release", "release.yml"),
                    workflow_record(10, "Nightly", "nightly.yml"),
                ],
                ..ActionsListing::default()
            },
        )
        .await
        .expect("workflow seed must succeed");
    service
}

#[tokio::test]
async fn workflows_are_listed_as_github_returned_them() {
    let ctx = common::caller_in(Uuid::new_v4());
    let service = service_with_workflows(&ctx).await;

    let response = get(
        router_for(service, ctx),
        "/repos/acme/widget/actions/workflows",
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["total_count"], 3);
    let workflows = json["workflows"].as_array().expect("workflows");
    assert_eq!(workflows[0]["id"], 8);
    assert_eq!(workflows[0]["name"], "Build");
    assert_eq!(workflows[0]["path"], ".github/workflows/build.yml");
    assert_eq!(workflows[0]["state"], "active");
    assert_eq!(workflows[2]["id"], 10);
    assert_eq!(workflows[2]["name"], "Nightly");
}

#[tokio::test]
async fn second_page_of_workflows_holds_the_next_workflow() {
    let ctx = common::caller_in(Uuid::new_v4());
    let service = service_with_workflows(&ctx).await;

    let response = get(
        router_for(service, ctx),
        "/repos/acme/widget/actions/workflows?per_page=1&page=2",
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["total_count"], 3);
    let workflows = json["workflows"].as_array().expect("workflows");
    assert_eq!(workflows.len(), 1);
    assert_eq!(workflows[0]["id"], 9);
    assert_eq!(workflows[0]["name"], "Release");
}

#[tokio::test]
async fn runs_of_a_workflow_can_be_asked_by_file_name() {
    let ctx = common::caller_in(Uuid::new_v4());
    let service = service_with_workflows(&ctx).await;

    let response = get(
        router_for(service, ctx),
        "/repos/acme/widget/actions/workflows/build.yml/runs",
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["total_count"], 2);
}

#[tokio::test]
async fn a_workflow_that_never_ran_has_no_runs() {
    let ctx = common::caller_in(Uuid::new_v4());
    let service = service_with_workflows(&ctx).await;

    let response = get(
        router_for(service, ctx),
        "/repos/acme/widget/actions/workflows/10/runs",
    )
    .await;

    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["total_count"], 0);
}

#[tokio::test]
async fn runs_of_one_workflow_leave_the_others_out() {
    let ctx = common::caller_in(Uuid::new_v4());
    let service = service_with_workflows(&ctx).await;
    let router = router_for(service, ctx);

    let json = body_json(
        get(
            router.clone(),
            "/repos/acme/widget/actions/workflows/8/runs",
        )
        .await,
    )
    .await;
    assert_eq!(json["total_count"], 2);
    let runs = json["workflow_runs"].as_array().expect("workflow_runs");
    assert_eq!(runs[0]["run_number"], 201);
    assert_eq!(runs[1]["run_number"], 200);

    let json = body_json(get(router, "/repos/acme/widget/actions/workflows/9/runs").await).await;
    assert_eq!(json["total_count"], 1);
    assert_eq!(json["workflow_runs"][0]["run_number"], 300);
}

#[tokio::test]
async fn runs_of_an_unknown_workflow_return_404() {
    let ctx = common::caller_in(Uuid::new_v4());
    let service = service_with_workflows(&ctx).await;

    let response = get(
        router_for(service, ctx),
        "/repos/acme/widget/actions/workflows/77/runs",
    )
    .await;

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn workflows_of_unknown_repository_return_404() {
    let ctx = common::caller_in(Uuid::new_v4());
    let service = common::service("https://api.github.com").await;
    let router = router_for(service, ctx);

    let workflows = get(router.clone(), "/repos/acme/nope/actions/workflows").await;
    assert_eq!(workflows.status(), StatusCode::NOT_FOUND);
    let runs = get(router, "/repos/acme/nope/actions/workflows/8/runs").await;
    assert_eq!(runs.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn workflows_are_tenant_scoped() {
    let owner = common::caller_in(Uuid::new_v4());
    let service = service_with_workflows(&owner).await;

    let stranger = common::caller_in(Uuid::new_v4());
    let response = get(
        router_for(service, stranger),
        "/repos/acme/widget/actions/workflows",
    )
    .await;

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}
