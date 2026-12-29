#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use github_mirror::domain::error::DomainError;
use github_mirror::domain::ports::github::{
    CommitListing, DeclaredCounts, FetchOptions, ForceMode, GithubPort, IssueListing, ListingState,
    PullBatchEntry, PullListing, RepoRef,
};
use github_mirror::domain::repo::{
    ArtifactRecord, BranchRecord, CheckRunRecord, CommitFileRecord, CommitRecord,
    CommitStatusRecord, ContributorRecord, DeploymentRecord, IssueReactionRecord,
    IssueTimelineEventRecord, LabelRecord, MilestoneRecord, PageWindow, PullRequestCommitRecord,
    PullRequestFileRecord, PullRequestRecord, ReleaseRecord, RepoRecord, RepoRunStatus,
    ReviewRecord, ReviewThreadRecord, SessionStatus, TagRecord, WorkflowJobRecord, WorkflowRecord,
    WorkflowRunRecord,
};
use github_mirror_sdk::SyncSummary;
use tokio_util::sync::CancellationToken;
use toolkit_odata::ODataQuery;
use toolkit_security::{AccessScope, SecurityContext};
use uuid::Uuid;

/// The fixture fake, but the first listing call trips `cancel` so the run is
/// stopped after Discovery has already written the repository row.
struct StopsAfterDiscovery {
    inner: common::FakeGithub,
    cancel: CancellationToken,
}

