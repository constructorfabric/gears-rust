use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock};

use strum::IntoEnumIterator;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use tokio_util::sync::CancellationToken;
use toolkit_macros::domain_model;
use toolkit_security::AccessScope;

use crate::domain::error::DomainError;
use crate::domain::repo::{
    ArtifactRecord, BranchRecord, CheckRunRecord, CommentRecord, CommitCommentRecord,
    CommitFileRecord, CommitRecord, CommitStatusRecord, ContributorRecord, DeploymentRecord,
    IssueEventRecord, IssueReactionRecord, IssueRecord, IssueTimelineEventRecord, LabelRecord,
    MilestoneRecord, PullRequestCommitRecord, PullRequestFileRecord, PullRequestRecord,
    ReleaseRecord, RepoRecord, ReviewCommentRecord, ReviewRecord, ReviewThreadRecord, TagRecord,
    WorkflowJobRecord, WorkflowRecord, WorkflowRunRecord,
};
use crate::domain::scope::ScopeConfig;
use crate::domain::sync::telemetry::SessionTelemetry;

pub const SHARED_CACHE_PARTITION: uuid::Uuid = uuid::Uuid::nil();

/// How much of a sync ignores what earlier runs stored (PRD §5.2 force mode).
#[domain_model]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ForceMode {
    /// Watermarks, fingerprints and cached responses all apply.
    #[default]
    None,
    /// Walk every listing and refine every entity, but still send cached
    /// validators so unchanged pages cost no rate-limit units (`--force-full`).
    Full,
    /// `Full`, and fetch every page afresh with no cached validator (`--force`).
    All,
}

impl ForceMode {
    #[must_use]
    pub fn from_flags(force: bool, force_full: bool) -> Self {
        if force {
            Self::All
        } else if force_full {
            Self::Full
        } else {
            Self::None
        }
    }

    #[must_use]
    pub fn refetches_all(self) -> bool {
        self != Self::None
    }

    #[must_use]
    pub fn skips_cache(self) -> bool {
        self == Self::All
    }
}

/// Which items a listing returns, by state: GitHub's `state` query parameter.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListingState {
    All,
    Open,
}

impl std::fmt::Display for ListingState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::All => "all",
            Self::Open => "open",
        })
    }
}

/// One GitHub rate-limit pool, as `GET /rate_limit` reports it.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RateLimitQuota {
    /// `core`, `graphql`, `search`, and whatever else GitHub lists.
    pub resource: String,
    pub limit: u64,
    pub remaining: u64,
    pub used: u64,
    pub reset_at: Option<DateTime<Utc>>,
}

/// Everything one fetch needs beyond the repository's name.
#[domain_model]
#[derive(Debug, Clone)]
pub struct FetchOptions {
    /// Whose cache partition the conditional-request store reads and writes.
    pub tenant_id: uuid::Uuid,
    pub access_scope: AccessScope,
    /// Which object types and sub-resources to collect.
    pub scope: ScopeConfig,
    pub force: ForceMode,
    /// Oldest closed issue or pull request worth collecting (PRD &sect;5.4
    /// `--since`); open ones are always collected.
    pub since: Option<DateTime<Utc>>,
    /// The run's cancellation token: a request in flight and a back-off sleep
    /// both end as soon as it fires, so a shutdown does not wait out a
    /// rate-limit cooldown.
    pub cancel: CancellationToken,
    pub telemetry: Arc<SessionTelemetry>,
    pub public_repo: Arc<OnceLock<bool>>,
    /// Tasks in flight inside this run, when the caller narrows the gear's
    /// `max_concurrent_tasks` for it.
    pub max_concurrent_tasks: Option<std::num::NonZeroUsize>,
}

