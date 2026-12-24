#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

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
    ReviewThreadRecord, TagRecord, WorkflowJobRecord, WorkflowRecord, WorkflowRunRecord,
};
use github_mirror::domain::sync::MAX_REPAIR;
use github_mirror_sdk::{CountDrift, SyncSummary};
use toolkit_odata::ODataQuery;
use toolkit_security::AccessScope;
use uuid::Uuid;

const OWNER: &str = "rust-lang";
const NAME: &str = "rust";
const PULL: i64 = 12;

/// The fixture fake, but pull request 12 declares `declared` commits while
/// each refinement pass hands back only `stored_on_pass(pass)` of them, the
/// way a GitHub listing comes up short.
struct ShortPullWalk {
    inner: common::FakeGithub,
    declared: i64,
    stored_on_pass: fn(usize) -> usize,
    passes: Mutex<Vec<i64>>,
}

impl ShortPullWalk {
    fn new(declared: i64, stored_on_pass: fn(usize) -> usize) -> Arc<Self> {
        Arc::new(Self {
            inner: common::FakeGithub {
                result: Some(common::fetched_repository()),
            },
            declared,
            stored_on_pass,
            passes: Mutex::new(Vec::new()),
        })
    }

    fn passes_for(&self, number: i64) -> usize {
        self.passes
            .lock()
            .unwrap()
            .iter()
            .filter(|seen| **seen == number)
            .count()
    }
}

#[async_trait]
impl GithubPort for ShortPullWalk {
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
        self.passes.lock().unwrap().push(number);
        let (pull_request, mut declared) =
            self.inner.get_pull_request(repo, number, options).await?;
        if number == PULL {
            declared.commits = Some(self.declared);
        }
        Ok((pull_request, declared))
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
        let commits = self
            .inner
            .get_pull_request_commits(repo, number, options)
            .await?;
        if number != PULL {
            return Ok(commits);
        }
        let pass = self.passes_for(number) - 1;
        let template = commits
            .first()
            .cloned()
            .expect("the fixture gives pull 12 one commit to copy");
        Ok((0..(self.stored_on_pass)(pass))
            .map(|index| PullRequestCommitRecord {
                sha: format!("pc{index}"),
                ..template.clone()
            })
            .collect())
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

async fn sync_with(github: Arc<ShortPullWalk>) -> SyncSummary {
    let ctx = common::caller_in(Uuid::new_v4());
    let service = common::service_with_github(
        common::inmem_db().await,
        "https://api.github.com",
        Arc::clone(&github) as Arc<dyn GithubPort>,
    );
    let mut pump = common::SyncPump::take(&service).await;
    service
        .enqueue_sync(&ctx, OWNER, NAME, None, ForceMode::None, None)
        .await
        .expect("the sync must queue");
    assert_eq!(pump.drain(&service).await, 1);

    let sessions = service
        .list_sessions(&ctx, &ODataQuery::default())
        .await
        .expect("sessions must list");
    let session = &sessions.items[0];
    serde_json::from_str(
        session
            .summary_json
            .as_deref()
            .unwrap_or_else(|| panic!("the run must complete with a summary: {session:?}")),
    )
    .expect("the summary must parse")
}

#[tokio::test]
async fn a_walk_that_keeps_coming_up_short_is_repaired_up_to_the_bound_then_accepted() {
    let github = ShortPullWalk::new(5, |pass| pass + 1);

    let summary = sync_with(Arc::clone(&github)).await;

    assert_eq!(
        github.passes_for(PULL),
        1 + usize::try_from(MAX_REPAIR).unwrap(),
        "the first walk plus one repair per allowed attempt"
    );
    assert_eq!(
        summary.accepted_drift,
        vec![CountDrift {
            entity_type: "pull_request_commits".to_owned(),
            pull_number: PULL,
            expected: 5,
            stored: 4,
            passes: MAX_REPAIR,
        }],
        "the gap GitHub never closed is reported, with the last pass's count"
    );
}

#[tokio::test]
async fn a_gap_that_closes_on_the_repair_pass_leaves_no_drift() {
    let github = ShortPullWalk::new(2, |pass| pass + 1);

    let summary = sync_with(Arc::clone(&github)).await;

    assert_eq!(
        github.passes_for(PULL),
        2,
        "one short walk, one repair, done"
    );
    assert!(
        summary.accepted_drift.is_empty(),
        "{:?}",
        summary.accepted_drift
    );
}

#[tokio::test]
async fn a_gap_that_does_not_move_is_accepted_after_one_repair() {
    let github = ShortPullWalk::new(3, |_pass| 1);

    let summary = sync_with(Arc::clone(&github)).await;

    assert_eq!(
        github.passes_for(PULL),
        2,
        "a repair that changes nothing is not tried a third time"
    );
    assert_eq!(
        summary.accepted_drift,
        vec![CountDrift {
            entity_type: "pull_request_commits".to_owned(),
            pull_number: PULL,
            expected: 3,
            stored: 1,
            passes: 1,
        }]
    );
}
