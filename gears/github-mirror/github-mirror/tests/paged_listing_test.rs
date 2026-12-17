#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use github_mirror::domain::error::DomainError;
use github_mirror::domain::ports::github::{
    CommitListing, DeclaredCounts, FetchOptions, FetchedRepository, ForceMode, GithubPort,
    IssueListing, ListingCompleteness, PullListing, RepoRef,
};
use github_mirror::domain::repo::{
    ArtifactRecord, BranchRecord, CheckRunRecord, CommitFileRecord, CommitRecord,
    CommitStatusRecord, ContributorRecord, DeploymentRecord, IssueReactionRecord, IssueRecord,
    IssueTimelineEventRecord, LabelRecord, ListingFilter, MilestoneRecord, PageWindow,
    PullRequestCommitRecord, PullRequestFileRecord, PullRequestRecord, ReleaseRecord, RepoRecord,
    ReviewRecord, ReviewThreadRecord, SyncWatermarkRepository, TagRecord, WorkflowJobRecord,
    WorkflowRecord, WorkflowRunRecord,
};
use github_mirror::infra::storage::sea_orm_repo::SeaOrmSyncWatermarkRepository;
use toolkit_db::{DBProvider, DbError};
use toolkit_security::AccessScope;
use uuid::Uuid;

const OWNER: &str = "rust-lang";
const NAME: &str = "rust";
const REPO_ID: i64 = 42;
const PAGE_ONE_ETAG: &str = "W/\"issues-page-one\"";
const PAGE_TWO: &str = "https://api.github.com/repositories/42/issues?page=2";
const PAGE_THREE: &str = "https://api.github.com/repositories/42/issues?page=3";
const PAGE_FOUR: &str = "https://api.github.com/repositories/42/issues?page=4";

fn four_open_issues() -> FetchedRepository {
    let mut fixture = common::fetched_repository();
    let template = fixture.issues[0].clone();
    fixture.issues = (0..4i64)
        .map(|offset| IssueRecord {
            id: 100 + offset,
            number: 11 + offset,
            updated_at: format!("2026-08-2{offset}T00:00:00Z"),
            ..template.clone()
        })
        .collect();
    fixture
}

type Pager = fn(Option<&str>, IssueListing) -> Result<IssueListing, DomainError>;

/// The fixture fake, but the issues listing is cut into pages by `pager`.
struct PagedIssues {
    inner: common::FakeGithub,
    pager: Pager,
    cursors_seen: Mutex<Vec<Option<String>>>,
    room_asked: Mutex<Option<u32>>,
    batch_sizes: Mutex<Vec<Option<u32>>>,
    refined: Mutex<Vec<i64>>,
}

impl PagedIssues {
    fn new(pager: Pager) -> Self {
        Self {
            inner: common::FakeGithub {
                result: Some(four_open_issues()),
            },
            pager,
            cursors_seen: Mutex::new(Vec::new()),
            room_asked: Mutex::new(None),
            batch_sizes: Mutex::new(Vec::new()),
            refined: Mutex::new(Vec::new()),
        }
    }
}

/// Two pages: the first half with a `next` cursor, then the second half plus
/// a repeat of a page-one issue, as GitHub does when the list shifts under the
/// walk.
fn two_pages(page_from: Option<&str>, mut full: IssueListing) -> Result<IssueListing, DomainError> {
    let second = full.issues.split_off(full.issues.len().div_euclid(2));
    let first = std::mem::take(&mut full.issues);
    match page_from {
        None => Ok(IssueListing {
            issues: first,
            comments: Vec::new(),
            issue_events: Vec::new(),
            contributors: Vec::new(),
            complete: ListingCompleteness::none(),
            stage_etag: Some(("/issues".to_owned(), PAGE_ONE_ETAG.to_owned())),
            unchanged: false,
            swept_to_end: false,
            next_url: Some(PAGE_TWO.to_owned()),
            after_next_url: None,
        }),
        Some(PAGE_TWO) => {
            let mut issues = second;
            issues.push(first[0].clone());
            Ok(IssueListing {
                issues,
                stage_etag: Some(("/issues".to_owned(), "W/\"not-page-one\"".to_owned())),
                unchanged: false,
                swept_to_end: true,
                next_url: None,
                ..full
            })
        }
        Some(other) => Err(DomainError::internal(format!(
            "the walk asked for a page nobody handed out: {other}"
        ))),
    }
}

fn four_pages(
    page_from: Option<&str>,
    mut full: IssueListing,
) -> Result<IssueListing, DomainError> {
    let (index, next_url, after_next_url) = match page_from {
        None => (0, Some(PAGE_TWO), Some(PAGE_THREE)),
        Some(PAGE_TWO) => (1, Some(PAGE_THREE), Some(PAGE_FOUR)),
        Some(PAGE_THREE) => (2, Some(PAGE_FOUR), None),
        Some(PAGE_FOUR) => (3, None, None),
        Some(other) => {
            return Err(DomainError::internal(format!(
                "the walk asked for a page nobody handed out: {other}"
            )));
        }
    };
    Ok(IssueListing {
        issues: vec![full.issues.remove(index)],
        comments: Vec::new(),
        issue_events: Vec::new(),
        contributors: Vec::new(),
        stage_etag: page_from
            .is_none()
            .then(|| ("/issues".to_owned(), PAGE_ONE_ETAG.to_owned())),
        unchanged: false,
        swept_to_end: next_url.is_none(),
        next_url: next_url.map(ToOwned::to_owned),
        after_next_url: after_next_url.map(ToOwned::to_owned),
        ..full
    })
}