/// A top-level listing the sync can reconcile deletions for.
///
/// One variant per family `reconcile_stale` deletes from: that match is
/// exhaustive, so a family added here has to be given a delete before the
/// crate compiles again. `EnumIter` supplies the iteration, so there is no
/// hand-written list to keep in step with the variants either.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, strum::EnumIter)]
pub enum Listing {
    Issues,
    PullRequests,
    Commits,
    Comments,
    ReviewComments,
    Labels,
    Milestones,
    Releases,
    Branches,
    Tags,
}

/// Which top-level listings a fetch walked to their final page.
///
/// Deletion reconciliation may only run against a listing that is provably
/// complete: "absent from a truncated page" says nothing about existence. A
/// listing counts as complete when the client followed `rel="next"` until it
/// stopped appearing - not when the walk stopped because the page cap was
/// reached or the sync scope switched that family off.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ListingCompleteness {
    /// The listings that were read to the end. Keyed by [`Listing`] so it
    /// cannot drift out of step with the families themselves.
    complete: HashSet<Listing>,
}

impl ListingCompleteness {
    /// Nothing complete - the safe default, since it reconciles nothing.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// Every listing complete — what a fake in tests reports.
    #[must_use]
    pub fn all_complete() -> Self {
        Self {
            complete: Listing::iter().collect(),
        }
    }

    /// Record whether `listing` was walked to its final page.
    pub fn set(&mut self, listing: Listing, complete: bool) {
        if complete {
            self.complete.insert(listing);
        } else {
            self.complete.remove(&listing);
        }
    }

    /// Whether `listing` may be reconciled against.
    #[must_use]
    pub fn is_complete(&self, listing: Listing) -> bool {
        self.complete.contains(&listing)
    }

    /// Fold another family's flags in: a listing is complete if either side
    /// walked it to the end.
    pub fn absorb(&mut self, other: &Self) {
        self.complete.extend(other.complete.iter().copied());
    }
}

/// What indexing the issue family lists: the repo-wide issue, comment and
/// event listings, plus the people seen in them (PRD §5.2 derivation).
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IssueListing {
    pub complete: ListingCompleteness,
    pub issues: Vec<IssueRecord>,
    pub comments: Vec<CommentRecord>,
    pub issue_events: Vec<IssueEventRecord>,
    pub contributors: Vec<ContributorRecord>,
    pub stage_etag: Option<(String, String)>,
    /// The issues walk reached its last page. Unlike `complete`, this stays
    /// true when an `updated_after` bound narrowed the walk: everything asked for was
    /// seen, which is what advancing the watermark needs, even though
    /// reconciliation cannot trust a narrowed walk.
    pub swept_to_end: bool,
    /// Where the next issues page is, or `None` once the last page has been
    /// served. Opaque to the caller, which passes it back as `next_url` to
    /// `get_issues_page` to get the page after this one.
    pub next_url: Option<String>,
}

/// The per-issue sub-resources: reactions and the timeline.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IssueDetail {
    pub issue_number: i64,
    pub reactions: Vec<IssueReactionRecord>,
    pub timeline: Option<Vec<IssueTimelineEventRecord>>,
}

/// What indexing the pull-request family lists.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PullListing {
    pub complete: ListingCompleteness,
    pub pull_requests: Vec<PullRequestRecord>,
    pub review_comments: Vec<ReviewCommentRecord>,
    pub contributors: Vec<ContributorRecord>,
    pub stage_etag: Option<(String, String)>,
    /// The pull-request walk reached its last page; see
    /// [`IssueListing::swept_to_end`].
    pub swept_to_end: bool,
}

/// One pull request refined: the detail record (which, unlike the listing
/// entry, carries the line counts) and everything hanging off it.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullDetail {
    pub pull_request: PullRequestRecord,
    pub reviews: Vec<ReviewRecord>,
    pub files: Vec<PullRequestFileRecord>,
    pub commits: Vec<PullRequestCommitRecord>,
    pub review_threads: Vec<ReviewThreadRecord>,
    /// Whether the review-thread walk finished. Threads are the one part of a
    /// pull that only GraphQL serves, so a refusal there leaves the rest of
    /// the refinement usable; `false` says the pull is not fully refined and
    /// the next run must come back to it.
    pub review_threads_complete: bool,
    /// What GitHub says the pull request holds, when the payload reports it.
    pub declared: DeclaredCounts,
    /// People seen reviewing; the review objects do not survive the mapping
    /// to `ReviewRecord`, so they are harvested here.
    pub contributors: Vec<ContributorRecord>,
}

