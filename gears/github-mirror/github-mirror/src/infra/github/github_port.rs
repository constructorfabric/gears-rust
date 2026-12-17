use async_trait::async_trait;
use chrono::{DateTime, Utc};
use toolkit_security::AccessScope;

use crate::domain::error::DomainError;
use crate::domain::ports::github::{
    CommitListing, DeclaredCounts, FetchOptions, GithubPort, IssueListing, Listing,
    ListingCompleteness, PullListing, RateLimitQuota, RepoRef,
};
use crate::domain::repo::{
    ArtifactRecord, BranchRecord, CheckRunRecord, CommitFileRecord, CommitRecord,
    CommitStatusRecord, ContributorRecord, DeploymentRecord, IssueReactionRecord,
    IssueTimelineEventRecord, LabelRecord, MilestoneRecord, PullRequestCommitRecord,
    PullRequestFileRecord, PullRequestRecord, ReleaseRecord, RepoRecord, ReviewRecord,
    ReviewThreadRecord, TagRecord, WorkflowJobRecord, WorkflowRecord, WorkflowRunRecord,
};

use super::github_json::{
    DerivedContributors, GhArtifactsPage, GhBranch, GhCheckRunsPage, GhComment, GhCommit,
    GhCommitComment, GhCommitDetail, GhCommitStatus, GhComparison, GhDeployment, GhIssue,
    GhIssueEvent, GhIssueReaction, GhLabel, GhMilestone, GhPullFile, GhPullRequest, GhRelease,
    GhRepository, GhReview, GhReviewComment, GhTag, GhWorkflowJobsPage, GhWorkflowRunsPage,
    GhWorkflowsPage, artifact_record, branch_record, check_run_record, comment_record,
    commit_comment_record, commit_file_record, commit_record, commit_status_record,
    deployment_record, derive_commit_people, derive_issue_people, derive_pull_people,
    issue_event_record, issue_reaction_record, issue_record, issue_timeline_record, label_record,
    milestone_record, pull_request_commit_record, pull_request_file_record, pull_request_record,
    release_record, repository_record, review_comment_record, review_record, review_thread_record,
    roles, tag_record, workflow_job_record, workflow_record, workflow_run_record,
};
use super::{
    FIRST_PAGE_SIZE, FetchedPage, GithubClient, older_than, updated_after_param, within_since,
};

/// The query text is fixed; `owner`, `name` and the pull number travel as
/// GraphQL variables so no request value is ever spliced into the query
/// string itself.
const REVIEW_THREADS_QUERY: &str = "query($owner: String!, $name: String!, $number: Int!, $first: Int!, $after: String) {      rateLimit { cost }      repository(owner: $owner, name: $name) {      pullRequest(number: $number) { reviewThreads(first: $first, after: $after) {      pageInfo { hasNextPage endCursor }      nodes { id isResolved isOutdated path line resolvedBy { login }      comments(first: 1) { totalCount } } } } } }";

/// A pull request with more review threads than one page holds is common on a
/// busy repository, and the walk stops at [`REVIEW_THREAD_PAGES`] pages so a
/// cursor GitHub never ends cannot keep one refinement going for ever.
const REVIEW_THREAD_PAGES: usize = 20;

const WORKFLOW_RUN_PAGES: usize = 10;

const ARTIFACT_PAGES: usize = 10;

fn review_threads_variables(
    owner: &str,
    name: &str,
    pull_number: i64,
    after: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "owner": owner,
        "name": name,
        "number": pull_number,
        "first": FIRST_PAGE_SIZE,
        "after": after,
    })
}

#[async_trait]
impl GithubPort for GithubClient {
    async fn wait_for_answer_room(
        &self,
        requests: u32,
        options: &FetchOptions,
    ) -> Result<(), DomainError> {
        self.wait_for_room(requests, options).await
    }

    async fn clear_cache(
        &self,
        scope: &AccessScope,
        tenant_id: uuid::Uuid,
        owner: &str,
        name: Option<&str>,
        repo_ids: &[i64],
    ) -> Result<u64, DomainError> {
        self.clear_cached_pages(scope, tenant_id, owner, name, repo_ids)
            .await
    }

