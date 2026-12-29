#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use github_mirror::domain::error::DomainError;
use github_mirror::domain::ports::github::{
    CommitListing, DeclaredCounts, FetchOptions, ForceMode, GithubPort, IssueListing, ListingState,
    PullBatchEntry, PullListing, RepoRef,
};
use github_mirror::domain::repo::{
    ArtifactRecord, BranchRecord, CheckRunRecord, CommitFileRecord, CommitRecord,
    CommitStatusRecord, ContributorRecord, DeploymentRecord, IssueReactionRecord,
    IssueTimelineEventRecord, LabelRecord, MilestoneRecord, PullRequestCommitRecord,
    PullRequestFileRecord, PullRequestRecord, ReleaseRecord, RepoRecord, ReviewRecord,
    ReviewThreadRecord, SessionStatus, TagRecord, WorkflowJobRecord, WorkflowRecord,
    WorkflowRunRecord,
};
use toolkit_security::AccessScope;
use uuid::Uuid;

const OWNER: &str = "rust-lang";
const NAME: &str = "rust";

/// A GitHub that never answers, but does stop when asked. A run against it
/// only ends because the deadline ends it.
struct NeverAnswers;

#[async_trait]
impl GithubPort for NeverAnswers {
    async fn get_issues_page(
        &self,
        _repo: RepoRef<'_>,
        _state: ListingState,
        _since: Option<chrono::DateTime<chrono::Utc>>,
        _next_url: Option<&str>,
        _options: &FetchOptions,
    ) -> Result<IssueListing, DomainError> {
        unreachable!("discovery never finishes, so no listing is ever asked for")
    }