/// One pull request of a batched read.
///
/// `None` in `reviews`, `commits` or `review_threads` means the batch does not
/// hold that part whole, so the caller reads it on its own. It does not mean
/// the pull request has none: that is an empty list.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullBatchEntry {
    pub updated_at: String,
    pub lines_added: i64,
    pub lines_removed: i64,
    pub comments_count: i64,
    pub declared: DeclaredCounts,
    pub reviews: Option<(Vec<ReviewRecord>, Vec<ContributorRecord>)>,
    pub commits: Option<Vec<PullRequestCommitRecord>>,
    pub review_threads: Option<Vec<ReviewThreadRecord>>,
}

/// What indexing the commit family lists.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommitListing {
    pub complete: ListingCompleteness,
    pub commits: Vec<CommitRecord>,
    pub commit_comments: Vec<CommitCommentRecord>,
    pub contributors: Vec<ContributorRecord>,
    pub stage_etag: Option<(String, String)>,
    pub head_sha: Option<String>,
    /// The commits walk reached its last page, bounded or not; see
    /// [`IssueListing::swept_to_end`].
    pub swept_to_end: bool,
}

/// What a pull request payload says it holds, for the completeness check.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DeclaredCounts {
    pub commits: Option<i64>,
    pub files: Option<i64>,
    pub review_comments: Option<i64>,
}

/// One commit refined: the detail record (with its stats) plus files and CI.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitDetail {
    pub commit: CommitRecord,
    pub files: Vec<CommitFileRecord>,
    pub statuses: Vec<CommitStatusRecord>,
    pub check_runs: Vec<CheckRunRecord>,
}

/// The cheap repository-metadata listings, each behind its own scope flag.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MetadataListing {
    pub complete: ListingCompleteness,
    pub labels: Vec<LabelRecord>,
    pub milestones: Vec<MilestoneRecord>,
    pub releases: Vec<ReleaseRecord>,
    pub branches: Vec<BranchRecord>,
    pub tags: Vec<TagRecord>,
}

/// The GitHub Actions listings: workflows, workflow runs, deployments and
/// artifacts. Jobs are only reachable per run, so they come from
/// [`GithubPort::get_workflow_run_jobs`].
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ActionsListing {
    pub workflows: Vec<WorkflowRecord>,
    pub workflow_runs: Vec<WorkflowRunRecord>,
    pub deployments: Vec<DeploymentRecord>,
    pub artifacts: Vec<ArtifactRecord>,
}

/// Everything one full sync of a repository amounts to, in one value.
///
/// The sync itself no longer moves data in this shape — it runs one task per
/// listing and per entity — but a fake GitHub in tests still serves a repo
/// from one of these, slicing it per port call.
#[domain_model]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedRepository {
    pub repository: RepoRecord,
    /// Which listings below are complete and therefore safe to reconcile
    /// deletions against.
    pub complete: ListingCompleteness,
    pub issues: Vec<IssueRecord>,
    pub pull_requests: Vec<PullRequestRecord>,
    pub commits: Vec<CommitRecord>,
    pub comments: Vec<CommentRecord>,
    pub review_comments: Vec<ReviewCommentRecord>,
    pub reviews: Vec<ReviewRecord>,
    pub labels: Vec<LabelRecord>,
    pub milestones: Vec<MilestoneRecord>,
    pub releases: Vec<ReleaseRecord>,
    pub branches: Vec<BranchRecord>,
    pub contributors: Vec<ContributorRecord>,
    pub workflow_runs: Vec<WorkflowRunRecord>,
    pub pull_request_files: Vec<PullRequestFileRecord>,
    pub tags: Vec<TagRecord>,
    pub commit_files: Vec<CommitFileRecord>,
    pub review_threads: Vec<ReviewThreadRecord>,
    pub commit_comments: Vec<CommitCommentRecord>,
    pub issue_events: Vec<IssueEventRecord>,
    pub deployments: Vec<DeploymentRecord>,
    pub pull_request_commits: Vec<PullRequestCommitRecord>,
    pub commit_statuses: Vec<CommitStatusRecord>,
    pub workflow_jobs: Vec<WorkflowJobRecord>,
    pub issue_reactions: Vec<IssueReactionRecord>,
    pub check_runs: Vec<CheckRunRecord>,
    pub issue_timeline: Vec<IssueTimelineEventRecord>,
}

