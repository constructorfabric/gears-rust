#![allow(clippy::unwrap_used, clippy::expect_used, clippy::too_many_lines)]

use github_mirror::domain::error::DomainError;
use github_mirror::domain::ports::github::{
    ActionsListing, CommitListing, FetchOptions, FetchedRepository, ForceMode, GithubPort,
    IssueListing, Listing, ListingCompleteness, MetadataListing, PullDetail, PullListing, RepoRef,
};
use github_mirror::domain::ports::telemetry_sink::TelemetrySink;
use github_mirror::domain::repo::{
    CheckRunRecord, CommitFileRecord, CommitRecord, CommitStatusRecord, ContributorRecord,
    IssueReactionRecord, IssueRecord, IssueTimelineEventRecord,
};
use github_mirror::domain::scope::{CollectionMode, ScopeConfig};
use github_mirror::domain::sync::{SessionTelemetry, TelemetryLine};
use github_mirror::infra::github::cache::{CacheKey, CachedResponse, HttpCache};
use github_mirror::infra::github::client::GithubClient;
use github_mirror::infra::github::compression::MAX_BODY_BYTES;
use httpmock::MockServer;
use serde_json::json;
use toolkit_security::AccessScope;
use toolkit_utils::SecretString;

/// An RFC3339 literal as the instant the mirror stores.
fn instant(raw: &str) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .expect("test timestamps must be valid RFC3339")
        .with_timezone(&chrono::Utc)
}

fn gh_repo_json() -> serde_json::Value {
    json!({
        "id": 42,
        "name": "rust",
        "full_name": "rust-lang/rust",
        "owner": { "login": "rust-lang" },
        "default_branch": "master",
        "private": false,
        "pushed_at": "2026-08-20T00:00:00Z",
        "stargazers_count": 100_000,
        "forks_count": 13_000,
        "clone_url": "https://github.com/rust-lang/rust.git",
        "description": "the compiler"
    })
}

fn gh_issues_json() -> serde_json::Value {
    json!([
        {
            "id": 1, "number": 11, "title": "an issue", "body": "text",
            "user": { "id": 71, "login": "alice", "type": "User",
                      "avatar_url": "https://avatars.githubusercontent.com/u/71",
                      "html_url": "https://github.com/alice" },
            "assignees": [ { "id": 73, "login": "carol", "type": "User" } ],
            "state": "open", "created_at": "2026-08-20T00:00:00Z",
            "updated_at": "2026-08-20T00:00:00Z", "closed_at": null,
            "html_url": "https://github.com/rust-lang/rust/issues/11"
        },
        {
            "id": 2, "number": 12, "title": "a pr shown as issue",
            "state": "open", "pull_request": {},
            "created_at": "2026-08-20T00:00:00Z",
            "updated_at": "2026-08-20T00:00:00Z"
        }
    ])
}

fn gh_pulls_json() -> serde_json::Value {
    json!([
        {
            "id": 3, "number": 13, "title": "a pr", "state": "open",
            "user": { "id": 75, "login": "erin", "type": "User" },
            "draft": true, "merged_at": null,
            "head": { "sha": "h1", "ref": "feature" },
            "base": { "sha": "b1", "ref": "master" },
            "html_url": "https://github.com/rust-lang/rust/pull/12",
            "created_at": "2026-08-20T00:00:00Z",
            "updated_at": "2026-08-20T00:00:00Z", "closed_at": null
        }
    ])
}

fn gh_commits_json() -> serde_json::Value {
    json!([
        {
            "sha": "c1",
            "commit": {
                "message": "first",
                "author": { "date": "2026-08-19T00:00:00Z" },
                "committer": { "date": "2026-08-19T00:00:00Z" }
            },
            "author": { "id": 71, "login": "alice", "type": "User" },
            "committer": { "id": 72, "login": "bob", "type": "User" }
        }
    ])
}

fn gh_comments_json() -> serde_json::Value {
    json!([
        {
            "id": 7,
            "user": { "id": 73, "login": "carol", "type": "User" },
            "body": "looks good",
            "created_at": "2026-08-20T00:00:00Z",
            "updated_at": "2026-08-20T00:00:00Z",
            "html_url": "https://github.com/rust-lang/rust/issues/11#issuecomment-7",
            "issue_url": "https://api.github.com/repos/rust-lang/rust/issues/11"
        }
    ])
}

fn gh_review_comments_json() -> serde_json::Value {
    json!([
        {
            "id": 21,
            "user": { "id": 74, "login": "dave", "type": "User" },
            "body": "rename this",
            "path": "src/lib.rs",
            "diff_hunk": "@@ -1 +1 @@",
            "in_reply_to_id": null,
            "commit_id": "h1",
            "created_at": "2026-08-20T00:00:00Z",
            "updated_at": "2026-08-20T00:00:00Z",
            "html_url": "https://github.com/rust-lang/rust/pull/13#discussion_r21",
            "pull_request_url": "https://api.github.com/repos/rust-lang/rust/pulls/13"
        }
    ])
}

fn gh_reviews_json() -> serde_json::Value {
    json!([
        {
            "id": 31,
            "user": { "id": 75, "login": "erin", "type": "User" },
            "state": "APPROVED",
            "body": "ship it",
            "commit_id": "h1",
            "submitted_at": "2026-08-20T00:00:00Z",
            "html_url": "https://github.com/rust-lang/rust/pull/13#pullrequestreview-31"
        }
    ])
}

fn gh_labels_json() -> serde_json::Value {
    json!([
        {
            "id": 41,
            "name": "bug",
            "color": "d73a4a",
            "default": true,
            "description": "Something is not working"
        }
    ])
}

fn gh_milestones_json() -> serde_json::Value {
    json!([
        {
            "id": 51,
            "number": 1,
            "title": "v1.0",
            "state": "open",
            "description": "first stable",
            "open_issues": 3,
            "closed_issues": 7,
            "due_on": "2026-09-30T00:00:00Z",
            "created_at": "2026-08-20T00:00:00Z",
            "updated_at": "2026-08-20T00:00:00Z",
            "closed_at": null,
            "html_url": "https://github.com/rust-lang/rust/milestone/1"
        }
    ])
}

fn gh_releases_json() -> serde_json::Value {
    json!([
        {
            "id": 61,
            "tag_name": "v1.0.0",
            "name": "First stable",
            "draft": false,
            "prerelease": false,
            "body": "changelog",
            "author": { "login": "erin" },
            "created_at": "2026-08-20T00:00:00Z",
            "published_at": "2026-08-20T00:00:00Z",
            "html_url": "https://github.com/rust-lang/rust/releases/tag/v1.0.0"
        }
    ])
}

fn gh_branches_json() -> serde_json::Value {
    json!([
        {
            "name": "master",
            "commit": { "sha": "c1" },
            "protected": true
        }
    ])
}

fn gh_workflow_runs_json() -> serde_json::Value {
    json!({
        "total_count": 1,
        "workflow_runs": [
            {
                "id": 81,
                "workflow_id": 8,
                "run_number": 300,
                "run_attempt": 2,
                "name": "CI",
                "event": "push",
                "status": "completed",
                "conclusion": "success",
                "head_branch": "master",
                "head_sha": "c1",
                "actor": { "login": "alice" },
                "created_at": "2026-08-20T00:00:00Z",
                "updated_at": "2026-08-20T00:00:00Z",
                "html_url": "https://github.com/rust-lang/rust/actions/runs/81"
            }
        ]
    })
}

fn gh_check_runs_json() -> serde_json::Value {
    json!({
        "total_count": 1,
        "check_runs": [
            {
                "id": 771,
                "head_sha": "c1",
                "name": "clippy",
                "status": "completed",
                "conclusion": "success",
                "started_at": "2026-08-20T00:00:00Z",
                "completed_at": "2026-08-20T00:03:00Z",
                "html_url": "https://github.com/rust-lang/rust/runs/771",
                "details_url": "https://ci.example.com/771",
                "check_suite": { "id": 900 },
                "app": { "slug": "github-actions", "name": "GitHub Actions" },
                "output": {
                    "title": "no warnings",
                    "summary": "clippy is happy",
                    "annotations_count": 0
                }
            }
        ]
    })
}

fn gh_issue_timeline_json() -> serde_json::Value {
    json!([
        {
            "event": "labeled",
            "actor": { "login": "kate" },
            "label": { "name": "bug" },
            "created_at": "2026-08-20T00:00:00Z"
        },
        {
            "event": "committed",
            "sha": "c1",
            "message": "fix it",
            "author": { "name": "Ivan", "date": "2026-08-20T01:00:00Z" }
        }
    ])
}

fn gh_issue_reactions_json() -> serde_json::Value {
    json!([
        {
            "id": 555,
            "content": "heart",
            "user": { "login": "kate" },
            "created_at": "2026-08-20T00:00:00Z"
        }
    ])
}

fn gh_workflow_jobs_json() -> serde_json::Value {
    json!({
        "total_count": 1,
        "jobs": [
            {
                "id": 910,
                "run_id": 81,
                "run_attempt": 2,
                "name": "build",
                "status": "completed",
                "conclusion": "success",
                "head_sha": "c1",
                "runner_name": "ubuntu-latest",
                "started_at": "2026-08-20T00:00:00Z",
                "completed_at": "2026-08-20T00:05:00Z",
                "html_url": "https://github.com/rust-lang/rust/actions/runs/81/job/910",
                "steps": [
                    { "name": "Checkout", "status": "completed", "conclusion": "success", "number": 1 }
                ]
            }
        ]
    })
}

fn gh_pull_files_json() -> serde_json::Value {
    json!([
        {
            "filename": "src/lib.rs",
            "status": "modified",
            "additions": 10,
            "deletions": 2,
            "changes": 12,
            "sha": "blob1"
        },
        {
            "filename": "README.md",
            "status": "renamed",
            "additions": 1,
            "deletions": 0,
            "changes": 1,
            "previous_filename": "README.rst",
            "sha": "blob2"
        }
    ])
}

fn gh_tags_json() -> serde_json::Value {
    json!([
        {
            "name": "v1.0.0",
            "commit": { "sha": "c1" }
        }
    ])
}

fn gh_commit_detail_json() -> serde_json::Value {
    json!({
        "sha": "c1",
        "commit": {
            "message": "first",
            "author": { "date": "2026-08-19T00:00:00Z" },
            "committer": { "date": "2026-08-19T00:00:00Z" }
        },
        "author": { "id": 71, "login": "alice", "type": "User" },
        "committer": { "id": 72, "login": "bob", "type": "User" },
        "stats": { "additions": 4, "deletions": 1, "total": 5 },
        "files": [
            {
                "filename": "src/lib.rs",
                "status": "modified",
                "additions": 4,
                "deletions": 1,
                "changes": 5,
                "sha": "blob9"
            }
        ]
    })
}

fn gh_review_threads_json() -> serde_json::Value {
    json!({
        "data": {
            "repository": {
                "pullRequest": {
                    "reviewThreads": {
                        "nodes": [
                            {
                                "id": "PRRT_thread1",
                                "isResolved": true,
                                "isOutdated": false,
                                "path": "src/lib.rs",
                                "line": 10,
                                "resolvedBy": { "login": "erin" },
                                "comments": { "totalCount": 3 }
                            }
                        ]
                    }
                }
            }
        }
    })
}

fn gh_commit_comments_json() -> serde_json::Value {
    json!([
        {
            "id": 91,
            "user": { "login": "frank" },
            "commit_id": "c1",
            "path": null,
            "position": null,
            "body": "nice commit",
            "created_at": "2026-08-20T00:00:00Z",
            "updated_at": "2026-08-20T00:00:00Z",
            "html_url": "https://github.com/rust-lang/rust/commit/c1#commitcomment-91"
        }
    ])
}

