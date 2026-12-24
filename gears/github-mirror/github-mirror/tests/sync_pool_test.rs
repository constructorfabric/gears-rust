#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use github_mirror::api::rest::routes::{ConcreteService, register_routes};
use github_mirror::domain::error::DomainError;
use github_mirror::domain::ports::github::{
    CommitListing, DeclaredCounts, FetchOptions, GithubPort, IssueListing, ListingState,
    PullBatchEntry, PullListing, RepoRef,
};
use github_mirror::domain::repo::{
    ArtifactRecord, BranchRecord, CheckRunRecord, CommitFileRecord, CommitRecord,
    CommitStatusRecord, ContributorRecord, DeploymentRecord, IssueReactionRecord,
    IssueTimelineEventRecord, LabelRecord, MilestoneRecord, PullRequestCommitRecord,
    PullRequestFileRecord, PullRequestRecord, ReleaseRecord, RepoRecord, ReviewRecord,
    ReviewThreadRecord, TagRecord, WorkflowJobRecord, WorkflowRecord, WorkflowRunRecord,
};
use github_mirror::domain::sync::SyncPoolRunner;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use toolkit::api::OpenApiRegistryImpl;
use toolkit_security::{AccessScope, SecurityContext};
use tower::ServiceExt;
use uuid::Uuid;

fn router_for(service: Arc<ConcreteService>, ctx: SecurityContext) -> Router {
    let openapi = OpenApiRegistryImpl::new();
    register_routes(Router::new(), &openapi, service).layer(axum::Extension(ctx))
}

async fn send(router: Router, method: Method, uri: &str) -> axum::http::Response<Body> {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .unwrap();
    router.oneshot(request).await.unwrap()
}

async fn body_json(response: axum::http::Response<Body>) -> serde_json::Value {
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn the_pool_runs_every_queued_sync_and_stops_when_cancelled() {
    let service = common::service_with_github(
        common::inmem_db().await,
        "https://api.github.com",
        Arc::new(common::FakeGithub {
            result: Some(common::fetched_repository()),
        }),
    );
    let jobs = service
        .take_sync_receiver()
        .await
        .expect("the job receiver must still be available");
    let cancel = CancellationToken::new();
    let pool =
        tokio::spawn(SyncPoolRunner::new(Arc::clone(&service), jobs, 1, cancel.clone()).run());

    let mut sessions = Vec::new();
    for _ in 0..3 {
        let router = router_for(Arc::clone(&service), common::caller_in(Uuid::new_v4()));
        let response = send(
            router.clone(),
            Method::POST,
            "/github-mirror/v1/repos/rust-lang/rust/sync",
        )
        .await;
        assert_eq!(response.status(), StatusCode::ACCEPTED);
        let id = body_json(response).await["session_id"]
            .as_str()
            .expect("session_id")
            .to_owned();
        sessions.push((router, id));
    }

    for (router, id) in &sessions {
        let mut status = serde_json::Value::Null;
        for _ in 0..200 {
            let uri = format!("/github-mirror/v1/sessions/{id}");
            status =
                body_json(send(router.clone(), Method::GET, &uri).await).await["status"].clone();
            if status == "complete" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(status, "complete", "session {id} must be run by the pool");
    }

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), pool)
        .await
        .expect("the pool must stop once cancelled")
        .expect("the pool task must not panic");
}

struct GatedGithub {
    inner: common::FakeGithub,
    gate: Arc<Semaphore>,
    running: AtomicUsize,
    most_at_once: AtomicUsize,
}