/// The repository a port call is about: `owner/name` for the request path
/// and GitHub's id for the rows the answer becomes.
#[domain_model]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RepoRef<'a> {
    pub owner: &'a str,
    pub name: &'a str,
    pub repo_id: i64,
}

/// Outbound port to GitHub's REST API (implemented in `infra/github`).
///
/// Every `get_*_page` method reads exactly one page and returns it, so a
/// listing of any size is walked and stored page by page and never held in
/// memory whole (`cpt-cf-github-mirror-fr-memory-efficiency`). The other
/// `get_*` methods read one object, or a list that is short by nature (a
/// repository's labels, one pull request's files), in full. The port calls
/// GitHub only when asked, and the worker never asks for an object type the
/// run's scope switched off.
///
/// # Errors
/// Every read answers `NotFound` when GitHub answers 404, `AccessLost` when
/// GitHub refuses the token (401/403), `Cancelled` when the run is cancelled,
/// and `Internal` for any other failure.
#[async_trait]
pub trait GithubPort: Send + Sync {
    /// Drop cached responses for one owner, or one `owner/name` repository,
    /// and report how many entries went (DESIGN §4 `clear_cache`). `repo_ids`
    /// are the GitHub ids of the repositories concerned: the pages GitHub
    /// links as `/repositories/{id}/...` are cached under that form and would
    /// otherwise survive the clear.
    ///
    /// # Errors
    /// Storage failures.
    async fn clear_cache(
        &self,
        scope: &AccessScope,
        tenant_id: uuid::Uuid,
        owner: &str,
        name: Option<&str>,
        repo_ids: &[i64],
    ) -> Result<u64, DomainError>;

    /// # Errors
    /// Storage failures.
    async fn expire_cache(
        &self,
        scope: &AccessScope,
        tenant_id: uuid::Uuid,
        fetched_before: DateTime<Utc>,
    ) -> Result<u64, DomainError>;

    /// Bytes the cache holds for one `owner/name` repository, matched exactly
    /// as `clear_cache` matches, so `status` can show what a clear would free.
    ///
    /// # Errors
    /// Storage failures.
    async fn cache_size(
        &self,
        scope: &AccessScope,
        tenant_id: uuid::Uuid,
        owner: &str,
        name: &str,
        repo_ids: &[i64],
    ) -> Result<u64, DomainError>;

    /// The token's quotas on every GitHub pool, `core` and `graphql` first,
    /// read live from `GET /rate_limit`, which GitHub does not charge for.
    ///
    /// # Errors
    /// `Internal` when GitHub cannot be reached or answers something else.
    async fn rate_limit(&self) -> Result<Vec<RateLimitQuota>, DomainError>;