fn gh_issue_events_json() -> serde_json::Value {
    json!([
        {
            "id": 101,
            "event": "labeled",
            "actor": { "login": "grace" },
            "label": { "name": "bug" },
            "commit_id": null,
            "created_at": "2026-08-20T00:00:00Z",
            "issue": { "number": 11 }
        }
    ])
}

fn gh_deployments_json() -> serde_json::Value {
    json!([
        {
            "id": 111,
            "ref": "master",
            "sha": "c2",
            "environment": "production",
            "task": "deploy",
            "description": "ship",
            "creator": { "login": "heidi" },
            "created_at": "2026-08-20T00:00:00Z",
            "updated_at": "2026-08-20T00:00:00Z"
        }
    ])
}

fn gh_pull_commits_json() -> serde_json::Value {
    json!([
        {
            "sha": "pc1",
            "commit": {
                "message": "pr commit",
                "author": { "date": "2026-08-20T00:00:00Z" },
                "committer": { "date": "2026-08-20T00:00:00Z" }
            },
            "author": { "login": "ivan" },
            "committer": { "login": "ivan" }
        }
    ])
}

fn gh_commit_statuses_json() -> serde_json::Value {
    json!([
        {
            "id": 121,
            "state": "success",
            "context": "ci/build",
            "description": "build passed",
            "target_url": "https://ci.example.com/1",
            "creator": { "login": "judy" },
            "created_at": "2026-08-20T00:00:00Z",
            "updated_at": "2026-08-20T00:00:00Z"
        }
    ])
}

/// Fetch options for a test: a fresh tenant, no force, the given scope.
fn opts(scope: ScopeConfig) -> FetchOptions {
    let tenant_id = uuid::Uuid::new_v4();
    FetchOptions {
        tenant_id,
        access_scope: AccessScope::for_tenant(tenant_id),
        scope,
        force: ForceMode::None,
        since: None,
        cancel: tokio_util::sync::CancellationToken::new(),
        telemetry: std::sync::Arc::default(),
        public_repo: std::sync::Arc::default(),
        max_concurrent_tasks: None,
    }
}

/// The type default with timeline turned on, so every family the client maps
/// is exercised; a stock deployment leaves timeline off (PRD §5.2).
fn full_scope() -> ScopeConfig {
    let mut scope = github_mirror::config::GithubMirrorConfig::default().scope;
    scope.collection.timeline = CollectionMode::Open;
    scope
}

fn absorb_issue_page(all: &mut IssueListing, page: IssueListing) {
    all.complete.absorb(&page.complete);
    all.issues.extend(page.issues);
    all.comments.extend(page.comments);
    all.issue_events.extend(page.issue_events);
    all.contributors.extend(page.contributors);
    all.swept_to_end |= page.swept_to_end;
    if all.stage_etag.is_none() {
        all.stage_etag = page.stage_etag;
    }
}

async fn walk_issue_pages(
    client: &GithubClient,
    repo: RepoRef<'_>,
    state: &str,
    since: Option<chrono::DateTime<chrono::Utc>>,
    options: &FetchOptions,
    all: &mut IssueListing,
) -> Result<(), DomainError> {
    let mut next_url: Option<String> = None;
    loop {
        let mut page = client
            .get_issues_page(repo, state, since, next_url.as_deref(), options)
            .await?;
        next_url = page.next_url.take();
        absorb_issue_page(all, page);
        if next_url.is_none() {
            return Ok(());
        }
    }
}

/// Every page of the issue family, merged, the way the worker's loop sees it.
async fn walk_issues(
    client: &GithubClient,
    owner: &str,
    name: &str,
    repo_id: i64,
    updated_after: Option<chrono::DateTime<chrono::Utc>>,
    options: &FetchOptions,
) -> Result<IssueListing, DomainError> {
    let repo = RepoRef {
        owner,
        name,
        repo_id,
    };
    let stop_at = updated_after.max(options.since);
    let mut all = IssueListing::default();
    walk_issue_pages(client, repo, "all", stop_at, options, &mut all).await?;
    if options.since > updated_after {
        walk_issue_pages(client, repo, "open", updated_after, options, &mut all).await?;
    }
    let mut page_number = 1;
    loop {
        let page = client
            .get_issue_comments_page(repo, stop_at, page_number, options)
            .await?;
        let last_page = page.swept_to_end;
        absorb_issue_page(&mut all, page);
        if last_page {
            break;
        }
        page_number += 1;
    }
    page_number = 1;
    loop {
        let page = client
            .get_issue_events_page(repo, page_number, options)
            .await?;
        let all_older = !page.issue_events.is_empty()
            && page
                .issue_events
                .iter()
                .all(|e| stop_at.is_some_and(|bound| instant(&e.created_at) < bound));
        let last_page = page.swept_to_end || all_older;
        absorb_issue_page(&mut all, page);
        if last_page {
            return Ok(all);
        }
        page_number += 1;
    }
}

fn absorb_pull_page(all: &mut PullListing, page: PullListing) {
    all.complete.absorb(&page.complete);
    all.pull_requests.extend(page.pull_requests);
    all.review_comments.extend(page.review_comments);
    all.contributors.extend(page.contributors);
    all.swept_to_end |= page.swept_to_end;
    if all.stage_etag.is_none() {
        all.stage_etag = page.stage_etag;
    }
}

async fn walk_pull_pages(
    client: &GithubClient,
    repo: RepoRef<'_>,
    state: &str,
    since: Option<chrono::DateTime<chrono::Utc>>,
    options: &FetchOptions,
    all: &mut PullListing,
) -> Result<(), DomainError> {
    let mut page_number = 1;
    loop {
        let page = client
            .get_pull_requests_page(repo, state, since, page_number, options)
            .await?;
        let last_page = page.swept_to_end;
        absorb_pull_page(all, page);
        if last_page {
            return Ok(());
        }
        page_number += 1;
    }
}

async fn walk_pulls(
    client: &GithubClient,
    owner: &str,
    name: &str,
    repo_id: i64,
    updated_after: Option<chrono::DateTime<chrono::Utc>>,
    options: &FetchOptions,
) -> Result<PullListing, DomainError> {
    let repo = RepoRef {
        owner,
        name,
        repo_id,
    };
    let stop_at = updated_after.max(options.since);
    let mut all = PullListing::default();
    walk_pull_pages(client, repo, "all", stop_at, options, &mut all).await?;
    if options.since > updated_after {
        walk_pull_pages(client, repo, "open", updated_after, options, &mut all).await?;
    }
    let mut page_number = 1;
    loop {
        let page = client
            .get_pull_request_comments_page(repo, stop_at, page_number, options)
            .await?;
        let last_page = page.swept_to_end;
        absorb_pull_page(&mut all, page);
        if last_page {
            return Ok(all);
        }
        page_number += 1;
    }
}

fn absorb_commit_page(all: &mut CommitListing, page: CommitListing) {
    all.complete.absorb(&page.complete);
    all.commits.extend(page.commits);
    all.commit_comments.extend(page.commit_comments);
    all.contributors.extend(page.contributors);
    all.swept_to_end |= page.swept_to_end;
    if all.stage_etag.is_none() {
        all.stage_etag = page.stage_etag;
    }
}

async fn walk_commits(
    client: &GithubClient,
    owner: &str,
    name: &str,
    repo_id: i64,
    updated_after: Option<chrono::DateTime<chrono::Utc>>,
    options: &FetchOptions,
) -> Result<CommitListing, DomainError> {
    let repo = RepoRef {
        owner,
        name,
        repo_id,
    };
    let mut all = CommitListing::default();
    let mut page_number = 1;
    loop {
        let page = client
            .get_commits_page(repo, updated_after, page_number, options)
            .await?;
        let last_page = page.swept_to_end;
        absorb_commit_page(&mut all, page);
        if last_page {
            break;
        }
        page_number += 1;
    }
    page_number = 1;
    loop {
        let page = client
            .get_commit_comments_page(repo, page_number, options)
            .await?;
        let last_page = page.swept_to_end;
        absorb_commit_page(&mut all, page);
        if last_page {
            return Ok(all);
        }
        page_number += 1;
    }
}

async fn fetch_pull_detail(
    client: &GithubClient,
    repo: RepoRef<'_>,
    number: i64,
    options: &FetchOptions,
) -> Result<PullDetail, DomainError> {
    let (mut pull_request, declared) = client.get_pull_request(repo, number, options).await?;
    let (reviews, contributors) = client
        .get_pull_request_reviews(repo, number, options)
        .await?;
    let files = client.get_pull_request_files(repo, number, options).await?;
    if pull_request.lines_added == 0 {
        pull_request.lines_added = files.iter().map(|f| f.additions).sum();
    }
    if pull_request.lines_removed == 0 {
        pull_request.lines_removed = files.iter().map(|f| f.deletions).sum();
    }
    let commits = client
        .get_pull_request_commits(repo, number, options)
        .await?;
    let (review_threads, review_threads_complete) =
        client.get_review_threads(repo, number, options).await?;
    Ok(PullDetail {
        pull_request,
        reviews,
        files,
        commits,
        review_threads,
        review_threads_complete,
        declared,
        contributors,
    })
}

/// Everything the sync's tasks would fetch for one repository, gathered into
/// the one-value shape these tests assert on: the port is called the way the
/// phases call it — listings first, then one refinement per entity.
async fn fetch_repository(
    client: &GithubClient,
    owner: &str,
    name: &str,
    options: &FetchOptions,
) -> Result<FetchedRepository, DomainError> {
    let repository = client.get_repository(owner, name, options).await?;
    let repo_id = repository.id;
    let repo = RepoRef {
        owner,
        name,
        repo_id,
    };
    let objects = options.scope.objects;
    let collection = options.scope.collection;

    let issues = if objects.issues {
        walk_issues(client, owner, name, repo_id, None, options).await?
    } else {
        IssueListing::default()
    };
    let pulls = if objects.pull_requests {
        walk_pulls(client, owner, name, repo_id, None, options).await?
    } else {
        PullListing::default()
    };
    let commits = if objects.commits {
        walk_commits(client, owner, name, repo_id, None, options).await?
    } else {
        CommitListing::default()
    };
    let meta = fetch_metadata(client, repo, options).await?;
    let actions = fetch_actions(client, repo, options).await?;

    let mut complete = ListingCompleteness::none();
    for part in [
        &issues.complete,
        &pulls.complete,
        &commits.complete,
        &meta.complete,
    ] {
        complete.absorb(part);
    }
    let mut people: Vec<ContributorRecord> = Vec::new();
    people.extend(issues.contributors);
    people.extend(pulls.contributors);
    people.extend(commits.contributors);

    let (issue_reactions, issue_timeline) =
        fetch_issue_details(client, repo, &issues.issues, options).await?;

    let mut pull_requests = Vec::new();
    let (mut reviews, mut pull_request_files, mut pull_request_commits, mut review_threads) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for pull in &pulls.pull_requests {
        let detail = fetch_pull_detail(client, repo, pull.number, options).await?;
        pull_requests.push(detail.pull_request);
        reviews.extend(detail.reviews);
        pull_request_files.extend(detail.files);
        pull_request_commits.extend(detail.commits);
        review_threads.extend(detail.review_threads);
        people.extend(detail.contributors);
    }

    let with_ci = collection.actions != CollectionMode::None;
    let commit_details =
        fetch_commit_details(client, repo, &commits.commits, with_ci, options).await?;

    let mut workflow_jobs = Vec::new();
    if with_ci {
        for run in &actions.workflow_runs {
            workflow_jobs.extend(client.get_workflow_run_jobs(repo, run.id, options).await?);
        }
    }

    Ok(FetchedRepository {
        repository,
        complete,
        issues: issues.issues,
        pull_requests,
        commits: commit_details.records,
        comments: issues.comments,
        review_comments: pulls.review_comments,
        reviews,
        labels: meta.labels,
        milestones: meta.milestones,
        releases: meta.releases,
        branches: meta.branches,
        contributors: merge_people(people),
        workflow_runs: actions.workflow_runs,
        pull_request_files,
        tags: meta.tags,
        commit_files: commit_details.files,
        review_threads,
        commit_comments: commits.commit_comments,
        issue_events: issues.issue_events,
        deployments: actions.deployments,
        pull_request_commits,
        commit_statuses: commit_details.statuses,
        workflow_jobs,
        issue_reactions,
        check_runs: commit_details.check_runs,
        issue_timeline,
    })
}