    async fn expire_cache(
        &self,
        scope: &AccessScope,
        tenant_id: uuid::Uuid,
        fetched_before: DateTime<Utc>,
    ) -> Result<u64, DomainError> {
        self.expire_cached_pages(scope, tenant_id, fetched_before)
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
        self.cached_pages_size(scope, tenant_id, owner, name, repo_ids)
            .await
    }

    async fn rate_limit(&self) -> Result<Vec<RateLimitQuota>, DomainError> {
        self.fetch_rate_limit().await
    }

    async fn get_issues_page(
        &self,
        repo: RepoRef<'_>,
        state: &str,
        since: Option<DateTime<Utc>>,
        next_url: Option<&str>,
        options: &FetchOptions,
    ) -> Result<IssueListing, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = if let Some(next_url) = next_url {
            next_url.to_owned()
        } else {
            self.absolute(&format!(
                "/repos/{owner}/{name}/issues?state={state}&sort=updated&direction=desc&per_page={FIRST_PAGE_SIZE}{}",
                updated_after_param(since)
            ))
        };
        let fetched: FetchedPage<Vec<GhIssue>> = self.get_page(&url, options).await?;
        let contributors = derive_issue_people(repo_id, &fetched.parsed, &[]).into_records();
        let stage_etag = if next_url.is_none() {
            fetched.etag.map(|etag| ("/issues".to_owned(), etag))
        } else {
            None
        };
        let mut complete = ListingCompleteness::default();
        complete.set(
            Listing::Issues,
            state == "all" && since.is_none() && fetched.next_url.is_none(),
        );
        Ok(IssueListing {
            complete,
            issues: fetched
                .parsed
                .into_iter()
                .map(|i| issue_record(repo_id, i))
                .collect(),
            contributors,
            stage_etag,
            swept_to_end: fetched.next_url.is_none(),
            next_url: fetched.next_url,
            ..IssueListing::default()
        })
    }

    async fn get_issue_comments_page(
        &self,
        repo: RepoRef<'_>,
        since: Option<DateTime<Utc>>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<IssueListing, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = self.absolute(&format!(
            "/repos/{owner}/{name}/issues/comments?sort=updated&direction=desc&per_page={FIRST_PAGE_SIZE}{}&page={page}",
            updated_after_param(since)
        ));
        let fetched: FetchedPage<Vec<GhComment>> = self.get_page(&url, options).await?;
        let contributors = derive_issue_people(repo_id, &[], &fetched.parsed).into_records();
        let stage_etag = if page == 1 {
            fetched
                .etag
                .map(|etag| ("/issues/comments".to_owned(), etag))
        } else {
            None
        };
        let mut complete = ListingCompleteness::default();
        complete.set(
            Listing::Comments,
            since.is_none() && fetched.next_url.is_none(),
        );
        Ok(IssueListing {
            complete,
            comments: fetched
                .parsed
                .into_iter()
                .filter_map(|c| comment_record(repo_id, c))
                .collect(),
            contributors,
            stage_etag,
            swept_to_end: fetched.next_url.is_none(),
            ..IssueListing::default()
        })
    }

    async fn get_issue_events_page(
        &self,
        repo: RepoRef<'_>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<IssueListing, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = self.absolute(&format!(
            "/repos/{owner}/{name}/issues/events?per_page={FIRST_PAGE_SIZE}&page={page}"
        ));
        let fetched: FetchedPage<Vec<GhIssueEvent>> = self.get_page(&url, options).await?;
        let stage_etag = if page == 1 {
            fetched.etag.map(|etag| ("/issues/events".to_owned(), etag))
        } else {
            None
        };
        Ok(IssueListing {
            issue_events: fetched
                .parsed
                .into_iter()
                .map(|e| issue_event_record(repo_id, e))
                .collect(),
            stage_etag,
            swept_to_end: fetched.next_url.is_none(),
            ..IssueListing::default()
        })
    }

    async fn get_pull_requests_page(
        &self,
        repo: RepoRef<'_>,
        state: &str,
        since: Option<DateTime<Utc>>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<PullListing, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = self.absolute(&format!(
            "/repos/{owner}/{name}/pulls?state={state}&sort=updated&direction=desc&per_page={FIRST_PAGE_SIZE}&page={page}"
        ));
        let fetched: FetchedPage<Vec<GhPullRequest>> = self.get_page(&url, options).await?;
        let contributors = derive_pull_people(repo_id, &fetched.parsed, &[]).into_records();
        let stage_etag = if page == 1 {
            fetched.etag.map(|etag| ("/pulls".to_owned(), etag))
        } else {
            None
        };
        let records: Vec<PullRequestRecord> = fetched
            .parsed
            .into_iter()
            .map(|p| pull_request_record(repo_id, p))
            .collect();
        let all_older =
            !records.is_empty() && records.iter().all(|p| older_than(&p.updated_at, since));
        let last_page = fetched.next_url.is_none() || all_older;
        let mut complete = ListingCompleteness::default();
        complete.set(
            Listing::PullRequests,
            state == "all" && since.is_none() && last_page,
        );
        Ok(PullListing {
            complete,
            pull_requests: records
                .into_iter()
                .filter(|p| within_since(&p.state, &p.updated_at, options.since))
                .collect(),
            contributors,
            stage_etag,
            swept_to_end: last_page,
            ..PullListing::default()
        })
    }

    async fn get_pull_request_comments_page(
        &self,
        repo: RepoRef<'_>,
        since: Option<DateTime<Utc>>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<PullListing, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = self.absolute(&format!(
            "/repos/{owner}/{name}/pulls/comments?sort=updated&direction=desc&per_page={FIRST_PAGE_SIZE}{}&page={page}",
            updated_after_param(since)
        ));
        let fetched: FetchedPage<Vec<GhReviewComment>> = self.get_page(&url, options).await?;
        let contributors = derive_pull_people(repo_id, &[], &fetched.parsed).into_records();
        let stage_etag = if page == 1 {
            fetched
                .etag
                .map(|etag| ("/pulls/comments".to_owned(), etag))
        } else {
            None
        };
        let mut complete = ListingCompleteness::default();
        complete.set(
            Listing::ReviewComments,
            since.is_none() && fetched.next_url.is_none(),
        );
        let snippets = options.scope.collection.inline_comment_snippets;
        Ok(PullListing {
            complete,
            review_comments: fetched
                .parsed
                .into_iter()
                .filter_map(|c| review_comment_record(repo_id, c, snippets))
                .collect(),
            contributors,
            stage_etag,
            swept_to_end: fetched.next_url.is_none(),
            ..PullListing::default()
        })
    }

    async fn get_commits_page(
        &self,
        repo: RepoRef<'_>,
        since: Option<DateTime<Utc>>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<CommitListing, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = self.absolute(&format!(
            "/repos/{owner}/{name}/commits?per_page={FIRST_PAGE_SIZE}{}&page={page}",
            updated_after_param(since)
        ));
        let fetched: FetchedPage<Vec<GhCommit>> = self.get_page(&url, options).await?;
        let contributors = derive_commit_people(repo_id, &fetched.parsed, &[]).into_records();
        let head_sha = if page == 1 {
            fetched.parsed.first().map(|c| c.sha.clone())
        } else {
            None
        };
        let stage_etag = if page == 1 {
            fetched.etag.map(|etag| ("/commits".to_owned(), etag))
        } else {
            None
        };
        let mut complete = ListingCompleteness::default();
        complete.set(
            Listing::Commits,
            since.is_none() && fetched.next_url.is_none(),
        );
        Ok(CommitListing {
            complete,
            commits: fetched
                .parsed
                .into_iter()
                .map(|c| commit_record(repo_id, c))
                .collect(),
            contributors,
            stage_etag,
            head_sha,
            swept_to_end: fetched.next_url.is_none(),
            ..CommitListing::default()
        })
    }

    async fn get_commit_comments_page(
        &self,
        repo: RepoRef<'_>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<CommitListing, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = self.absolute(&format!(
            "/repos/{owner}/{name}/comments?per_page={FIRST_PAGE_SIZE}&page={page}"
        ));
        let fetched: FetchedPage<Vec<GhCommitComment>> = self.get_page(&url, options).await?;
        let contributors = derive_commit_people(repo_id, &[], &fetched.parsed).into_records();
        Ok(CommitListing {
            commit_comments: fetched
                .parsed
                .into_iter()
                .map(|c| commit_comment_record(repo_id, c))
                .collect(),
            contributors,
            swept_to_end: fetched.next_url.is_none(),
            ..CommitListing::default()
        })
    }

    async fn get_comparison_page(
        &self,
        repo: RepoRef<'_>,
        base: &str,
        head: &str,
        page: u32,
        options: &FetchOptions,
    ) -> Result<Option<CommitListing>, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = self.absolute(&format!(
            "/repos/{owner}/{name}/compare/{base}...{head}?per_page={FIRST_PAGE_SIZE}&page={page}"
        ));
        let fetched: FetchedPage<GhComparison> = match self.get_page(&url, options).await {
            Ok(fetched) => fetched,
            Err(DomainError::NotFound) => return Ok(None),
            Err(e) => return Err(e),
        };
        let GhComparison {
            status,
            total_commits,
            commits,
        } = fetched.parsed;
        let linear = matches!(status.as_str(), "ahead" | "identical");
        let cut_short = page == 1 && fetched.next_url.is_none() && total_commits > commits.len();
        if !linear || cut_short {
            return Ok(None);
        }
        let contributors = derive_commit_people(repo_id, &commits, &[]).into_records();
        Ok(Some(CommitListing {
            commits: commits
                .into_iter()
                .map(|c| commit_record(repo_id, c))
                .collect(),
            contributors,
            swept_to_end: fetched.next_url.is_none(),
            ..CommitListing::default()
        }))
    }

    async fn get_labels(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<LabelRecord>, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = format!("/repos/{owner}/{name}/labels?per_page={FIRST_PAGE_SIZE}");
        let (labels, _): (Vec<GhLabel>, bool) = self.get_json_all(&url, options).await?;
        Ok(labels
            .into_iter()
            .map(|l| label_record(repo_id, l))
            .collect())
    }

    async fn get_milestones(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<MilestoneRecord>, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = format!("/repos/{owner}/{name}/milestones?state=all&per_page={FIRST_PAGE_SIZE}");
        let (milestones, _): (Vec<GhMilestone>, bool) = self.get_json_all(&url, options).await?;
        Ok(milestones
            .into_iter()
            .map(|m| milestone_record(repo_id, m))
            .collect())
    }

    async fn get_releases(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<ReleaseRecord>, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = format!("/repos/{owner}/{name}/releases?per_page={FIRST_PAGE_SIZE}");
        let (releases, _): (Vec<GhRelease>, bool) = self.get_json_all(&url, options).await?;
        Ok(releases
            .into_iter()
            .map(|r| release_record(repo_id, r))
            .collect())
    }

    async fn get_branches(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<BranchRecord>, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = format!("/repos/{owner}/{name}/branches?per_page={FIRST_PAGE_SIZE}");
        let (branches, _): (Vec<GhBranch>, bool) = self.get_json_all(&url, options).await?;
        Ok(branches
            .into_iter()
            .map(|b| branch_record(repo_id, b))
            .collect())
    }

    async fn get_tags(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<TagRecord>, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = format!("/repos/{owner}/{name}/tags?per_page={FIRST_PAGE_SIZE}");
        let (tags, _): (Vec<GhTag>, bool) = self.get_json_all(&url, options).await?;
        Ok(tags.into_iter().map(|t| tag_record(repo_id, t)).collect())
    }

    async fn get_workflows(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<WorkflowRecord>, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = format!("/repos/{owner}/{name}/actions/workflows?per_page={FIRST_PAGE_SIZE}");
        let workflows = match self
            .get_json_all_wrapped(&url, options, |page: GhWorkflowsPage| page.workflows)
            .await
        {
            Ok(workflows) => workflows,
            Err(DomainError::NotFound | DomainError::AccessLost(_)) => Vec::new(),
            Err(error) => return Err(error),
        };
        Ok(workflows
            .into_iter()
            .map(|w| workflow_record(repo_id, w))
            .collect())
    }

    async fn get_newest_workflow_runs(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<WorkflowRunRecord>, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = format!("/repos/{owner}/{name}/actions/runs?per_page={FIRST_PAGE_SIZE}");
        let runs = self
            .get_json_newest_wrapped(
                &url,
                options,
                WORKFLOW_RUN_PAGES,
                |page: GhWorkflowRunsPage| page.workflow_runs,
            )
            .await?;
        Ok(runs
            .into_iter()
            .map(|w| workflow_run_record(repo_id, w))
            .collect())
    }

    async fn get_deployments(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<DeploymentRecord>, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = format!("/repos/{owner}/{name}/deployments?per_page={FIRST_PAGE_SIZE}");
        let (deployments, _): (Vec<GhDeployment>, bool) = self.get_json_all(&url, options).await?;
        Ok(deployments
            .into_iter()
            .map(|d| deployment_record(repo_id, d))
            .collect())
    }

    async fn get_newest_artifacts(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<ArtifactRecord>, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = format!("/repos/{owner}/{name}/actions/artifacts?per_page={FIRST_PAGE_SIZE}");
        let artifacts = match self
            .get_json_newest_wrapped(&url, options, ARTIFACT_PAGES, |page: GhArtifactsPage| {
                page.artifacts
            })
            .await
        {
            Ok(artifacts) => artifacts,
            Err(DomainError::NotFound | DomainError::AccessLost(_)) => Vec::new(),
            Err(error) => return Err(error),
        };
        Ok(artifacts
            .into_iter()
            .map(|a| artifact_record(repo_id, a))
            .collect())
    }

    async fn get_issue_reactions(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<Vec<IssueReactionRecord>, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url =
            format!("/repos/{owner}/{name}/issues/{number}/reactions?per_page={FIRST_PAGE_SIZE}");
        let (reactions, _): (Vec<GhIssueReaction>, bool) = self.get_json_all(&url, options).await?;
        Ok(reactions
            .into_iter()
            .map(|r| issue_reaction_record(repo_id, number, r))
            .collect())
    }

    async fn get_issue_timeline(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<Vec<IssueTimelineEventRecord>, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url =
            format!("/repos/{owner}/{name}/issues/{number}/timeline?per_page={FIRST_PAGE_SIZE}");
        let (entries, _): (Vec<serde_json::Value>, bool) = self.get_json_all(&url, options).await?;
        Ok(entries
            .iter()
            .enumerate()
            .map(|(position, entry)| issue_timeline_record(repo_id, number, position, entry))
            .collect())
    }

    async fn get_pull_request(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<(PullRequestRecord, DeclaredCounts), DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = format!("/repos/{owner}/{name}/pulls/{number}");
        let pull: GhPullRequest = self.get_json(&url, options).await?;
        let declared = DeclaredCounts {
            commits: pull.commits,
            files: pull.changed_files,
            review_comments: pull.review_comments,
        };
        Ok((pull_request_record(repo_id, pull), declared))
    }

    async fn get_pull_request_reviews(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<(Vec<ReviewRecord>, Vec<ContributorRecord>), DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url =
            format!("/repos/{owner}/{name}/pulls/{number}/reviews?per_page={FIRST_PAGE_SIZE}");
        let (page, _): (Vec<GhReview>, bool) = self.get_json_all(&url, options).await?;
        let mut reviewers = DerivedContributors::default();
        for review in &page {
            reviewers.track(
                repo_id,
                review.user.as_ref(),
                roles::REVIEWER,
                review.submitted_at.as_deref(),
            );
        }
        let reviews = page
            .into_iter()
            .map(|r| review_record(repo_id, number, r))
            .collect();
        Ok((reviews, reviewers.into_records()))
    }

    async fn get_pull_request_files(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<Vec<PullRequestFileRecord>, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = format!("/repos/{owner}/{name}/pulls/{number}/files?per_page={FIRST_PAGE_SIZE}");
        let (files, _): (Vec<GhPullFile>, bool) = self.get_json_all(&url, options).await?;
        Ok(files
            .into_iter()
            .map(|f| pull_request_file_record(repo_id, number, f))
            .collect())
    }

    async fn get_pull_request_commits(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<Vec<PullRequestCommitRecord>, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url =
            format!("/repos/{owner}/{name}/pulls/{number}/commits?per_page={FIRST_PAGE_SIZE}");
        let (commits, _): (Vec<GhCommit>, bool) = self.get_json_all(&url, options).await?;
        Ok(commits
            .into_iter()
            .map(|c| pull_request_commit_record(repo_id, number, c))
            .collect())
    }

    async fn get_review_threads(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<(Vec<ReviewThreadRecord>, bool), DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let mut review_threads = Vec::new();
        let mut after: Option<String> = None;
        let mut more_to_come = false;
        let mut complete = true;
        for page_number in 0..REVIEW_THREAD_PAGES {
            let answer = match self
                .post_graphql(
                    REVIEW_THREADS_QUERY,
                    review_threads_variables(owner, name, number, after.as_deref()),
                    options,
                )
                .await
            {
                Ok(answer) => answer,
                Err(DomainError::Cancelled) => return Err(DomainError::Cancelled),
                Err(e) => {
                    tracing::warn!(
                        repository = %format!("{owner}/{name}"),
                        pull = number,
                        error = %e.public_text(),
                        "could not read the pull request's review threads; the rest of \
                         the refinement stands and the next run tries again"
                    );
                    complete = false;
                    break;
                }
            };
            let partial = answer
                .get("errors")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|errors| !errors.is_empty());
            if partial {
                complete = false;
            }
            let page = &answer["data"]["repository"]["pullRequest"]["reviewThreads"];
            if let Some(nodes) = page["nodes"].as_array() {
                review_threads.extend(
                    nodes
                        .iter()
                        .filter_map(|node| review_thread_record(repo_id, number, node)),
                );
            }
            if !page["pageInfo"]["hasNextPage"].as_bool().unwrap_or(false) {
                break;
            }
            match page["pageInfo"]["endCursor"].as_str() {
                Some(cursor) => after = Some(cursor.to_owned()),
                None => break,
            }
            more_to_come = page_number + 1 == REVIEW_THREAD_PAGES;
        }
        if more_to_come {
            tracing::warn!(
                repository = %format!("{owner}/{name}"),
                pull = number,
                pages = REVIEW_THREAD_PAGES,
                stored = review_threads.len(),
                "the review-thread walk stopped at its page bound; later threads are missing"
            );
        }
        Ok((review_threads, complete && !more_to_come))
    }

    async fn get_commit(
        &self,
        repo: RepoRef<'_>,
        sha: &str,
        options: &FetchOptions,
    ) -> Result<(CommitRecord, Vec<CommitFileRecord>), DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url = format!("/repos/{owner}/{name}/commits/{sha}");
        let detail: GhCommitDetail = self.get_json(&url, options).await?;
        let mut commit = commit_record(repo_id, detail.base);
        if let Some(stats) = detail.stats {
            commit.additions = stats.additions;
            commit.deletions = stats.deletions;
        }
        let files = detail
            .files
            .into_iter()
            .map(|f| commit_file_record(repo_id, sha, f))
            .collect();
        Ok((commit, files))
    }

    async fn get_commit_statuses(
        &self,
        repo: RepoRef<'_>,
        sha: &str,
        options: &FetchOptions,
    ) -> Result<Vec<CommitStatusRecord>, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url =
            format!("/repos/{owner}/{name}/commits/{sha}/statuses?per_page={FIRST_PAGE_SIZE}");
        let (statuses, _): (Vec<GhCommitStatus>, bool) = self.get_json_all(&url, options).await?;
        Ok(statuses
            .into_iter()
            .map(|s| commit_status_record(repo_id, sha, s))
            .collect())
    }

    async fn get_commit_check_runs(
        &self,
        repo: RepoRef<'_>,
        sha: &str,
        options: &FetchOptions,
    ) -> Result<Vec<CheckRunRecord>, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url =
            format!("/repos/{owner}/{name}/commits/{sha}/check-runs?per_page={FIRST_PAGE_SIZE}");
        let checks = self
            .get_json_all_wrapped(&url, options, |page: GhCheckRunsPage| page.check_runs)
            .await?;
        Ok(checks
            .into_iter()
            .map(|c| check_run_record(repo_id, c))
            .collect())
    }

    async fn get_workflow_run_jobs(
        &self,
        repo: RepoRef<'_>,
        run_id: i64,
        options: &FetchOptions,
    ) -> Result<Vec<WorkflowJobRecord>, DomainError> {
        let RepoRef {
            owner,
            name,
            repo_id,
        } = repo;
        let url =
            format!("/repos/{owner}/{name}/actions/runs/{run_id}/jobs?per_page={FIRST_PAGE_SIZE}");
        let jobs = self
            .get_json_all_wrapped(&url, options, |page: GhWorkflowJobsPage| page.jobs)
            .await?;
        Ok(jobs
            .into_iter()
            .map(|j| workflow_job_record(repo_id, j))
            .collect())
    }

    async fn get_repository(
        &self,
        owner: &str,
        name: &str,
        options: &FetchOptions,
    ) -> Result<RepoRecord, DomainError> {
        let url = format!("/repos/{owner}/{name}");
        let repository: GhRepository = self.get_json(&url, options).await?;
        Ok(repository_record(repository))
    }
}