impl GatedGithub {
    fn new(gate: Arc<Semaphore>) -> Self {
        Self {
            inner: common::FakeGithub {
                result: Some(common::fetched_repository()),
            },
            gate,
            running: AtomicUsize::new(0),
            most_at_once: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl GithubPort for GatedGithub {
    async fn get_issues_page(
        &self,
        repo: RepoRef<'_>,
        state: ListingState,
        since: Option<chrono::DateTime<chrono::Utc>>,
        next_url: Option<&str>,
        options: &FetchOptions,
    ) -> Result<IssueListing, DomainError> {
        self.inner
            .get_issues_page(repo, state, since, next_url, options)
            .await
    }

    async fn get_issue_comments_page(
        &self,
        repo: RepoRef<'_>,
        since: Option<chrono::DateTime<chrono::Utc>>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<IssueListing, DomainError> {
        self.inner
            .get_issue_comments_page(repo, since, page, options)
            .await
    }

    async fn get_issue_events_page(
        &self,
        repo: RepoRef<'_>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<IssueListing, DomainError> {
        self.inner.get_issue_events_page(repo, page, options).await
    }

    async fn get_pull_requests_page(
        &self,
        repo: RepoRef<'_>,
        state: ListingState,
        page: u32,
        options: &FetchOptions,
    ) -> Result<PullListing, DomainError> {
        self.inner
            .get_pull_requests_page(repo, state, page, options)
            .await
    }

    async fn get_pull_request_comments_page(
        &self,
        repo: RepoRef<'_>,
        since: Option<chrono::DateTime<chrono::Utc>>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<PullListing, DomainError> {
        self.inner
            .get_pull_request_comments_page(repo, since, page, options)
            .await
    }

    async fn get_commits_page(
        &self,
        repo: RepoRef<'_>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<CommitListing, DomainError> {
        self.inner.get_commits_page(repo, page, options).await
    }

    async fn get_commit_comments_page(
        &self,
        repo: RepoRef<'_>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<CommitListing, DomainError> {
        self.inner
            .get_commit_comments_page(repo, page, options)
            .await
    }

    async fn get_comparison_page(
        &self,
        repo: RepoRef<'_>,
        base: &str,
        head: &str,
        page: u32,
        options: &FetchOptions,
    ) -> Result<Option<CommitListing>, DomainError> {
        self.inner
            .get_comparison_page(repo, base, head, page, options)
            .await
    }

    async fn get_labels(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<LabelRecord>, DomainError> {
        self.inner.get_labels(repo, options).await
    }

    async fn get_milestones(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<MilestoneRecord>, DomainError> {
        self.inner.get_milestones(repo, options).await
    }

    async fn get_releases(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<ReleaseRecord>, DomainError> {
        self.inner.get_releases(repo, options).await
    }

    async fn get_branches(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<BranchRecord>, DomainError> {
        self.inner.get_branches(repo, options).await
    }

    async fn get_tags(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<TagRecord>, DomainError> {
        self.inner.get_tags(repo, options).await
    }

    async fn get_workflows(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<WorkflowRecord>, DomainError> {
        self.inner.get_workflows(repo, options).await
    }

    async fn get_newest_workflow_runs(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<WorkflowRunRecord>, DomainError> {
        self.inner.get_newest_workflow_runs(repo, options).await
    }

    async fn get_deployments(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<DeploymentRecord>, DomainError> {
        self.inner.get_deployments(repo, options).await
    }

    async fn get_newest_artifacts(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<ArtifactRecord>, DomainError> {
        self.inner.get_newest_artifacts(repo, options).await
    }

    async fn get_issue_reactions(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<Vec<IssueReactionRecord>, DomainError> {
        self.inner.get_issue_reactions(repo, number, options).await
    }

    async fn get_issue_timeline(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<Vec<IssueTimelineEventRecord>, DomainError> {
        self.inner.get_issue_timeline(repo, number, options).await
    }

    async fn get_pull_request(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<(PullRequestRecord, DeclaredCounts), DomainError> {
        self.inner.get_pull_request(repo, number, options).await
    }

    async fn get_pull_request_batch(
        &self,
        repo: RepoRef<'_>,
        numbers: &[i64],
        options: &FetchOptions,
    ) -> Result<HashMap<i64, PullBatchEntry>, DomainError> {
        self.inner
            .get_pull_request_batch(repo, numbers, options)
            .await
    }

    async fn get_pull_request_reviews(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<(Vec<ReviewRecord>, Vec<ContributorRecord>), DomainError> {
        self.inner
            .get_pull_request_reviews(repo, number, options)
            .await
    }

    async fn get_pull_request_files(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<Vec<PullRequestFileRecord>, DomainError> {
        self.inner
            .get_pull_request_files(repo, number, options)
            .await
    }

    async fn get_pull_request_commits(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<Vec<PullRequestCommitRecord>, DomainError> {
        self.inner
            .get_pull_request_commits(repo, number, options)
            .await
    }

    async fn get_review_threads(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<(Vec<ReviewThreadRecord>, bool), DomainError> {
        self.inner.get_review_threads(repo, number, options).await
    }

    async fn get_commit(
        &self,
        repo: RepoRef<'_>,
        sha: &str,
        options: &FetchOptions,
    ) -> Result<(CommitRecord, Vec<CommitFileRecord>), DomainError> {
        self.inner.get_commit(repo, sha, options).await
    }

    async fn get_commit_statuses(
        &self,
        repo: RepoRef<'_>,
        sha: &str,
        options: &FetchOptions,
    ) -> Result<Vec<CommitStatusRecord>, DomainError> {
        self.inner.get_commit_statuses(repo, sha, options).await
    }

    async fn get_commit_check_runs(
        &self,
        repo: RepoRef<'_>,
        sha: &str,
        options: &FetchOptions,
    ) -> Result<Vec<CheckRunRecord>, DomainError> {
        self.inner.get_commit_check_runs(repo, sha, options).await
    }

    async fn get_workflow_run_jobs(
        &self,
        repo: RepoRef<'_>,
        run_id: i64,
        options: &FetchOptions,
    ) -> Result<Vec<WorkflowJobRecord>, DomainError> {
        self.inner
            .get_workflow_run_jobs(repo, run_id, options)
            .await
    }

    async fn get_repository(
        &self,
        owner: &str,
        name: &str,
        options: &FetchOptions,
    ) -> Result<RepoRecord, DomainError> {
        let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_at_once.fetch_max(now, Ordering::SeqCst);
        let permit = self.gate.acquire().await;
        self.running.fetch_sub(1, Ordering::SeqCst);
        drop(permit);
        self.inner.get_repository(owner, name, options).await
    }

    async fn clear_cache(
        &self,
        scope: &AccessScope,
        tenant_id: uuid::Uuid,
        owner: &str,
        name: Option<&str>,
        repo_ids: &[i64],
    ) -> Result<u64, DomainError> {
        self.inner
            .clear_cache(scope, tenant_id, owner, name, repo_ids)
            .await
    }

    async fn expire_cache(
        &self,
        scope: &AccessScope,
        tenant_id: uuid::Uuid,
        fetched_before: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, DomainError> {
        self.inner
            .expire_cache(scope, tenant_id, fetched_before)
            .await
    }

    async fn cache_size(
        &self,
        scope: &AccessScope,
        tenant_id: uuid::Uuid,
        owner: &str,
        name: &str,
        repo_ids: &[i64],
    ) -> Result<u64, DomainError> {
        self.inner
            .cache_size(scope, tenant_id, owner, name, repo_ids)
            .await
    }

    async fn rate_limit(
        &self,
    ) -> Result<Vec<github_mirror::domain::ports::github::RateLimitQuota>, DomainError> {
        self.inner.rate_limit().await
    }
}

async fn queue_sync(service: &Arc<ConcreteService>) -> (Router, String) {
    let router = router_for(Arc::clone(service), common::caller_in(Uuid::new_v4()));
    let response = send(
        router.clone(),
        Method::POST,
        "/github-mirror/v1/repos/rust-lang/rust/sync",
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let id = body_json(response).await["session_id"]
        .as_str()
        .expect("session_id")
        .to_owned();
    (router, id)
}

async fn session_status(router: &Router, id: &str) -> serde_json::Value {
    let uri = format!("/github-mirror/v1/sessions/{id}");
    body_json(send(router.clone(), Method::GET, &uri).await).await["status"].clone()
}

async fn wait_for_running(github: &GatedGithub, wanted: usize) {
    for _ in 0..200 {
        if github.running.load(Ordering::SeqCst) >= wanted {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("fewer than {wanted} syncs ever reached GitHub");
}

#[tokio::test]
async fn the_pool_never_runs_more_syncs_at_once_than_it_is_allowed() {
    let gate = Arc::new(Semaphore::new(0));
    let github = Arc::new(GatedGithub::new(Arc::clone(&gate)));
    let service = common::service_with_github(
        common::inmem_db().await,
        "https://api.github.com",
        Arc::clone(&github) as Arc<dyn GithubPort>,
    );
    let jobs = service
        .take_sync_receiver()
        .await
        .expect("the job receiver must still be available");
    let cancel = CancellationToken::new();
    let pool =
        tokio::spawn(SyncPoolRunner::new(Arc::clone(&service), jobs, 2, cancel.clone()).run());

    let mut sessions = Vec::new();
    for _ in 0..3 {
        sessions.push(queue_sync(&service).await);
    }

    wait_for_running(&github, 2).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        github.running.load(Ordering::SeqCst),
        2,
        "a third sync started while two were running on a pool of two"
    );

    gate.add_permits(3);
    for (router, id) in &sessions {
        let mut status = serde_json::Value::Null;
        for _ in 0..200 {
            status = session_status(router, id).await;
            if status == "complete" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(status, "complete", "session {id} must be run by the pool");
    }
    assert_eq!(github.most_at_once.load(Ordering::SeqCst), 2);

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), pool)
        .await
        .expect("the pool must stop once cancelled")
        .expect("the pool task must not panic");
}

#[tokio::test]
async fn a_cancelled_pool_waits_for_the_running_sync_and_records_it() {
    let gate = Arc::new(Semaphore::new(0));
    let github = Arc::new(GatedGithub::new(Arc::clone(&gate)));
    let service = common::service_with_github(
        common::inmem_db().await,
        "https://api.github.com",
        Arc::clone(&github) as Arc<dyn GithubPort>,
    );
    let jobs = service
        .take_sync_receiver()
        .await
        .expect("the job receiver must still be available");
    let cancel = CancellationToken::new();
    let pool =
        tokio::spawn(SyncPoolRunner::new(Arc::clone(&service), jobs, 1, cancel.clone()).run());

    let (router, id) = queue_sync(&service).await;
    wait_for_running(&github, 1).await;

    cancel.cancel();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !pool.is_finished(),
        "the pool must wait for the sync it is running instead of dropping it"
    );

    gate.add_permits(1);
    tokio::time::timeout(Duration::from_secs(5), pool)
        .await
        .expect("the pool must stop once its running sync ends")
        .expect("the pool task must not panic");

    let status = session_status(&router, &id).await;
    assert!(
        status == "interrupted" || status == "complete",
        "the stopped sync must end with its outcome recorded, not left {status}"
    );
}