async fn fetch_metadata(
    client: &GithubClient,
    repo: RepoRef<'_>,
    options: &FetchOptions,
) -> Result<MetadataListing, DomainError> {
    let objects = options.scope.objects;
    let mut meta = MetadataListing::default();
    if objects.labels {
        meta.labels = client.get_labels(repo, options).await?;
        meta.complete.set(Listing::Labels, true);
    }
    if objects.milestones {
        meta.milestones = client.get_milestones(repo, options).await?;
        meta.complete.set(Listing::Milestones, true);
    }
    if objects.releases {
        meta.releases = client.get_releases(repo, options).await?;
        meta.complete.set(Listing::Releases, true);
    }
    if objects.branches {
        meta.branches = client.get_branches(repo, options).await?;
        meta.complete.set(Listing::Branches, true);
        meta.tags = client.get_tags(repo, options).await?;
        meta.complete.set(Listing::Tags, true);
    }
    Ok(meta)
}

async fn fetch_actions(
    client: &GithubClient,
    repo: RepoRef<'_>,
    options: &FetchOptions,
) -> Result<ActionsListing, DomainError> {
    if !options.scope.objects.github_actions {
        return Ok(ActionsListing::default());
    }
    Ok(ActionsListing {
        workflows: client.get_workflows(repo, options).await?,
        workflow_runs: client.get_newest_workflow_runs(repo, options).await?,
        deployments: client.get_deployments(repo, options).await?,
        artifacts: client.get_newest_artifacts(repo, options).await?,
    })
}

async fn fetch_issue_details(
    client: &GithubClient,
    repo: RepoRef<'_>,
    issues: &[IssueRecord],
    options: &FetchOptions,
) -> Result<(Vec<IssueReactionRecord>, Vec<IssueTimelineEventRecord>), DomainError> {
    let collection = options.scope.collection;
    let (mut reactions, mut timeline) = (Vec::new(), Vec::new());
    for issue in issues {
        let open = issue.state == "open";
        if collection.reactions.includes(open) {
            reactions.extend(
                client
                    .get_issue_reactions(repo, issue.number, options)
                    .await?,
            );
        }
        if collection.timeline.includes(open) {
            timeline.extend(
                client
                    .get_issue_timeline(repo, issue.number, options)
                    .await?,
            );
        }
    }
    Ok((reactions, timeline))
}

#[derive(Default)]
struct CommitDetails {
    records: Vec<CommitRecord>,
    files: Vec<CommitFileRecord>,
    statuses: Vec<CommitStatusRecord>,
    check_runs: Vec<CheckRunRecord>,
}

async fn fetch_commit_details(
    client: &GithubClient,
    repo: RepoRef<'_>,
    commits: &[CommitRecord],
    with_ci: bool,
    options: &FetchOptions,
) -> Result<CommitDetails, DomainError> {
    let mut details = CommitDetails::default();
    for commit in commits {
        let (record, files) = client.get_commit(repo, &commit.sha, options).await?;
        details.records.push(record);
        details.files.extend(files);
        if with_ci {
            details.statuses.extend(
                client
                    .get_commit_statuses(repo, &commit.sha, options)
                    .await?,
            );
            details.check_runs.extend(
                client
                    .get_commit_check_runs(repo, &commit.sha, options)
                    .await?,
            );
        }
    }
    Ok(details)
}

/// One record per person across families: roles unioned and sorted, the
/// seen-at window widened, ordered by user id — what the writer's merge does.
fn merge_people(records: Vec<ContributorRecord>) -> Vec<ContributorRecord> {
    let mut by_user: std::collections::BTreeMap<i64, ContributorRecord> =
        std::collections::BTreeMap::new();
    for record in records {
        match by_user.entry(record.user_id) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(record);
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                let mine = slot.get_mut();
                for role in record.roles {
                    if !mine.roles.contains(&role) {
                        mine.roles.push(role);
                    }
                }
                mine.first_seen_at = match (mine.first_seen_at, record.first_seen_at) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                mine.last_seen_at = mine.last_seen_at.max(record.last_seen_at);
            }
        }
    }
    by_user
        .into_values()
        .map(|mut record| {
            record.roles.sort();
            record
        })
        .collect()
}