#[async_trait]
impl GithubPort for StopsAfterDiscovery {
    async fn get_issues_page(
        &self,
        repo: RepoRef<'_>,
        state: ListingState,
        since: Option<chrono::DateTime<chrono::Utc>>,
        next_url: Option<&str>,
        options: &FetchOptions,
    ) -> Result<IssueListing, DomainError> {
        self.cancel.cancel();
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

const OWNER: &str = "rust-lang";
const NAME: &str = "rust";

async fn mirrored(
    service: &common::ConcreteService,
    ctx: &SecurityContext,
) -> Vec<(&'static str, usize)> {
    let window = PageWindow::first(50);
    let filter = github_mirror::domain::repo::ListingFilter::default();
    vec![
        (
            "issues",
            service
                .list_issues(ctx, OWNER, NAME, window, filter)
                .await
                .expect("issues must list")
                .0
                .items
                .len(),
        ),
        (
            "pull_requests",
            service
                .list_pull_requests(ctx, OWNER, NAME, window, filter)
                .await
                .expect("pull requests must list")
                .0
                .items
                .len(),
        ),
        (
            "commits",
            service
                .list_commits(ctx, OWNER, NAME, window, None)
                .await
                .expect("commits must list")
                .0
                .items
                .len(),
        ),
        (
            "labels",
            service
                .list_labels(ctx, OWNER, NAME, window)
                .await
                .expect("labels must list")
                .items
                .len(),
        ),
        (
            "branches",
            service
                .list_branches(ctx, OWNER, NAME, window)
                .await
                .expect("branches must list")
                .items
                .len(),
        ),
    ]
}

async fn service_for() -> (Arc<common::ConcreteService>, common::SyncPump) {
    let service = common::service_with_github(
        common::inmem_db().await,
        "https://api.github.com",
        Arc::new(common::FakeGithub {
            result: Some(common::fetched_repository()),
        }),
    );
    let pump = common::SyncPump::take(&service).await;
    (service, pump)
}

#[tokio::test]
async fn an_interrupted_sync_resumes_to_the_state_an_uninterrupted_one_reaches() {
    let ctx = common::caller_in(Uuid::new_v4());

    let (clean, mut clean_pump) = service_for().await;
    clean
        .enqueue_sync(&ctx, OWNER, NAME, None, ForceMode::None, None)
        .await
        .expect("the first sync must queue");
    assert_eq!(clean_pump.drain(&clean).await, 1);
    let expected = mirrored(&clean, &ctx).await;

    let stopped = CancellationToken::new();
    let service = common::service_with_github(
        common::inmem_db().await,
        "https://api.github.com",
        Arc::new(StopsAfterDiscovery {
            inner: common::FakeGithub {
                result: Some(common::fetched_repository()),
            },
            cancel: stopped.clone(),
        }),
    );
    let mut pump = common::SyncPump::take(&service).await;
    service
        .enqueue_sync(&ctx, OWNER, NAME, None, ForceMode::None, None)
        .await
        .expect("the interrupted sync must queue");
    assert_eq!(pump.drain_under(&service, &stopped).await, 1);

    let sessions = service
        .list_sessions(&ctx, &ODataQuery::default())
        .await
        .expect("sessions must list");
    assert_eq!(
        sessions.items[0].status,
        SessionStatus::Interrupted,
        "an interrupted run must not report success"
    );

    let statuses = service
        .list_repo_sync_status(&ctx, &ODataQuery::default(), None)
        .await
        .expect("run statuses must list");
    assert_eq!(
        statuses.items[0].status,
        RepoRunStatus::InProgress,
        "the repository stays in progress, which is what resume looks for"
    );

    let resumed = service
        .resume_incomplete_syncs(&ctx, None, ForceMode::None)
        .await
        .expect("resume must queue the repository again");
    assert_eq!(resumed.session_ids.len(), 1);
    assert!(resumed.refused.is_empty());
    assert_eq!(pump.drain(&service).await, 1);

    assert_eq!(
        mirrored(&service, &ctx).await,
        expected,
        "a resumed sync must reach the same state as one that ran straight through"
    );

    let statuses = service
        .list_repo_sync_status(&ctx, &ODataQuery::default(), None)
        .await
        .expect("run statuses must list");
    assert_eq!(statuses.items[0].status, RepoRunStatus::Complete);
}

#[tokio::test]
async fn a_repository_that_finished_has_nothing_to_resume() {
    let ctx = common::caller_in(Uuid::new_v4());
    let (service, mut pump) = service_for().await;

    service
        .enqueue_sync(&ctx, OWNER, NAME, None, ForceMode::None, None)
        .await
        .expect("the sync must queue");
    assert_eq!(pump.drain(&service).await, 1);

    let resumed = service
        .resume_incomplete_syncs(&ctx, None, ForceMode::None)
        .await
        .expect("resume must succeed");

    assert!(
        resumed.session_ids.is_empty(),
        "a completed repository is not resumed; asking for that is what POST /sync is for"
    );
}

#[tokio::test]
async fn one_tenant_cannot_resume_another_tenants_repository() {
    let owner = common::caller_in(Uuid::new_v4());
    let (service, mut pump) = service_for().await;

    service
        .enqueue_sync(&owner, OWNER, NAME, None, ForceMode::None, None)
        .await
        .expect("the sync must queue");
    let stopped = CancellationToken::new();
    stopped.cancel();
    assert_eq!(pump.drain_under(&service, &stopped).await, 1);

    let stranger = common::caller_in(Uuid::new_v4());
    let resumed = service
        .resume_incomplete_syncs(&stranger, None, ForceMode::None)
        .await
        .expect("resume must succeed");

    assert!(
        resumed.session_ids.is_empty(),
        "the interrupted repository belongs to another tenant"
    );
}

/// The fixture fake with a listing that carries a page-one `ETag`, and one
/// refinement that fails the first time it is asked.
struct ListingWithEtag {
    inner: common::FakeGithub,
    etag: &'static str,
    fail_first_refine: AtomicBool,
}

#[async_trait]
impl GithubPort for ListingWithEtag {
    async fn get_issues_page(
        &self,
        repo: RepoRef<'_>,
        state: ListingState,
        since: Option<chrono::DateTime<chrono::Utc>>,
        next_url: Option<&str>,
        options: &FetchOptions,
    ) -> Result<IssueListing, DomainError> {
        let mut listing = self
            .inner
            .get_issues_page(repo, state, since, next_url, options)
            .await?;
        if next_url.is_none() {
            listing.stage_etag = Some(("/issues".to_owned(), self.etag.to_owned()));
        }
        Ok(listing)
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
        if self.fail_first_refine.swap(false, Ordering::SeqCst) {
            return Err(DomainError::internal("GitHub answered 502 once"));
        }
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

#[tokio::test]
async fn a_refinement_left_pending_is_finished_by_the_next_sync_even_when_the_listing_did_not_change()
 {
    let ctx = common::caller_in(Uuid::new_v4());
    let service = common::service_with_github(
        common::inmem_db().await,
        "https://api.github.com",
        Arc::new(ListingWithEtag {
            inner: common::FakeGithub {
                result: Some(common::fetched_repository()),
            },
            etag: "W/\"issues-page-one\"",
            fail_first_refine: AtomicBool::new(true),
        }),
    );
    let mut pump = common::SyncPump::take(&service).await;

    let first = service
        .enqueue_sync(&ctx, OWNER, NAME, None, ForceMode::None, None)
        .await
        .expect("the first sync must queue");
    assert_eq!(pump.drain(&service).await, 1);
    let failed = service
        .get_session(&ctx, first.session_id)
        .await
        .expect("the first session must exist");
    assert_eq!(
        failed.status,
        SessionStatus::Failed,
        "one refinement failed, so the run did"
    );

    let second = service
        .enqueue_sync(&ctx, OWNER, NAME, None, ForceMode::None, None)
        .await
        .expect("the second sync must queue");
    assert_eq!(pump.drain(&service).await, 1);
    let finished = service
        .get_session(&ctx, second.session_id)
        .await
        .expect("the second session must exist");
    assert_eq!(finished.status, SessionStatus::Complete);
    let summary: SyncSummary = serde_json::from_str(
        finished
            .summary_json
            .as_deref()
            .expect("a complete run carries a summary"),
    )
    .expect("the summary must parse");
    assert_eq!(
        summary.issue_reactions_synced, 1,
        "the issue the first run left pending must be refined now, even though \
         page one of the listing did not change"
    );
}