#[async_trait]
impl GithubPort for PagedIssues {
    async fn get_issues_page(
        &self,
        repo: RepoRef<'_>,
        state: &str,
        since: Option<chrono::DateTime<chrono::Utc>>,
        next_url: Option<&str>,
        options: &FetchOptions,
    ) -> Result<IssueListing, DomainError> {
        let room = self.room_asked.lock().unwrap().take();
        self.batch_sizes.lock().unwrap().push(room);
        self.cursors_seen
            .lock()
            .unwrap()
            .push(next_url.map(ToOwned::to_owned));
        let full = self
            .inner
            .get_issues_page(repo, state, since, next_url, options)
            .await?;
        (self.pager)(next_url, full)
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
        state: &str,
        since: Option<chrono::DateTime<chrono::Utc>>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<PullListing, DomainError> {
        self.inner
            .get_pull_requests_page(repo, state, since, page, options)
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
        since: Option<chrono::DateTime<chrono::Utc>>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<CommitListing, DomainError> {
        self.inner
            .get_commits_page(repo, since, page, options)
            .await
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
        self.refined.lock().unwrap().push(number);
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

    async fn wait_for_answer_room(
        &self,
        requests: u32,
        _options: &FetchOptions,
    ) -> Result<(), DomainError> {
        *self.room_asked.lock().unwrap() = Some(requests);
        Ok(())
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
async fn a_listing_walked_in_two_pages_keeps_one_state_across_them() {
    let tenant = Uuid::new_v4();
    let ctx = common::caller_in(tenant);
    let db = common::inmem_db().await;
    let github = Arc::new(PagedIssues::new(two_pages));
    let service = common::service_with_github(
        db.clone(),
        "https://api.github.com",
        Arc::clone(&github) as Arc<dyn GithubPort>,
    );
    let mut pump = common::SyncPump::take(&service).await;

    service
        .enqueue_sync(&ctx, OWNER, NAME, None, ForceMode::None, None)
        .await
        .expect("the sync must queue");
    assert_eq!(pump.drain(&service).await, 1);

    assert_eq!(
        *github.cursors_seen.lock().unwrap(),
        [None, Some(PAGE_TWO.to_owned())],
        "page two is fetched from the cursor page one handed back, then the walk stops"
    );

    let mut stored: Vec<i64> = service
        .list_issues(
            &ctx,
            OWNER,
            NAME,
            PageWindow::first(50),
            ListingFilter::default(),
        )
        .await
        .expect("issues must list")
        .0
        .items
        .iter()
        .map(|issue| issue.number)
        .collect();
    stored.sort_unstable();
    assert_eq!(stored, [11, 12, 13, 14]);

    let mut refined = github.refined.lock().unwrap().clone();
    refined.sort_unstable();
    assert_eq!(
        refined,
        [11, 12, 13, 14],
        "issue 11 came back on page two but is refined once: the swept set spans pages"
    );

    let watermark = SeaOrmSyncWatermarkRepository::new(Arc::new(DBProvider::<DbError>::new(db)))
        .find(&AccessScope::for_tenant(tenant), REPO_ID, "issues")
        .await
        .expect("the watermark must read")
        .expect("a sweep that reached the end leaves a watermark");
    assert_eq!(
        watermark.last_seen_updated_at.as_deref(),
        Some("2026-08-23T00:00:00Z"),
        "the high-water mark takes in the newest issue of every page"
    );
    assert_eq!(
        watermark.stage_etags.get("/issues").map(String::as_str),
        Some(PAGE_ONE_ETAG),
        "the validator kept is page one's, not the last page's"
    );
}

#[tokio::test]
async fn issue_pages_are_fetched_one_at_a_time_along_next_url() {
    let tenant = Uuid::new_v4();
    let ctx = common::caller_in(tenant);
    let db = common::inmem_db().await;
    let github = Arc::new(PagedIssues::new(four_pages));
    let service = common::service_with_github(
        db,
        "https://api.github.com",
        Arc::clone(&github) as Arc<dyn GithubPort>,
    );
    let mut pump = common::SyncPump::take(&service).await;

    service
        .enqueue_sync(&ctx, OWNER, NAME, None, ForceMode::None, None)
        .await
        .expect("the sync must queue");
    assert_eq!(pump.drain(&service).await, 1);

    assert_eq!(
        *github.cursors_seen.lock().unwrap(),
        [
            None,
            Some(PAGE_TWO.to_owned()),
            Some(PAGE_THREE.to_owned()),
            Some(PAGE_FOUR.to_owned()),
        ],
        "each page is fetched from the next_url the page before handed back"
    );
    assert_eq!(
        *github.batch_sizes.lock().unwrap(),
        [Some(1), Some(1), Some(1), Some(1)],
        "each issue page waits for room for itself alone, even when a page after next is known"
    );

    let mut stored: Vec<i64> = service
        .list_issues(
            &ctx,
            OWNER,
            NAME,
            PageWindow::first(50),
            ListingFilter::default(),
        )
        .await
        .expect("issues must list")
        .0
        .items
        .iter()
        .map(|issue| issue.number)
        .collect();
    stored.sort_unstable();
    assert_eq!(stored, [11, 12, 13, 14], "every page is saved");
}