#[tokio::test]
async fn fetch_repository_maps_github_payloads_into_records() {
    let server = MockServer::start_async().await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust");
            then.status(200).json_body(gh_repo_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/issues");
            then.status(200).json_body(gh_issues_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/pulls");
            then.status(200).json_body(gh_pulls_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/pulls/13");
            then.status(200).json_body(gh_pulls_json()[0].clone());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/commits");
            then.status(200).json_body(gh_commits_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/issues/comments");
            then.status(200).json_body(gh_comments_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/pulls/comments");
            then.status(200).json_body(gh_review_comments_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/pulls/13/reviews");
            then.status(200).json_body(gh_reviews_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/pulls/13/files");
            then.status(200).json_body(gh_pull_files_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/pulls/13/commits");
            then.status(200).json_body(gh_pull_commits_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/labels");
            then.status(200).json_body(gh_labels_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/milestones");
            then.status(200).json_body(gh_milestones_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/releases");
            then.status(200).json_body(gh_releases_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/branches");
            then.status(200).json_body(gh_branches_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/tags");
            then.status(200).json_body(gh_tags_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/comments");
            then.status(200).json_body(gh_commit_comments_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/issues/events");
            then.status(200).json_body(gh_issue_events_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/deployments");
            then.status(200).json_body(gh_deployments_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("POST").path("/graphql");
            then.status(200).json_body(gh_review_threads_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/commits/c1");
            then.status(200).json_body(gh_commit_detail_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/commits/c1/statuses");
            then.status(200).json_body(gh_commit_statuses_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/commits/c1/check-runs");
            then.status(200).json_body(gh_check_runs_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/actions/runs");
            then.status(200).json_body(gh_workflow_runs_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/actions/workflows");
            then.status(200)
                .json_body(json!({ "total_count": 0, "workflows": [] }));
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/actions/artifacts");
            then.status(200)
                .json_body(json!({ "total_count": 0, "artifacts": [] }));
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/actions/runs/81/jobs");
            then.status(200).json_body(gh_workflow_jobs_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/issues/11/reactions");
            then.status(200).json_body(gh_issue_reactions_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/issues/12/reactions");
            then.status(200).json_body(json!([]));
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/issues/11/timeline");
            then.status(200).json_body(gh_issue_timeline_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/issues/12/timeline");
            then.status(200).json_body(json!([]));
        })
        .await;

    let client = GithubClient::new(server.base_url(), Some(SecretString::new("tok")))
        .expect("client must build");
    let fetched = fetch_repository(&client, "rust-lang", "rust", &opts(full_scope()))
        .await
        .expect("fetch must succeed");

    assert_eq!(fetched.repository.id, 42);
    assert_eq!(fetched.repository.owner, "rust-lang");
    assert_eq!(fetched.repository.full_name, "rust-lang/rust");
    assert_eq!(
        fetched.repository.clone_url.as_deref(),
        Some("https://github.com/rust-lang/rust.git")
    );
    assert_eq!(fetched.repository.stars, 100_000);

    assert_eq!(fetched.issues.len(), 2);
    assert!(!fetched.issues[0].is_pull_request);
    assert!(fetched.issues[1].is_pull_request);

    assert_eq!(fetched.pull_requests.len(), 1);
    assert!(fetched.pull_requests[0].draft);
    assert!(!fetched.pull_requests[0].merged);
    assert_eq!(fetched.pull_requests[0].head_sha.as_deref(), Some("h1"));
    assert_eq!(
        fetched.pull_requests[0].head_ref.as_deref(),
        Some("feature")
    );
    assert_eq!(fetched.pull_requests[0].base_ref.as_deref(), Some("master"));
    assert_eq!(
        fetched.pull_requests[0].html_url.as_deref(),
        Some("https://github.com/rust-lang/rust/pull/12")
    );

    assert_eq!(fetched.commits.len(), 1);
    assert_eq!(fetched.commits[0].sha, "c1");
    assert_eq!(fetched.commits[0].author_login.as_deref(), Some("alice"));
    assert_eq!(fetched.commits[0].committer_login.as_deref(), Some("bob"));
    assert_eq!(
        fetched.commits[0].committed_at.as_deref(),
        Some("2026-08-19T00:00:00Z")
    );

    assert_eq!(fetched.comments.len(), 1);
    assert_eq!(fetched.comments[0].issue_number, 11);
    assert_eq!(fetched.comments[0].author_login.as_deref(), Some("carol"));

    assert_eq!(fetched.review_comments.len(), 1);
    assert_eq!(fetched.review_comments[0].pull_number, 13);
    assert_eq!(
        fetched.review_comments[0].author_login.as_deref(),
        Some("dave")
    );
    assert_eq!(
        fetched.review_comments[0].path.as_deref(),
        Some("src/lib.rs")
    );

    assert_eq!(fetched.reviews.len(), 1);
    assert_eq!(fetched.reviews[0].pull_number, 13);
    assert_eq!(fetched.reviews[0].state, "APPROVED");
    assert_eq!(fetched.reviews[0].author_login.as_deref(), Some("erin"));

    assert_eq!(fetched.labels.len(), 1);
    assert_eq!(fetched.labels[0].name, "bug");
    assert!(fetched.labels[0].is_default);
    assert_eq!(
        fetched.labels[0].description.as_deref(),
        Some("Something is not working")
    );

    assert_eq!(fetched.milestones.len(), 1);
    assert_eq!(fetched.milestones[0].number, 1);
    assert_eq!(fetched.milestones[0].title, "v1.0");
    assert_eq!(fetched.milestones[0].open_issues, 3);
    assert_eq!(fetched.milestones[0].closed_issues, 7);

    assert_eq!(fetched.releases.len(), 1);
    assert_eq!(fetched.releases[0].tag_name, "v1.0.0");
    assert!(!fetched.releases[0].draft);
    assert_eq!(fetched.releases[0].author_login.as_deref(), Some("erin"));

    assert_eq!(fetched.branches.len(), 1);
    assert_eq!(fetched.branches[0].name, "master");
    assert_eq!(fetched.branches[0].commit_sha, "c1");
    assert!(fetched.branches[0].protected);

    assert_eq!(fetched.tags.len(), 1);
    assert_eq!(fetched.tags[0].name, "v1.0.0");
    assert_eq!(fetched.tags[0].commit_sha, "c1");

    assert_eq!(fetched.commit_files.len(), 1);
    assert_eq!(fetched.commit_files[0].commit_sha, "c1");
    assert_eq!(fetched.commit_files[0].filename, "src/lib.rs");
    assert_eq!(fetched.commits[0].additions, 4);
    assert_eq!(fetched.commits[0].deletions, 1);

    assert_eq!(fetched.commit_statuses.len(), 1);
    assert_eq!(fetched.commit_statuses[0].id, 121);
    assert_eq!(fetched.commit_statuses[0].commit_sha, "c1");
    assert_eq!(fetched.commit_statuses[0].context, "ci/build");
    assert_eq!(
        fetched.commit_statuses[0].creator_login.as_deref(),
        Some("judy")
    );

    assert_eq!(fetched.pull_request_commits.len(), 1);
    assert_eq!(fetched.pull_request_commits[0].pull_number, 13);
    assert_eq!(fetched.pull_request_commits[0].sha, "pc1");
    assert_eq!(
        fetched.pull_request_commits[0].author_login.as_deref(),
        Some("ivan")
    );

    assert_eq!(fetched.deployments.len(), 1);
    assert_eq!(fetched.deployments[0].id, 111);
    assert_eq!(fetched.deployments[0].environment, "production");
    assert_eq!(fetched.deployments[0].git_ref, "master");
    assert_eq!(
        fetched.deployments[0].creator_login.as_deref(),
        Some("heidi")
    );

    assert_eq!(fetched.issue_events.len(), 1);
    assert_eq!(fetched.issue_events[0].id, 101);
    assert_eq!(fetched.issue_events[0].issue_number, 11);
    assert_eq!(fetched.issue_events[0].event, "labeled");
    assert_eq!(fetched.issue_events[0].label_name.as_deref(), Some("bug"));

    assert_eq!(fetched.commit_comments.len(), 1);
    assert_eq!(fetched.commit_comments[0].id, 91);
    assert_eq!(fetched.commit_comments[0].commit_sha, "c1");
    assert_eq!(
        fetched.commit_comments[0].author_login.as_deref(),
        Some("frank")
    );

    assert_eq!(fetched.review_threads.len(), 1);
    assert_eq!(fetched.review_threads[0].id, "PRRT_thread1");
    assert_eq!(fetched.review_threads[0].pull_number, 13);
    assert!(fetched.review_threads[0].is_resolved);
    assert_eq!(
        fetched.review_threads[0].resolved_by.as_deref(),
        Some("erin")
    );
    assert_eq!(fetched.review_threads[0].comments_count, 3);

    // Contributors are derived from the user objects in the entities above,
    // never from `/repos/{owner}/{name}/contributors` — which this server
    // does not serve, so a request for it would fail the fetch outright.
    let people: std::collections::HashMap<i64, _> = fetched
        .contributors
        .iter()
        .map(|c| (c.user_id, c))
        .collect();
    assert_eq!(people.len(), 5, "alice, bob, carol, dave, erin");

    let alice = people.get(&71).expect("alice");
    assert_eq!(alice.login.as_deref(), Some("alice"));
    assert_eq!(
        alice.roles,
        vec!["author".to_owned()],
        "issue author and commit author are both PRD's `author` role"
    );
    assert_eq!(alice.account_type, "User");
    assert_eq!(
        alice.avatar_url.as_deref(),
        Some("https://avatars.githubusercontent.com/u/71"),
        "profile details ride along with the embedded user object"
    );
    assert_eq!(
        alice.first_seen_at,
        Some(instant("2026-08-19T00:00:00Z")),
        "the commit predates the issue"
    );
    assert_eq!(alice.last_seen_at, Some(instant("2026-08-20T00:00:00Z")));

    assert_eq!(people.get(&72).expect("bob").roles, vec!["committer"]);
    assert_eq!(
        people.get(&73).expect("carol").roles,
        vec!["assignee".to_owned(), "commenter".to_owned()]
    );
    assert_eq!(people.get(&74).expect("dave").roles, vec!["commenter"]);
    assert_eq!(
        people.get(&75).expect("erin").roles,
        vec!["author".to_owned(), "reviewer".to_owned()]
    );

    assert_eq!(fetched.pull_request_files.len(), 2);
    assert_eq!(fetched.pull_request_files[0].pull_number, 13);
    assert_eq!(fetched.pull_request_files[0].filename, "src/lib.rs");
    assert_eq!(fetched.pull_request_files[0].additions, 10);
    assert_eq!(
        fetched.pull_request_files[1].previous_filename.as_deref(),
        Some("README.rst")
    );
    assert_eq!(fetched.pull_requests[0].lines_added, 11);
    assert_eq!(fetched.pull_requests[0].lines_removed, 2);

    assert_eq!(fetched.issue_timeline.len(), 2);
    assert_eq!(fetched.issue_timeline[0].position, 0);
    assert_eq!(fetched.issue_timeline[0].event, "labeled");
    assert_eq!(fetched.issue_timeline[0].issue_number, 11);
    assert_eq!(
        fetched.issue_timeline[0].actor_login.as_deref(),
        Some("kate")
    );
    assert!(
        fetched.issue_timeline[0].payload_json.contains("\"bug\""),
        "the whole GitHub entry must be kept, label included"
    );
    assert_eq!(fetched.issue_timeline[1].position, 1);
    assert_eq!(fetched.issue_timeline[1].event, "committed");
    assert!(
        fetched.issue_timeline[1].created_at.is_none(),
        "a committed entry carries no created_at of its own"
    );

    assert_eq!(fetched.check_runs.len(), 1);
    assert_eq!(fetched.check_runs[0].id, 771);
    assert_eq!(fetched.check_runs[0].head_sha, "c1");
    assert_eq!(fetched.check_runs[0].name, "clippy");
    assert_eq!(fetched.check_runs[0].check_suite_id, Some(900));
    assert_eq!(
        fetched.check_runs[0].app_slug.as_deref(),
        Some("github-actions")
    );
    assert_eq!(
        fetched.check_runs[0].output_title.as_deref(),
        Some("no warnings")
    );

    assert_eq!(fetched.issue_reactions.len(), 1);
    assert_eq!(fetched.issue_reactions[0].id, 555);
    assert_eq!(fetched.issue_reactions[0].issue_number, 11);
    assert_eq!(fetched.issue_reactions[0].content, "heart");
    assert_eq!(
        fetched.issue_reactions[0].user_login.as_deref(),
        Some("kate")
    );

    assert_eq!(fetched.workflow_jobs.len(), 1);
    assert_eq!(fetched.workflow_jobs[0].id, 910);
    assert_eq!(fetched.workflow_jobs[0].run_id, 81);
    assert_eq!(fetched.workflow_jobs[0].name, "build");
    assert_eq!(
        fetched.workflow_jobs[0].runner_name.as_deref(),
        Some("ubuntu-latest")
    );
    assert!(
        fetched.workflow_jobs[0]
            .steps_json
            .as_deref()
            .expect("steps must be stored")
            .contains("Checkout"),
        "the raw GitHub steps array must be kept verbatim"
    );

    assert_eq!(fetched.workflow_runs.len(), 1);
    assert_eq!(fetched.workflow_runs[0].id, 81);
    assert_eq!(fetched.workflow_runs[0].run_number, 300);
    assert_eq!(fetched.workflow_runs[0].run_attempt, 2);
    assert_eq!(
        fetched.workflow_runs[0].conclusion.as_deref(),
        Some("success")
    );
    assert_eq!(
        fetched.workflow_runs[0].actor_login.as_deref(),
        Some("alice")
    );
}

#[tokio::test]
async fn github_404_maps_to_not_found() {
    let server = MockServer::start_async().await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/acme/nope");
            then.status(404).json_body(json!({"message": "Not Found"}));
        })
        .await;

    let client = GithubClient::new(server.base_url(), None).expect("client must build");
    let result = fetch_repository(&client, "acme", "nope", &opts(ScopeConfig::default())).await;

    assert!(matches!(result, Err(DomainError::NotFound)));
}

#[tokio::test]
async fn github_server_error_maps_to_internal() {
    let server = MockServer::start_async().await;
    let unavailable = server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/acme/flaky");
            then.status(503);
        })
        .await;

    let client = GithubClient::new(server.base_url(), None)
        .expect("client must build")
        .with_upstream_backoff(std::time::Duration::from_millis(1));
    let result = fetch_repository(&client, "acme", "flaky", &opts(ScopeConfig::default())).await;

    assert!(matches!(result, Err(DomainError::Internal(_))));
    unavailable.assert_calls_async(4).await;
}

#[tokio::test]
async fn a_server_error_followed_by_success_is_retried() {
    let server = MockServer::start_async().await;
    let unavailable = server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust");
            then.status(503);
        })
        .await;

    let client = std::sync::Arc::new(
        GithubClient::new(server.base_url(), None)
            .expect("client must build")
            .with_upstream_backoff(std::time::Duration::from_millis(500)),
    );
    let options = opts(ScopeConfig::default());
    let request = {
        let client = std::sync::Arc::clone(&client);
        let options = options.clone();
        tokio::spawn(async move { client.get_repository("rust-lang", "rust", &options).await })
    };

    wait_for_calls(&unavailable, 1).await;
    unavailable.delete_async().await;
    let recovered = server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust");
            then.status(200).json_body(gh_repo_json());
        })
        .await;

    request
        .await
        .expect("the request task must not panic")
        .expect("a 503 followed by a 200 must succeed");
    recovered.assert_calls_async(1).await;
}

#[tokio::test]
async fn a_graphql_server_error_followed_by_success_is_retried() {
    let server = MockServer::start_async().await;

    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/pulls/13");
            then.status(200).json_body(gh_pulls_json()[0].clone());
        })
        .await;
    for tail in ["reviews", "files", "commits"] {
        let path = format!("/repos/rust-lang/rust/pulls/13/{tail}");
        server
            .mock_async(move |when, then| {
                when.method("GET").path(path);
                then.status(200).json_body(json!([]));
            })
            .await;
    }
    let unavailable = server
        .mock_async(|when, then| {
            when.method("POST").path("/graphql");
            then.status(503);
        })
        .await;

    let client = std::sync::Arc::new(
        GithubClient::new(server.base_url(), None)
            .expect("client must build")
            .with_upstream_backoff(std::time::Duration::from_millis(500)),
    );
    let options = opts(ScopeConfig::default());
    let refinement = {
        let client = std::sync::Arc::clone(&client);
        let options = options.clone();
        tokio::spawn(async move {
            fetch_pull_detail(
                &client,
                RepoRef {
                    owner: "rust-lang",
                    name: "rust",
                    repo_id: 42,
                },
                13,
                &options,
            )
            .await
        })
    };

    wait_for_calls(&unavailable, 1).await;
    unavailable.delete_async().await;
    let recovered = server
        .mock_async(|when, then| {
            when.method("POST").path("/graphql");
            then.status(200).json_body(json!({
                "data": {
                    "repository": {
                        "pullRequest": {
                            "reviewThreads": {
                                "pageInfo": { "hasNextPage": false, "endCursor": null },
                                "nodes": [{
                                    "id": "PRRT_after_retry",
                                    "isResolved": false,
                                    "isOutdated": false,
                                    "path": "src/lib.rs",
                                    "line": 3,
                                    "resolvedBy": null,
                                    "comments": { "totalCount": 1 }
                                }]
                            }
                        }
                    }
                }
            }));
        })
        .await;

    let detail = refinement
        .await
        .expect("the refinement task must not panic")
        .expect("a 503 followed by a 200 must not fail the refinement");
    recovered.assert_calls_async(1).await;
    assert!(
        detail.review_threads_complete,
        "the retried answer is the whole thread list"
    );
    assert_eq!(detail.review_threads.len(), 1);
}

#[tokio::test]
async fn a_redirect_to_another_host_is_refused() {
    let server = MockServer::start_async().await;
    let elsewhere = MockServer::start_async().await;
    let foreign = elsewhere
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust");
            then.status(200).json_body(gh_repo_json());
        })
        .await;
    let moved = format!("{}/repos/rust-lang/rust", elsewhere.base_url());
    server
        .mock_async(move |when, then| {
            when.method("GET").path("/repos/rust-lang/rust");
            then.status(302).header("location", moved);
        })
        .await;

    let client = GithubClient::new(server.base_url(), None).expect("client must build");
    let result = client
        .get_repository("rust-lang", "rust", &opts(ScopeConfig::default()))
        .await;

    assert!(
        matches!(result, Err(DomainError::Internal(_))),
        "a redirect off the API host must fail the request, got {result:?}"
    );
    foreign.assert_calls_async(0).await;
}

#[tokio::test]
async fn a_redirect_on_the_api_host_is_followed() {
    let server = MockServer::start_async().await;
    let moved = format!("{}/repositories/42", server.base_url());
    server
        .mock_async(move |when, then| {
            when.method("GET").path("/repos/rust-lang/old-name");
            then.status(301).header("location", moved);
        })
        .await;
    let renamed = server
        .mock_async(|when, then| {
            when.method("GET").path("/repositories/42");
            then.status(200).json_body(gh_repo_json());
        })
        .await;

    let client = GithubClient::new(server.base_url(), None).expect("client must build");
    client
        .get_repository("rust-lang", "old-name", &opts(ScopeConfig::default()))
        .await
        .expect("a renamed repository answers with a redirect on the same host");
    renamed.assert_calls_async(1).await;
}

#[tokio::test]
async fn malformed_json_maps_to_internal() {
    let server = MockServer::start_async().await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/acme/garbage");
            then.status(200).body("not json");
        })
        .await;

    let client = GithubClient::new(server.base_url(), None).expect("client must build");
    let result = fetch_repository(&client, "acme", "garbage", &opts(ScopeConfig::default())).await;

    assert!(matches!(result, Err(DomainError::Internal(_))));
}

/// The point of the scope is the request budget: a disabled object type must
/// cost no GitHub call at all, not merely produce an empty result.
#[tokio::test]
async fn a_narrow_scope_skips_the_calls_it_does_not_need() {
    let server = MockServer::start_async().await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust");
            then.status(200).json_body(gh_repo_json());
        })
        .await;
    let labels = server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/labels");
            then.status(200).json_body(gh_labels_json());
        })
        .await;
    let issues = server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/issues");
            then.status(200).json_body(gh_issues_json());
        })
        .await;
    let commits = server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/commits");
            then.status(200).json_body(gh_commits_json());
        })
        .await;

    let mut scope = ScopeConfig::default();
    scope.objects = github_mirror::domain::scope::SyncScope::none();
    scope.objects.labels = true;

    let client = GithubClient::new(server.base_url(), None).expect("client must build");
    let fetched = fetch_repository(&client, "rust-lang", "rust", &opts(scope))
        .await
        .expect("fetch must succeed");

    labels.assert_calls_async(1).await;
    issues.assert_calls_async(0).await;
    commits.assert_calls_async(0).await;

    assert!(!fetched.labels.is_empty(), "labels were in scope");
    assert!(fetched.issues.is_empty());
    assert!(fetched.commits.is_empty());
    assert!(fetched.pull_requests.is_empty());
    assert!(fetched.workflow_runs.is_empty());
    assert!(fetched.contributors.is_empty());
}

/// A trivial in-memory cache, standing in for the `SeaORM` one.
#[derive(Default)]
struct MemCache {
    entries: std::sync::Mutex<std::collections::HashMap<String, CachedResponse>>,
}

#[async_trait::async_trait]
impl HttpCache for MemCache {
    async fn get(
        &self,
        _scope: &AccessScope,
        _tenant_id: uuid::Uuid,
        key: &CacheKey,
    ) -> Result<Option<CachedResponse>, DomainError> {
        Ok(self.entries.lock().unwrap().get(key.as_str()).cloned())
    }

    async fn put(
        &self,
        _scope: &AccessScope,
        _tenant_id: uuid::Uuid,
        key: &CacheKey,
        _url: &str,
        entry: CachedResponse,
    ) -> Result<(), DomainError> {
        self.entries
            .lock()
            .unwrap()
            .insert(key.as_str().to_owned(), entry);
        Ok(())
    }

    async fn clear(
        &self,
        _scope: &AccessScope,
        _tenant_id: uuid::Uuid,
        _url_prefixes: &[&str],
    ) -> Result<u64, DomainError> {
        let mut entries = self.entries.lock().unwrap();
        let removed = entries.len() as u64;
        entries.clear();
        Ok(removed)
    }

    async fn expire(
        &self,
        _scope: &AccessScope,
        _tenant_id: uuid::Uuid,
        _fetched_before: chrono::DateTime<chrono::Utc>,
    ) -> Result<u64, DomainError> {
        Ok(0)
    }

    async fn size(
        &self,
        _scope: &AccessScope,
        _tenant_id: uuid::Uuid,
        _url_prefixes: &[&str],
    ) -> Result<u64, DomainError> {
        Ok(self
            .entries
            .lock()
            .unwrap()
            .values()
            .map(|entry| entry.body.len() as u64)
            .sum())
    }
}

/// Only the repository endpoint is in scope, so one sync is exactly one call.
fn repo_only_scope() -> ScopeConfig {
    ScopeConfig {
        objects: github_mirror::domain::scope::SyncScope::none(),
        ..ScopeConfig::default()
    }
}

#[tokio::test]
async fn a_stored_etag_turns_the_next_sync_into_a_free_304() {
    let server = MockServer::start_async().await;
    let first = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust")
                .is_true(|req| {
                    !req.headers()
                        .iter()
                        .any(|(k, _)| k.as_str() == "if-none-match")
                });
            then.status(200)
                .header("etag", "W/\"deadbeef\"")
                .json_body(gh_repo_json());
        })
        .await;
    let revalidated = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust")
                .header("if-none-match", "W/\"deadbeef\"");
            then.status(304);
        })
        .await;

    let cache = std::sync::Arc::new(MemCache::default());
    let client = GithubClient::with_cache(server.base_url(), None, cache.clone())
        .expect("client must build");

    let scope = repo_only_scope();
    let tenant = uuid::Uuid::new_v4();
    let options = FetchOptions {
        tenant_id: tenant,
        access_scope: AccessScope::for_tenant(tenant),
        scope,
        force: ForceMode::None,
        since: None,
        cancel: tokio_util::sync::CancellationToken::new(),
        telemetry: std::sync::Arc::default(),
        public_repo: std::sync::Arc::default(),
        max_concurrent_tasks: None,
    };

    let fresh = fetch_repository(&client, "rust-lang", "rust", &options)
        .await
        .expect("first fetch");
    first.assert_calls_async(1).await;
    revalidated.assert_calls_async(0).await;

    let cached = fetch_repository(&client, "rust-lang", "rust", &options)
        .await
        .expect("second fetch");
    revalidated.assert_calls_async(1).await;
    first.assert_calls_async(1).await;

    assert_eq!(
        fresh.repository, cached.repository,
        "the 304 must reproduce the body byte for byte"
    );

    let forced = FetchOptions {
        force: ForceMode::All,
        ..options.clone()
    };
    fetch_repository(&client, "rust-lang", "rust", &forced)
        .await
        .expect("forced fetch");
    first.assert_calls_async(2).await;
}