    async fn get_issue_comments_page(
        &self,
        _repo: RepoRef<'_>,
        _since: Option<chrono::DateTime<chrono::Utc>>,
        _page: u32,
        _options: &FetchOptions,
    ) -> Result<IssueListing, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_issue_events_page(
        &self,
        _repo: RepoRef<'_>,
        _page: u32,
        _options: &FetchOptions,
    ) -> Result<IssueListing, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_pull_requests_page(
        &self,
        _repo: RepoRef<'_>,
        _state: ListingState,
        _page: u32,
        _options: &FetchOptions,
    ) -> Result<PullListing, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_pull_request_comments_page(
        &self,
        _repo: RepoRef<'_>,
        _since: Option<chrono::DateTime<chrono::Utc>>,
        _page: u32,
        _options: &FetchOptions,
    ) -> Result<PullListing, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_commits_page(
        &self,
        _repo: RepoRef<'_>,
        _page: u32,
        _options: &FetchOptions,
    ) -> Result<CommitListing, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_commit_comments_page(
        &self,
        _repo: RepoRef<'_>,
        _page: u32,
        _options: &FetchOptions,
    ) -> Result<CommitListing, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_comparison_page(
        &self,
        _repo: RepoRef<'_>,
        _base: &str,
        _head: &str,
        _page: u32,
        _options: &FetchOptions,
    ) -> Result<Option<CommitListing>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_labels(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<LabelRecord>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_milestones(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<MilestoneRecord>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_releases(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<ReleaseRecord>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_branches(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<BranchRecord>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_tags(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<TagRecord>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_workflows(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<WorkflowRecord>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_newest_workflow_runs(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<WorkflowRunRecord>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_deployments(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<DeploymentRecord>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_newest_artifacts(
        &self,
        _repo: RepoRef<'_>,
        _options: &FetchOptions,
    ) -> Result<Vec<ArtifactRecord>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_issue_reactions(
        &self,
        _repo: RepoRef<'_>,
        _number: i64,
        _options: &FetchOptions,
    ) -> Result<Vec<IssueReactionRecord>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_issue_timeline(
        &self,
        _repo: RepoRef<'_>,
        _number: i64,
        _options: &FetchOptions,
    ) -> Result<Vec<IssueTimelineEventRecord>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_pull_request(
        &self,
        _repo: RepoRef<'_>,
        _number: i64,
        _options: &FetchOptions,
    ) -> Result<(PullRequestRecord, DeclaredCounts), DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_pull_request_batch(
        &self,
        _repo: RepoRef<'_>,
        _numbers: &[i64],
        _options: &FetchOptions,
    ) -> Result<HashMap<i64, PullBatchEntry>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_pull_request_reviews(
        &self,
        _repo: RepoRef<'_>,
        _number: i64,
        _options: &FetchOptions,
    ) -> Result<(Vec<ReviewRecord>, Vec<ContributorRecord>), DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_pull_request_files(
        &self,
        _repo: RepoRef<'_>,
        _number: i64,
        _options: &FetchOptions,
    ) -> Result<Vec<PullRequestFileRecord>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_pull_request_commits(
        &self,
        _repo: RepoRef<'_>,
        _number: i64,
        _options: &FetchOptions,
    ) -> Result<Vec<PullRequestCommitRecord>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_review_threads(
        &self,
        _repo: RepoRef<'_>,
        _number: i64,
        _options: &FetchOptions,
    ) -> Result<(Vec<ReviewThreadRecord>, bool), DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_commit(
        &self,
        _repo: RepoRef<'_>,
        _sha: &str,
        _options: &FetchOptions,
    ) -> Result<(CommitRecord, Vec<CommitFileRecord>), DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_commit_statuses(
        &self,
        _repo: RepoRef<'_>,
        _sha: &str,
        _options: &FetchOptions,
    ) -> Result<Vec<CommitStatusRecord>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_commit_check_runs(
        &self,
        _repo: RepoRef<'_>,
        _sha: &str,
        _options: &FetchOptions,
    ) -> Result<Vec<CheckRunRecord>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_workflow_run_jobs(
        &self,
        _repo: RepoRef<'_>,
        _run_id: i64,
        _options: &FetchOptions,
    ) -> Result<Vec<WorkflowJobRecord>, DomainError> {
        unreachable!("discovery never finishes")
    }

    async fn get_repository(
        &self,
        _owner: &str,
        _name: &str,
        options: &FetchOptions,
    ) -> Result<RepoRecord, DomainError> {
        options.cancel.cancelled().await;
        Err(DomainError::Cancelled)
    }

    async fn clear_cache(
        &self,
        _scope: &AccessScope,
        _tenant_id: uuid::Uuid,
        _owner: &str,
        _name: Option<&str>,
        _repo_ids: &[i64],
    ) -> Result<u64, DomainError> {
        unreachable!("this test never clears the cache")
    }

    async fn expire_cache(
        &self,
        _scope: &AccessScope,
        _tenant_id: uuid::Uuid,
        _fetched_before: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, DomainError> {
        Ok(0)
    }

    async fn cache_size(
        &self,
        _scope: &AccessScope,
        _tenant_id: uuid::Uuid,
        _owner: &str,
        _name: &str,
        _repo_ids: &[i64],
    ) -> Result<u64, DomainError> {
        Ok(0)
    }

    async fn rate_limit(
        &self,
    ) -> Result<Vec<github_mirror::domain::ports::github::RateLimitQuota>, DomainError> {
        Ok(Vec::new())
    }
}

/// The deadline is the only thing that ends a run which will not end itself.
/// It stops the work, waits for it to wind down, and records the run as
/// failed with a message naming the budget, so the session says why it ended
/// rather than simply stopping.
#[tokio::test]
async fn a_run_that_will_not_end_is_stopped_at_its_deadline() {
    let ctx = common::caller_in(Uuid::new_v4());
    // Real time, short: the database pool's own acquire timeout is a timer,
    // so a paused clock fires it at once and nothing gets a connection.
    let deadline = Duration::from_millis(300);
    let service = common::service_with_deadline(
        common::inmem_db().await,
        "https://api.github.com",
        Arc::new(NeverAnswers),
        common::enforcer(),
        deadline,
    );
    let mut pump = common::SyncPump::take(&service).await;

    let queued = service
        .enqueue_sync(&ctx, OWNER, NAME, None, ForceMode::None, None)
        .await
        .expect("the sync must queue");

    let started = std::time::Instant::now();
    assert_eq!(pump.drain(&service).await, 1, "the worker must run the job");

    assert!(
        started.elapsed() >= deadline,
        "the run must have been given its whole budget, waited {:?}",
        started.elapsed()
    );

    let session = service
        .get_session(&ctx, queued.session_id)
        .await
        .expect("the session must be readable");

    assert_eq!(
        session.status,
        SessionStatus::Failed,
        "a run stopped by its deadline failed; it was not interrupted by a shutdown"
    );
    let error = session.error.expect("a failed session carries its reason");
    assert!(
        error.contains("ran past its deadline") && error.contains(OWNER),
        "the reason must name the budget it passed: {error}"
    );
    assert_eq!(
        session.progress_percent, 100,
        "the run is over, whatever its outcome"
    );
}