    /// One page of `GET /repos/{owner}/{name}/issues` for `state`, newest
    /// update first, narrowed to issues updated since `since`. `next_url` is
    /// the page to read, taken from the page before; `None` reads page one.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_issues_page(
        &self,
        repo: RepoRef<'_>,
        state: ListingState,
        since: Option<DateTime<Utc>>,
        next_url: Option<&str>,
        options: &FetchOptions,
    ) -> Result<IssueListing, DomainError>;

    /// Page `page` of `GET /repos/{owner}/{name}/issues/comments`, newest
    /// update first, narrowed to comments updated since `since`.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_issue_comments_page(
        &self,
        repo: RepoRef<'_>,
        since: Option<DateTime<Utc>>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<IssueListing, DomainError>;

    /// Page `page` of `GET /repos/{owner}/{name}/issues/events`, newest
    /// first. GitHub takes no `since` here, so the caller decides when to stop.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_issue_events_page(
        &self,
        repo: RepoRef<'_>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<IssueListing, DomainError>;

    /// Page `page` of `GET /repos/{owner}/{name}/pulls` for `state`, newest
    /// update first. GitHub takes no `since` here, so the caller decides when
    /// to stop and which closed pulls to leave out.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_pull_requests_page(
        &self,
        repo: RepoRef<'_>,
        state: ListingState,
        page: u32,
        options: &FetchOptions,
    ) -> Result<PullListing, DomainError>;

    /// Page `page` of `GET /repos/{owner}/{name}/pulls/comments`, newest
    /// update first, narrowed to review comments updated since `since`.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_pull_request_comments_page(
        &self,
        repo: RepoRef<'_>,
        since: Option<DateTime<Utc>>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<PullListing, DomainError>;

    /// Page `page` of `GET /repos/{owner}/{name}/commits` on the default
    /// branch, newest first. Page one also carries the head SHA.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_commits_page(
        &self,
        repo: RepoRef<'_>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<CommitListing, DomainError>;

    /// Page `page` of `GET /repos/{owner}/{name}/comments`: the commit
    /// comments of the whole repository.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_commit_comments_page(
        &self,
        repo: RepoRef<'_>,
        page: u32,
        options: &FetchOptions,
    ) -> Result<CommitListing, DomainError>;

    /// Page `page` of `GET /repos/{owner}/{name}/compare/{base}...{head}`: the
    /// commits pushed since `base`. `None` when the two cannot be compared
    /// in a straight line (a force push, an unknown `base`, a list GitHub cut
    /// short), so the caller walks `/commits` instead.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_comparison_page(
        &self,
        repo: RepoRef<'_>,
        base: &str,
        head: &str,
        page: u32,
        options: &FetchOptions,
    ) -> Result<Option<CommitListing>, DomainError>;

    /// Every label of the repository: `GET /repos/{owner}/{name}/labels`, all pages.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_labels(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<LabelRecord>, DomainError>;

    /// Every milestone, open and closed: `GET /repos/{owner}/{name}/milestones`, all pages.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_milestones(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<MilestoneRecord>, DomainError>;

    /// Every release: `GET /repos/{owner}/{name}/releases`, all pages.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_releases(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<ReleaseRecord>, DomainError>;

    /// Every branch: `GET /repos/{owner}/{name}/branches`, all pages.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_branches(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<BranchRecord>, DomainError>;

    /// Every tag: `GET /repos/{owner}/{name}/tags`, all pages.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_tags(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<TagRecord>, DomainError>;

    /// Every workflow: `GET /repos/{owner}/{name}/actions/workflows`, all pages.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_workflows(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<WorkflowRecord>, DomainError>;

    /// The newest workflow runs: the first pages of
    /// `GET /repos/{owner}/{name}/actions/runs`, up to a fixed page cap.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_newest_workflow_runs(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<WorkflowRunRecord>, DomainError>;

    /// Every deployment: `GET /repos/{owner}/{name}/deployments`, all pages.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_deployments(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<DeploymentRecord>, DomainError>;

    /// The newest artifacts: the first pages of
    /// `GET /repos/{owner}/{name}/actions/artifacts`, up to a fixed page cap.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_newest_artifacts(
        &self,
        repo: RepoRef<'_>,
        options: &FetchOptions,
    ) -> Result<Vec<ArtifactRecord>, DomainError>;

    /// Every reaction on issue or pull request `number`:
    /// `GET /repos/{owner}/{name}/issues/{number}/reactions`, all pages.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_issue_reactions(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<Vec<IssueReactionRecord>, DomainError>;

    /// The timeline of issue `number`:
    /// `GET /repos/{owner}/{name}/issues/{number}/timeline`, all pages.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_issue_timeline(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<Vec<IssueTimelineEventRecord>, DomainError>;

    /// Pull request `number` in full (`GET /repos/{owner}/{name}/pulls/{number}`),
    /// with the line totals, and the counts GitHub declares for the
    /// completeness check.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_pull_request(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<(PullRequestRecord, DeclaredCounts), DomainError>;

    /// Pull requests `numbers` read in one GraphQL request, by number.
    ///
    /// A number missing from the answer is not an error and does not mean the
    /// pull request is gone: GitHub left it out or its part did not decode, and
    /// the caller reads that pull request on its own over REST.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read, when the request as a whole failed.
    /// Never an empty map instead: the caller asks for fewer pull requests at
    /// a time only after an error.
    async fn get_pull_request_batch(
        &self,
        repo: RepoRef<'_>,
        numbers: &[i64],
        options: &FetchOptions,
    ) -> Result<HashMap<i64, PullBatchEntry>, DomainError>;

    /// Every review of pull request `number`, and the people who wrote them:
    /// `GET /repos/{owner}/{name}/pulls/{number}/reviews`, all pages.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_pull_request_reviews(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<(Vec<ReviewRecord>, Vec<ContributorRecord>), DomainError>;

    /// Every file pull request `number` changes:
    /// `GET /repos/{owner}/{name}/pulls/{number}/files`, all pages.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_pull_request_files(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<Vec<PullRequestFileRecord>, DomainError>;

    /// Every commit of pull request `number`:
    /// `GET /repos/{owner}/{name}/pulls/{number}/commits`, all pages.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_pull_request_commits(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<Vec<PullRequestCommitRecord>, DomainError>;

    /// The review threads of pull request `number`, which only GraphQL
    /// serves, up to a fixed page cap. The flag is `false` when the walk did
    /// not finish, so the pull is not fully refined.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_review_threads(
        &self,
        repo: RepoRef<'_>,
        number: i64,
        options: &FetchOptions,
    ) -> Result<(Vec<ReviewThreadRecord>, bool), DomainError>;

    /// Commit `sha` in full (`GET /repos/{owner}/{name}/commits/{sha}`), with
    /// its stats and the files it changes.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_commit(
        &self,
        repo: RepoRef<'_>,
        sha: &str,
        options: &FetchOptions,
    ) -> Result<(CommitRecord, Vec<CommitFileRecord>), DomainError>;

    /// Every status of commit `sha`:
    /// `GET /repos/{owner}/{name}/commits/{sha}/statuses`, all pages.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_commit_statuses(
        &self,
        repo: RepoRef<'_>,
        sha: &str,
        options: &FetchOptions,
    ) -> Result<Vec<CommitStatusRecord>, DomainError>;

    /// Every check run of commit `sha`:
    /// `GET /repos/{owner}/{name}/commits/{sha}/check-runs`, all pages.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_commit_check_runs(
        &self,
        repo: RepoRef<'_>,
        sha: &str,
        options: &FetchOptions,
    ) -> Result<Vec<CheckRunRecord>, DomainError>;

    /// Every job of workflow run `run_id`:
    /// `GET /repos/{owner}/{name}/actions/runs/{run_id}/jobs`, all pages.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_workflow_run_jobs(
        &self,
        repo: RepoRef<'_>,
        run_id: i64,
        options: &FetchOptions,
    ) -> Result<Vec<WorkflowJobRecord>, DomainError>;

    /// The repository itself: `GET /repos/{owner}/{name}`.
    ///
    /// # Errors
    /// As for every [`GithubPort`] read.
    async fn get_repository(
        &self,
        owner: &str,
        name: &str,
        options: &FetchOptions,
    ) -> Result<RepoRecord, DomainError>;
}