/// Keeps every telemetry line the client hands it, as JSON.
#[derive(Debug, Default)]
struct RecordingSink {
    lines: std::sync::Mutex<Vec<serde_json::Value>>,
}

impl TelemetrySink for RecordingSink {
    fn record(&self, _file: &std::path::Path, line: &TelemetryLine<'_>) -> Result<(), DomainError> {
        self.lines
            .lock()
            .unwrap()
            .push(serde_json::to_value(line).unwrap());
        Ok(())
    }
}

#[tokio::test]
async fn every_call_leaves_a_telemetry_line_with_its_status_size_and_validator() {
    let server = MockServer::start_async().await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust")
                .is_true(|req| {
                    !req.headers()
                        .iter()
                        .any(|(k, _)| k.as_str() == "if-none-match")
                });
            then.status(200)
                .header("etag", "W/\"deadbeef\"")
                .header("x-ratelimit-remaining", "4870")
                .json_body(gh_repo_json());
        })
        .await;
    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust")
                .header("if-none-match", "W/\"deadbeef\"");
            then.status(304).header("x-ratelimit-remaining", "4870");
        })
        .await;

    let cache = std::sync::Arc::new(MemCache::default());
    let client =
        GithubClient::with_cache(server.base_url(), None, cache).expect("client must build");
    let sink = std::sync::Arc::new(RecordingSink::default());
    let session_id = uuid::Uuid::new_v4();
    let options = FetchOptions {
        telemetry: std::sync::Arc::new(SessionTelemetry::logging_to(
            std::sync::Arc::clone(&sink) as std::sync::Arc<dyn TelemetrySink>,
            std::path::PathBuf::from("rust.jsonl"),
            session_id,
            "rust-lang/rust".to_owned(),
        )),
        ..opts(repo_only_scope())
    };

    client
        .get_repository("rust-lang", "rust", &options)
        .await
        .expect("first fetch");
    client
        .get_repository("rust-lang", "rust", &options)
        .await
        .expect("second fetch");

    let lines = sink.lines.lock().unwrap();
    assert_eq!(lines.len(), 2, "one line per call: {lines:?}");
    let (fresh, revalidated) = (&lines[0], &lines[1]);

    assert_eq!(fresh["session_id"], session_id.to_string());
    assert_eq!(fresh["repository"], "rust-lang/rust");
    assert_eq!(fresh["api"], "rest");
    assert_eq!(fresh["method"], "GET");
    assert!(
        fresh["url"]
            .as_str()
            .unwrap()
            .ends_with("/repos/rust-lang/rust"),
        "{fresh}"
    );
    assert_eq!(fresh["status"], 200);
    assert_eq!(fresh["outcome"], "fresh");
    assert_eq!(fresh["cache_hit"], false);
    assert_eq!(fresh["etag_used"], false);
    assert_eq!(fresh["rate_limit_remaining"], 4870);
    assert!(
        fresh["response_bytes"].as_u64().unwrap() > 0,
        "a 200 line must carry the body size: {fresh}"
    );

    assert_eq!(revalidated["status"], 304);
    assert_eq!(revalidated["outcome"], "not_modified");
    assert_eq!(revalidated["cache_hit"], true);
    assert_eq!(revalidated["etag_used"], true);
    assert_eq!(revalidated["response_bytes"], 0);
}

#[tokio::test]
async fn a_listing_follows_the_link_header_past_the_first_page() {
    let server = MockServer::start_async().await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust");
            then.status(200).json_body(gh_repo_json());
        })
        .await;

    let page_two = format!("{}/repos/rust-lang/rust/labels?page=2", server.base_url());
    let first = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/labels")
                .query_param_exists("per_page");
            then.status(200)
                .header("link", format!("<{page_two}>; rel=\"next\""))
                .json_body(gh_labels_json());
        })
        .await;
    let second = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/labels")
                .query_param("page", "2");
            then.status(200).json_body(json!([{
                "id": 9_001, "name": "from-page-two", "color": "ffffff", "description": null
            }]));
        })
        .await;

    let client = GithubClient::new(server.base_url(), None).expect("client must build");
    let mut scope = repo_only_scope();
    scope.objects.labels = true;

    let fetched = fetch_repository(&client, "rust-lang", "rust", &opts(scope))
        .await
        .expect("fetch must succeed");

    first.assert_calls_async(1).await;
    second.assert_calls_async(1).await;
    assert!(
        fetched.labels.iter().any(|l| l.name == "from-page-two"),
        "the second page must be merged into the result, got {:?}",
        fetched.labels.iter().map(|l| &l.name).collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn unauthorized_maps_to_access_lost() {
    let server = MockServer::start_async().await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/acme/private");
            then.status(401);
        })
        .await;

    let client = GithubClient::new(server.base_url(), None).expect("client must build");
    let result = fetch_repository(&client, "acme", "private", &opts(ScopeConfig::default())).await;

    assert!(
        matches!(result, Err(DomainError::AccessLost(_))),
        "a 401 means the mirror's own credentials stopped working, got {result:?}"
    );
}

#[tokio::test]
async fn plain_forbidden_maps_to_access_lost() {
    let server = MockServer::start_async().await;
    let forbidden = server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/acme/gone");
            then.status(403);
        })
        .await;

    let client = GithubClient::new(server.base_url(), None).expect("client must build");
    let result = fetch_repository(&client, "acme", "gone", &opts(ScopeConfig::default())).await;

    assert!(
        matches!(result, Err(DomainError::AccessLost(_))),
        "a 403 without rate-limit headers is lost access, not a rate limit, got {result:?}"
    );
    forbidden.assert_calls_async(1).await;
}

#[tokio::test]
async fn a_rate_limited_response_is_retried_before_giving_up() {
    let server = MockServer::start_async().await;
    let limited = server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/acme/busy");
            then.status(403).header("retry-after", "0");
        })
        .await;

    let client = GithubClient::new(server.base_url(), None)
        .expect("client must build")
        .with_max_retry_sleep(std::time::Duration::from_millis(1));
    let result = fetch_repository(&client, "acme", "busy", &opts(ScopeConfig::default())).await;

    assert!(
        matches!(result, Err(DomainError::Internal(_))),
        "a rate limit that never clears fails after the retries, got {result:?}"
    );
    limited.assert_calls_async(31).await;
}

async fn served_after_one_rate_limited_answer(server: &MockServer, limited: httpmock::Mock<'_>) {
    let client = std::sync::Arc::new(
        GithubClient::new(server.base_url(), None)
            .expect("client must build")
            .with_max_retry_sleep(std::time::Duration::from_millis(500)),
    );
    let options = opts(ScopeConfig::default());
    let request = {
        let client = std::sync::Arc::clone(&client);
        tokio::spawn(async move { client.get_repository("acme", "limited", &options).await })
    };

    wait_for_calls(&limited, 1).await;
    limited.assert_calls_async(1).await;
    limited.delete_async().await;
    let recovered = server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/acme/limited");
            then.status(200).json_body(gh_repo_json());
        })
        .await;

    request
        .await
        .expect("the request task must not panic")
        .expect("a rate-limited answer must be waited out and retried, not failed");
    recovered.assert_calls_async(1).await;
}

#[tokio::test]
async fn a_bare_429_is_retried_as_a_rate_limit() {
    let server = MockServer::start_async().await;
    let limited = server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/acme/limited");
            then.status(429);
        })
        .await;
    served_after_one_rate_limited_answer(&server, limited).await;
}

#[tokio::test]
async fn a_403_with_only_retry_after_is_retried_as_a_rate_limit() {
    let server = MockServer::start_async().await;
    let limited = server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/acme/limited");
            then.status(403).header("retry-after", "1");
        })
        .await;
    served_after_one_rate_limited_answer(&server, limited).await;
}

#[tokio::test]
async fn a_403_with_only_an_exhausted_quota_is_retried_as_a_rate_limit() {
    let server = MockServer::start_async().await;
    let limited = server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/acme/limited");
            then.respond_with(|_| {
                // Start the quota window when the response is sent, after client setup.
                let reset = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("the clock is after 1970")
                    .as_secs()
                    + 2;
                httpmock::HttpMockResponse::builder()
                    .status(403)
                    .header("x-ratelimit-remaining", "0")
                    .header("x-ratelimit-reset", reset.to_string())
                    .build()
            });
        })
        .await;
    served_after_one_rate_limited_answer(&server, limited).await;
}

#[tokio::test]
async fn an_unchanged_first_page_stops_the_issue_sweep_before_page_two() {
    let server = MockServer::start_async().await;
    let page_two = format!("{}/repos/rust-lang/rust/issues?page=2", server.base_url());
    let first_page = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/issues")
                .query_param("sort", "updated")
                .query_param("direction", "desc")
                .query_param_exists("per_page");
            then.status(200)
                .header("etag", "W/\"issues-page-one\"")
                .header("link", format!("<{page_two}>; rel=\"next\""))
                .json_body(gh_issues_json());
        })
        .await;
    let second_page = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/issues")
                .query_param("page", "2");
            then.status(200).json_body(json!([{
                "id": 4, "number": 14, "title": "from page two", "state": "open",
                "created_at": "2026-08-19T00:00:00Z",
                "updated_at": "2026-08-19T00:00:00Z"
            }]));
        })
        .await;
    let comments = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/issues/comments");
            then.status(200).json_body(json!([]));
        })
        .await;
    let events = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/issues/events");
            then.status(200).json_body(json!([]));
        })
        .await;

    let client = GithubClient::new(server.base_url(), None).expect("client must build");
    let options = opts(ScopeConfig::default());

    let walked = walk_issues(&client, "rust-lang", "rust", 42, None, &options)
        .await
        .expect("the first sweep must walk");

    let stored = Some(("/issues".to_owned(), "W/\"issues-page-one\"".to_owned()));
    assert_eq!(
        walked.stage_etag, stored,
        "the sweep must carry page one's validator back for next time"
    );
    assert!(
        walked.issues.iter().any(|i| i.number == 14),
        "the walk must reach page two"
    );
    second_page.assert_calls_async(1).await;
    comments.assert_calls_async(1).await;

    let skipped = client
        .get_issues_page(
            RepoRef {
                owner: "rust-lang",
                name: "rust",
                repo_id: 42,
            },
            "all",
            None,
            None,
            &options,
        )
        .await
        .expect("the second sweep must succeed");

    assert_eq!(
        skipped.stage_etag, stored,
        "page one's validator did not change, so the caller stops before page two"
    );
    assert_eq!(
        first_page.calls_async().await,
        2,
        "page one is still asked for; it is what the validator is read from"
    );
    second_page.assert_calls_async(1).await;
    comments.assert_calls_async(1).await;
    events.assert_calls_async(1).await;

    assert!(
        !skipped.complete.is_complete(Listing::Issues),
        "an unwalked listing must never count as complete, or reconciliation \
         would delete every issue it did not re-stamp"
    );
}

#[tokio::test]
async fn a_walk_bounded_by_the_watermark_is_swept_to_its_end_but_never_complete() {
    let server = MockServer::start_async().await;
    for (path, body) in [
        ("/repos/rust-lang/rust/issues", gh_issues_json()),
        ("/repos/rust-lang/rust/issues/comments", json!([])),
        ("/repos/rust-lang/rust/issues/events", json!([])),
        ("/repos/rust-lang/rust/commits", gh_commits_json()),
        ("/repos/rust-lang/rust/comments", json!([])),
    ] {
        server
            .mock_async(move |when, then| {
                when.method("GET").path(path);
                then.status(200).json_body(body);
            })
            .await;
    }

    let client = GithubClient::new(server.base_url(), None).expect("client must build");
    let options = opts(ScopeConfig::default());
    let watermark = Some(instant("2026-08-19T23:55:00Z"));

    let unbounded = walk_issues(&client, "rust-lang", "rust", 42, None, &options)
        .await
        .expect("the unbounded walk must succeed");
    assert!(
        unbounded.complete.is_complete(Listing::Issues),
        "with no bound, a walk that ran out of pages saw every issue there is"
    );

    let issues = walk_issues(&client, "rust-lang", "rust", 42, watermark, &options)
        .await
        .expect("the bounded walk must succeed");
    assert!(issues.swept_to_end, "the bounded walk ran out of pages too");
    assert!(
        !issues.complete.is_complete(Listing::Issues),
        "GitHub only returned issues updated since the bound, so absence from \
         this walk proves nothing and reconciliation must not delete on it"
    );
    assert!(!issues.complete.is_complete(Listing::Comments));

    let commits = walk_commits(&client, "rust-lang", "rust", 42, watermark, &options)
        .await
        .expect("the bounded commits walk must succeed");
    assert!(commits.swept_to_end);
    assert!(
        !commits.complete.is_complete(Listing::Commits),
        "the commits walk carries the same bound and the same rule"
    );
}

#[tokio::test]
async fn an_unchanged_first_page_stops_the_pull_and_commit_sweeps_too() {
    let server = MockServer::start_async().await;
    let pulls_page_two = format!("{}/repos/rust-lang/rust/pulls?page=2", server.base_url());
    let commits_page_two = format!("{}/repos/rust-lang/rust/commits?page=2", server.base_url());
    let pulls_first = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/pulls")
                .query_param("sort", "updated")
                .query_param_exists("per_page")
                .query_param("page", "1");
            then.status(200)
                .header("etag", "W/\"pulls-page-one\"")
                .header("link", format!("<{pulls_page_two}>; rel=\"next\""))
                .json_body(gh_pulls_json());
        })
        .await;
    let pulls_second = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/pulls")
                .query_param("page", "2");
            then.status(200).json_body(json!([]));
        })
        .await;
    let commits_first = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/commits")
                .query_param_exists("per_page")
                .query_param("page", "1");
            then.status(200)
                .header("etag", "W/\"commits-page-one\"")
                .header("link", format!("<{commits_page_two}>; rel=\"next\""))
                .json_body(gh_commits_json());
        })
        .await;
    let commits_second = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/commits")
                .query_param("page", "2");
            then.status(200).json_body(json!([]));
        })
        .await;
    for path in [
        "/repos/rust-lang/rust/pulls/comments",
        "/repos/rust-lang/rust/comments",
    ] {
        server
            .mock_async(move |when, then| {
                when.method("GET").path(path);
                then.status(200).json_body(json!([]));
            })
            .await;
    }

    let client = GithubClient::new(server.base_url(), None).expect("client must build");
    let options = opts(ScopeConfig::default());

    let pulls = walk_pulls(&client, "rust-lang", "rust", 42, None, &options)
        .await
        .expect("the first pull sweep must walk");
    let stored_pulls = Some(("/pulls".to_owned(), "W/\"pulls-page-one\"".to_owned()));
    assert_eq!(pulls.stage_etag, stored_pulls);
    pulls_second.assert_calls_async(1).await;
    let commits = walk_commits(&client, "rust-lang", "rust", 42, None, &options)
        .await
        .expect("the first commit sweep must walk");
    let stored_commits = Some(("/commits".to_owned(), "W/\"commits-page-one\"".to_owned()));
    assert_eq!(commits.stage_etag, stored_commits);
    commits_second.assert_calls_async(1).await;

    let pulls_again = client
        .get_pull_requests_page(
            RepoRef {
                owner: "rust-lang",
                name: "rust",
                repo_id: 42,
            },
            "all",
            None,
            1,
            &options,
        )
        .await
        .expect("the second pull sweep must succeed");
    assert_eq!(
        pulls_again.stage_etag, stored_pulls,
        "page one of the pulls did not change, so the caller stops before page two"
    );
    assert!(
        !pulls_again.complete.is_complete(Listing::PullRequests),
        "an unwalked listing must never count as complete"
    );
    let commits_again = client
        .get_commits_page(
            RepoRef {
                owner: "rust-lang",
                name: "rust",
                repo_id: 42,
            },
            None,
            1,
            &options,
        )
        .await
        .expect("the second commit sweep must succeed");
    assert_eq!(
        commits_again.stage_etag, stored_commits,
        "page one of the commits did not change, so the caller stops before page two"
    );
    assert!(!commits_again.complete.is_complete(Listing::Commits));

    assert_eq!(pulls_first.calls_async().await, 2);
    assert_eq!(commits_first.calls_async().await, 2);
    pulls_second.assert_calls_async(1).await;
    commits_second.assert_calls_async(1).await;
}

/// Wait until `mock` has answered at least `wanted` requests, so what follows
/// cannot race a request that is still in flight. A mock that never gets there
/// fails the test rather than hanging.
async fn wait_for_calls(mock: &httpmock::Mock<'_>, wanted: usize) {
    for _ in 0..1200 {
        if mock.calls_async().await >= wanted {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!("the mock was called fewer than {wanted} times, so nothing armed the state under test");
}

#[tokio::test]
async fn a_rate_limit_seen_by_one_request_pauses_every_other_request() {
    let server = MockServer::start_async().await;
    let limited = server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/acme/limited");
            then.status(403).header("retry-after", "2");
        })
        .await;
    let free = server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/acme/free");
            then.status(200).json_body(gh_repo_json());
        })
        .await;

    let client =
        std::sync::Arc::new(GithubClient::new(server.base_url(), None).expect("client must build"));
    let options = opts(ScopeConfig::default());

    let limited_request = {
        let client = std::sync::Arc::clone(&client);
        let options = options.clone();
        tokio::spawn(async move { client.get_repository("acme", "limited", &options).await })
    };

    let mut waited = std::time::Duration::ZERO;
    for attempt in 1..=4 {
        wait_for_calls(&limited, attempt).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let started = std::time::Instant::now();
        client
            .get_repository("acme", "free", &options)
            .await
            .expect("the free request must succeed once the cooldown has passed");
        waited = started.elapsed();
        if waited >= std::time::Duration::from_millis(400) {
            break;
        }
    }

    assert!(
        waited >= std::time::Duration::from_millis(400),
        "a request that had nothing to do with the limit must wait out the cooldown another \
         request armed, waited {waited:?}"
    );
    wait_for_calls(&limited, 2).await;
    assert!(free.calls_async().await >= 1);

    limited_request.abort();
}

#[tokio::test]
async fn a_request_waiting_for_the_only_slot_waits_out_a_cooldown_set_meanwhile() {
    let reset = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("the clock is after 1970")
        .as_secs()
        + 1;
    let server = MockServer::start_async().await;
    server
        .mock_async(move |when, then| {
            when.method("GET").path("/repos/acme/limited");
            then.status(403)
                .header("retry-after", "1")
                .header("x-ratelimit-remaining", "0")
                .header("x-ratelimit-reset", reset.to_string())
                .delay(std::time::Duration::from_millis(500));
        })
        .await;
    let free = server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/acme/free");
            then.status(200).json_body(gh_repo_json());
        })
        .await;

    let client = std::sync::Arc::new(
        GithubClient::new(server.base_url(), None)
            .expect("client must build")
            .with_max_concurrent_requests(std::num::NonZeroUsize::MIN),
    );
    let options = opts(ScopeConfig::default());

    let limited_request = {
        let client = std::sync::Arc::clone(&client);
        let options = options.clone();
        tokio::spawn(async move { client.get_repository("acme", "limited", &options).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let started = std::time::Instant::now();
    client
        .get_repository("acme", "free", &options)
        .await
        .expect("the free request must succeed once the cooldown has passed");
    let waited = started.elapsed();

    assert!(
        waited >= std::time::Duration::from_millis(900),
        "the request that was waiting for the slot must also wait out the cooldown the \
         slot's holder set before giving it up, waited {waited:?}"
    );
    free.assert_calls_async(1).await;

    limited_request.abort();
}

#[tokio::test]
async fn a_request_waiting_for_a_slot_stops_when_its_run_is_cancelled() {
    let server = MockServer::start_async().await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/acme/slow");
            then.status(200)
                .json_body(gh_repo_json())
                .delay(std::time::Duration::from_secs(5));
        })
        .await;

    let client = std::sync::Arc::new(
        GithubClient::new(server.base_url(), None)
            .expect("client must build")
            .with_max_concurrent_requests(std::num::NonZeroUsize::MIN),
    );
    let holder = {
        let client = std::sync::Arc::clone(&client);
        tokio::spawn(async move {
            client
                .get_repository("acme", "slow", &opts(ScopeConfig::default()))
                .await
        })
    };
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    let cancel = tokio_util::sync::CancellationToken::new();
    let options = FetchOptions {
        cancel: cancel.clone(),
        ..opts(ScopeConfig::default())
    };
    let waiter = {
        let client = std::sync::Arc::clone(&client);
        tokio::spawn(async move { client.get_repository("acme", "other", &options).await })
    };
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    cancel.cancel();

    let outcome = tokio::time::timeout(std::time::Duration::from_secs(1), waiter)
        .await
        .expect("a request waiting for the only slot must stop as soon as its run is cancelled")
        .expect("the waiting task must not panic");
    assert!(
        matches!(outcome, Err(DomainError::Cancelled)),
        "expected Cancelled, got {outcome:?}"
    );

    holder.abort();
}

/// A revalidated first page must still lead to page two: GitHub sends no
/// `Link` header on a `304`, so the walk continues from the `next` the cache
/// stored when the page was fresh.
#[tokio::test]
async fn a_304_on_page_one_still_walks_to_page_two() {
    let server = MockServer::start_async().await;
    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust");
            then.status(200).json_body(gh_repo_json());
        })
        .await;

    let page_two = format!("{}/repos/rust-lang/rust/labels?page=2", server.base_url());
    let fresh_page_one = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/labels")
                .query_param_exists("per_page")
                .is_true(|req| {
                    !req.headers()
                        .iter()
                        .any(|(k, _)| k.as_str() == "if-none-match")
                });
            then.status(200)
                .header("etag", "W/\"labels-page-one\"")
                .header("link", format!("<{page_two}>; rel=\"next\""))
                .json_body(gh_labels_json());
        })
        .await;
    let revalidated_page_one = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/labels")
                .query_param_exists("per_page")
                .header("if-none-match", "W/\"labels-page-one\"");
            then.status(304);
        })
        .await;
    let second = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/labels")
                .query_param("page", "2");
            then.status(200).json_body(json!([{
                "id": 9_001, "name": "from-page-two", "color": "ffffff", "description": null
            }]));
        })
        .await;

    let cache = std::sync::Arc::new(MemCache::default());
    let client =
        GithubClient::with_cache(server.base_url(), None, cache).expect("client must build");
    let mut scope = repo_only_scope();
    scope.objects.labels = true;
    let options = opts(scope);

    let first_sync = fetch_repository(&client, "rust-lang", "rust", &options)
        .await
        .expect("the first sync must succeed");
    fresh_page_one.assert_calls_async(1).await;
    second.assert_calls_async(1).await;
    assert!(first_sync.labels.iter().any(|l| l.name == "from-page-two"));

    let second_sync = fetch_repository(&client, "rust-lang", "rust", &options)
        .await
        .expect("the second sync must succeed");

    revalidated_page_one.assert_calls_async(1).await;
    fresh_page_one.assert_calls_async(1).await;
    second.assert_calls_async(2).await;
    let names: Vec<&str> = second_sync
        .labels
        .iter()
        .map(|label| label.name.as_str())
        .collect();
    assert!(
        names.contains(&"from-page-two"),
        "page one answered 304 and the walk must continue from the stored next page, got {names:?}"
    );
    assert_eq!(
        names.len(),
        first_sync.labels.len(),
        "a revalidated listing must not be shorter than the fresh one"
    );
}

#[tokio::test]
async fn since_stops_the_pull_walk_and_open_pulls_are_walked_on_their_own() {
    let server = MockServer::start_async().await;
    let page_two = format!(
        "{}/repos/rust-lang/rust/pulls?state=all&page=2",
        server.base_url()
    );
    let page_three = format!(
        "{}/repos/rust-lang/rust/pulls?state=all&page=3",
        server.base_url()
    );

    let pull = |id: i64, number: i64, state: &str, updated: &str| {
        json!({
            "id": id, "number": number, "title": "a pr", "state": state,
            "user": { "id": 75, "login": "erin", "type": "User" },
            "draft": false, "merged_at": null,
            "head": { "sha": "h1", "ref": "feature" },
            "base": { "sha": "b1", "ref": "master" },
            "html_url": "https://github.com/rust-lang/rust/pull/1",
            "created_at": "2026-08-01T00:00:00Z",
            "updated_at": updated, "closed_at": null
        })
    };

    let first_page_body = json!([
        pull(1, 101, "closed", "2026-08-25T00:00:00Z"),
        pull(2, 102, "closed", "2026-08-21T00:00:00Z"),
    ]);
    let second_page_body = json!([
        pull(3, 103, "open", "2026-08-15T00:00:00Z"),
        pull(4, 104, "closed", "2026-08-12T00:00:00Z"),
    ]);
    let third_page_body = json!([pull(5, 105, "open", "2026-08-05T00:00:00Z")]);
    let open_page_body = json!([
        pull(3, 103, "open", "2026-08-15T00:00:00Z"),
        pull(5, 105, "open", "2026-08-05T00:00:00Z"),
        pull(6, 106, "open", "2026-07-01T00:00:00Z"),
    ]);

    let first_page = server
        .mock_async(move |when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/pulls")
                .query_param("state", "all")
                .query_param("sort", "updated")
                .query_param("direction", "desc")
                .query_param_exists("per_page")
                .query_param("page", "1");
            then.status(200)
                .header("link", format!("<{page_two}>; rel=\"next\""))
                .json_body(first_page_body);
        })
        .await;
    let second_page = server
        .mock_async(move |when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/pulls")
                .query_param("state", "all")
                .query_param("page", "2");
            then.status(200)
                .header("link", format!("<{page_three}>; rel=\"next\""))
                .json_body(second_page_body);
        })
        .await;
    let third_page = server
        .mock_async(move |when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/pulls")
                .query_param("state", "all")
                .query_param("page", "3");
            then.status(200).json_body(third_page_body);
        })
        .await;
    let open_page = server
        .mock_async(move |when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/pulls")
                .query_param("state", "open");
            then.status(200).json_body(open_page_body);
        })
        .await;
    let comments = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/pulls/comments")
                .query_param("since", "2026-08-20T00:00:00Z");
            then.status(200).json_body(json!([]));
        })
        .await;

    let client = GithubClient::new(server.base_url(), None).expect("client must build");
    let options = FetchOptions {
        since: Some("2026-08-20T00:00:00Z".parse().expect("since must parse")),
        ..opts(ScopeConfig::default())
    };
    let stop_at: chrono::DateTime<chrono::Utc> = "2026-08-10T00:00:00Z"
        .parse()
        .expect("the stop bound must parse");

    let walked = walk_pulls(&client, "rust-lang", "rust", 42, Some(stop_at), &options)
        .await
        .expect("the bounded sweep must walk");

    let mut numbers: Vec<i64> = walked.pull_requests.iter().map(|p| p.number).collect();
    numbers.sort_unstable();
    numbers.dedup();
    assert_eq!(
        numbers,
        [101, 102, 103, 105, 106],
        "104 is closed and older than `since`, so it is dropped; 105 and 106 are \
         open, so the open walk brings them although they are older than `since`"
    );

    first_page.assert_calls_async(1).await;
    second_page.assert_calls_async(1).await;
    third_page.assert_calls_async(0).await;
    open_page.assert_calls_async(1).await;
    comments.assert_calls_async(1).await;

    assert!(
        !walked.complete.is_complete(Listing::PullRequests),
        "a bounded walk never saw the whole listing, so reconciliation must not \
         treat what it stored as the full set"
    );
}

#[tokio::test]
async fn the_issue_events_walk_stops_at_the_first_page_older_than_the_last_sync() {
    let server = MockServer::start_async().await;
    let page_two = format!(
        "{}/repos/rust-lang/rust/issues/events?page=2",
        server.base_url()
    );
    let page_three = format!(
        "{}/repos/rust-lang/rust/issues/events?page=3",
        server.base_url()
    );
    let event = |id: i64, created_at: &str| {
        json!({
            "id": id, "event": "labeled",
            "actor": { "login": "grace" }, "label": { "name": "bug" },
            "commit_id": null, "created_at": created_at, "issue": { "number": 11 }
        })
    };

    for path in [
        "/repos/rust-lang/rust/issues",
        "/repos/rust-lang/rust/issues/comments",
    ] {
        server
            .mock_async(move |when, then| {
                when.method("GET").path(path);
                then.status(200).json_body(json!([]));
            })
            .await;
    }
    let first_page_body = json!([
        event(1, "2026-08-25T00:00:00Z"),
        event(2, "2026-08-18T00:00:00Z"),
    ]);
    let second_page_body = json!([
        event(3, "2026-08-15T00:00:00Z"),
        event(4, "2026-08-12T00:00:00Z"),
    ]);
    let third_page_body = json!([event(5, "2026-08-05T00:00:00Z")]);
    let first_page = server
        .mock_async(move |when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/issues/events")
                .query_param_exists("per_page")
                .query_param("page", "1");
            then.status(200)
                .header("link", format!("<{page_two}>; rel=\"next\""))
                .json_body(first_page_body);
        })
        .await;
    let second_page = server
        .mock_async(move |when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/issues/events")
                .query_param("page", "2");
            then.status(200)
                .header("link", format!("<{page_three}>; rel=\"next\""))
                .json_body(second_page_body);
        })
        .await;
    let third_page = server
        .mock_async(move |when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/issues/events")
                .query_param("page", "3");
            then.status(200).json_body(third_page_body);
        })
        .await;

    let client = GithubClient::new(server.base_url(), None).expect("client must build");
    let options = opts(ScopeConfig::default());

    let first_sync = walk_issues(&client, "rust-lang", "rust", 42, None, &options)
        .await
        .expect("the first sync must walk");
    let ids: Vec<i64> = first_sync.issue_events.iter().map(|e| e.id).collect();
    assert_eq!(
        ids,
        [1, 2, 3, 4, 5],
        "with no last sync, every page is read"
    );
    third_page.assert_calls_async(1).await;

    let last_sync = Some(instant("2026-08-20T00:00:00Z"));
    let repeat_sync = walk_issues(&client, "rust-lang", "rust", 42, last_sync, &options)
        .await
        .expect("the repeat sync must walk");
    let ids: Vec<i64> = repeat_sync.issue_events.iter().map(|e| e.id).collect();
    assert_eq!(
        ids,
        [1, 2, 3, 4],
        "page one holds an event newer than the last sync, page two holds none, \
         so the walk ends after page two"
    );
    assert!(repeat_sync.swept_to_end);
    first_page.assert_calls_async(2).await;
    second_page.assert_calls_async(2).await;
    third_page.assert_calls_async(1).await;
}

/// Review threads are the one part of a pull that only GraphQL serves. A
/// refusal there must not throw away the detail, reviews, files and commits
/// that REST already returned, and must not fail the repository's sync.
#[tokio::test]
async fn a_refused_graphql_answer_leaves_the_rest_of_the_refinement_standing() {
    let server = MockServer::start_async().await;

    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/pulls/13");
            then.status(200).json_body(gh_pulls_json()[0].clone());
        })
        .await;
    for tail in ["reviews", "files", "commits"] {
        let path = format!("/repos/rust-lang/rust/pulls/13/{tail}");
        server
            .mock_async(move |when, then| {
                when.method("GET").path(path);
                then.status(200).json_body(json!([]));
            })
            .await;
    }
    let graphql = server
        .mock_async(|when, then| {
            when.method("POST").path("/graphql");
            then.status(200).json_body(json!({
                "data": null,
                "errors": [{ "type": "FORBIDDEN", "message": "no access to this repository" }]
            }));
        })
        .await;

    let client = GithubClient::new(server.base_url(), None).expect("client must build");
    let detail = fetch_pull_detail(
        &client,
        RepoRef {
            owner: "rust-lang",
            name: "rust",
            repo_id: 42,
        },
        13,
        &opts(ScopeConfig::default()),
    )
    .await
    .expect("a refused GraphQL answer must not fail the refinement");

    graphql.assert_calls_async(1).await;
    assert_eq!(
        detail.pull_request.number, 13,
        "the REST detail still stands"
    );
    assert!(detail.review_threads.is_empty());
    assert!(
        !detail.review_threads_complete,
        "the pull must be left unrefined so the next run comes back to it"
    );
}

#[tokio::test]
async fn a_partial_graphql_answer_keeps_its_threads_and_marks_them_incomplete() {
    let server = MockServer::start_async().await;

    server
        .mock_async(|when, then| {
            when.method("GET").path("/repos/rust-lang/rust/pulls/13");
            then.status(200).json_body(gh_pulls_json()[0].clone());
        })
        .await;
    for tail in ["reviews", "files", "commits"] {
        let path = format!("/repos/rust-lang/rust/pulls/13/{tail}");
        server
            .mock_async(move |when, then| {
                when.method("GET").path(path);
                then.status(200).json_body(json!([]));
            })
            .await;
    }
    let graphql = server
        .mock_async(|when, then| {
            when.method("POST").path("/graphql");
            then.status(200).json_body(json!({
                "data": {
                    "repository": {
                        "pullRequest": {
                            "reviewThreads": {
                                "pageInfo": { "hasNextPage": false, "endCursor": null },
                                "nodes": [
                                    {
                                        "id": "PRRT_kept",
                                        "isResolved": true,
                                        "isOutdated": false,
                                        "path": "src/lib.rs",
                                        "line": 7,
                                        "resolvedBy": { "login": "octocat" },
                                        "comments": { "totalCount": 2 }
                                    },
                                    null
                                ]
                            }
                        }
                    }
                },
                "errors": [{
                    "type": "INTERNAL",
                    "message": "a thread could not be loaded",
                    "path": ["repository", "pullRequest", "reviewThreads", "nodes", 1]
                }]
            }));
        })
        .await;

    let client = GithubClient::new(server.base_url(), None).expect("client must build");
    let detail = fetch_pull_detail(
        &client,
        RepoRef {
            owner: "rust-lang",
            name: "rust",
            repo_id: 42,
        },
        13,
        &opts(ScopeConfig::default()),
    )
    .await
    .expect("a partial GraphQL answer must not fail the refinement");

    graphql.assert_calls_async(1).await;
    let ids: Vec<&str> = detail
        .review_threads
        .iter()
        .map(|t| t.id.as_str())
        .collect();
    assert_eq!(ids, ["PRRT_kept"], "the thread GitHub did send is kept");
    assert!(
        !detail.review_threads_complete,
        "the missing thread leaves the pull unrefined so the next run comes back to it"
    );
}

#[tokio::test]
async fn an_enterprise_base_sends_graphql_to_its_api_graphql_path() {
    let server = MockServer::start_async().await;

    server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/api/v3/repos/rust-lang/rust/pulls/13");
            then.status(200).json_body(gh_pulls_json()[0].clone());
        })
        .await;
    for tail in ["reviews", "files", "commits"] {
        let path = format!("/api/v3/repos/rust-lang/rust/pulls/13/{tail}");
        server
            .mock_async(move |when, then| {
                when.method("GET").path(path);
                then.status(200).json_body(json!([]));
            })
            .await;
    }
    let graphql = server
        .mock_async(|when, then| {
            when.method("POST").path("/api/graphql");
            then.status(200).json_body(gh_review_threads_json());
        })
        .await;

    let client = GithubClient::new(format!("{}/api/v3", server.base_url()), None)
        .expect("client must build");
    let detail = fetch_pull_detail(
        &client,
        RepoRef {
            owner: "rust-lang",
            name: "rust",
            repo_id: 42,
        },
        13,
        &opts(ScopeConfig::default()),
    )
    .await
    .expect("the refinement must succeed against an enterprise base");

    graphql.assert_calls_async(1).await;
    let ids: Vec<&str> = detail
        .review_threads
        .iter()
        .map(|t| t.id.as_str())
        .collect();
    assert_eq!(ids, ["PRRT_thread1"]);
    assert!(detail.review_threads_complete);
}

#[tokio::test]
async fn a_rest_answer_past_the_body_cap_is_refused() {
    let server = MockServer::start_async().await;
    let too_big = usize::try_from(MAX_BODY_BYTES).expect("the cap fits in usize") + 1;
    let repo = server
        .mock_async(move |when, then| {
            when.method("GET").path("/repos/acme/huge");
            then.status(200).body(vec![b' '; too_big]);
        })
        .await;

    let client = GithubClient::new(server.base_url(), None).expect("client must build");
    let error = client
        .get_repository("acme", "huge", &opts(ScopeConfig::default()))
        .await
        .expect_err("a body past the cap must be refused");

    repo.assert_calls_async(1).await;
    assert!(
        matches!(&error, DomainError::Internal(message) if message.contains("larger than")),
        "{error:?}"
    );
}

/// A `link` header is upstream text, so it decides where the next request
/// goes. One pointing somewhere else would send the token to that host, and
/// store whatever it answered as the repository's issues.
#[tokio::test]
async fn a_next_link_to_another_host_is_refused() {
    let server = MockServer::start_async().await;
    let elsewhere = "https://evil.example.com/repos/rust-lang/rust/issues?page=2";

    let first_page = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/repos/rust-lang/rust/issues")
                .query_param("sort", "updated");
            then.status(200)
                .header("link", format!("<{elsewhere}>; rel=\"next\""))
                .json_body(gh_issues_json());
        })
        .await;
    for tail in ["comments", "events"] {
        let path = format!("/repos/rust-lang/rust/issues/{tail}");
        server
            .mock_async(move |when, then| {
                when.method("GET").path(path);
                then.status(200).json_body(json!([]));
            })
            .await;
    }

    let client = GithubClient::new(server.base_url(), None).expect("client must build");
    let walked = walk_issues(
        &client,
        "rust-lang",
        "rust",
        42,
        None,
        &opts(ScopeConfig::default()),
    )
    .await;

    let error = walked.expect_err("a next link to another host must not be followed");
    assert!(
        matches!(error, DomainError::Internal(_)),
        "expected an internal error, got {error:?}"
    );
    assert!(
        error.to_string().contains("refusing to follow a link off"),
        "the walk must be stopped by the origin check, not by failing to reach \n         the other host: {error}"
    );
    first_page.assert_calls_async(1).await;
}

/// A token sent over plain `http` to another machine is readable by anything
/// on the way. Loopback is the exception: nothing leaves the host, and local
/// testing needs it.
#[test]
fn a_token_may_not_travel_over_plain_http_to_another_host() {
    let refused = GithubClient::new(
        "http://github.internal/api".to_owned(),
        Some(SecretString::new("tok")),
    );
    let Err(error) = refused else {
        panic!("http plus a token must be refused");
    };
    assert!(
        error.to_string().contains("cleartext"),
        "the error must say why: {error}"
    );

    for (url, token, why) in [
        (
            "http://127.0.0.1:8080",
            Some("tok"),
            "loopback carries the token nowhere",
        ),
        (
            "http://localhost:8080",
            Some("tok"),
            "localhost is loopback too",
        ),
        (
            "http://github.internal/api",
            None,
            "without a token there is nothing to leak",
        ),
        (
            "https://github.internal/api",
            Some("tok"),
            "https is what the token is for",
        ),
    ] {
        assert!(
            GithubClient::new(url.to_owned(), token.map(SecretString::new)).is_ok(),
            "{url} must be allowed: {why}"
        );
    }
}

#[tokio::test]
async fn check_rate_limit_reads_every_pool_with_core_and_graphql_first() {
    let server = MockServer::start_async().await;
    let quotas = server
        .mock_async(|when, then| {
            when.method("GET")
                .path("/rate_limit")
                .header("authorization", "Bearer tok");
            then.status(200).json_body(json!({
                "resources": {
                    "search": {"limit": 30, "used": 1, "remaining": 29, "reset": 1_700_000_060},
                    "graphql": {"limit": 5000, "used": 400, "remaining": 4600, "reset": 1_700_003_600},
                    "core": {"limit": 5000, "used": 123, "remaining": 4877, "reset": 1_700_003_600}
                }
            }));
        })
        .await;
    let client = GithubClient::new(server.base_url(), Some(SecretString::new("tok")))
        .expect("client must build");

    let read = client.rate_limit().await.expect("the quotas must read");

    quotas.assert_calls_async(1).await;
    let order: Vec<&str> = read.iter().map(|quota| quota.resource.as_str()).collect();
    assert_eq!(order, ["core", "graphql", "search"]);
    assert_eq!(read[0].remaining, 4877);
    assert_eq!(read[0].used, 123);
    assert_eq!(
        read[0].reset_at.map(|at| at.timestamp()),
        Some(1_700_003_600)
    );
}
